//! D1：sendInput 遇未答复终态提示时先不并入旧轮。
use super::causal_pairing::{
    assert_no_alarm, expire_gate_unconfirmed, expire_gate_unconfirmed_for, finish, op, C,
};
use super::placeholder::replies;
use super::*;

fn wait_terminal_snapshot(m: &mut Machine, item: &str) -> Vec<Action> {
    let mut states = serde_json::Map::new();
    states.insert(C.into(), json!({"status":"completed"}));
    apply(
        m,
        Event::Notification {
            method: "item/completed".into(),
            params: Some(json!({
                "threadId": P,
                "turnId": T,
                "item": {
                    "id": item,
                    "type": "collabAgentToolCall",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": P,
                    "receiverThreadIds": [C],
                    "agentsStates": serde_json::Value::Object(states),
                }
            })),
        },
    )
}

fn send_input_started(m: &mut Machine, item: &str) -> Vec<Action> {
    let (started, _) = SubagentMock::v1_message("sendInput", P, T, item, C, false);
    apply(m, started)
}

fn send_input_completed(m: &mut Machine, item: &str) -> Vec<Action> {
    let (_, completed) = SubagentMock::v1_message("sendInput", P, T, item, C, false);
    apply(m, completed)
}

/// 父线程送过 raw：门槛只在能拿到 send_input 工具输出时才开。
fn parent_raw_seen(m: &mut Machine) {
    notify(
        m,
        "rawResponseItem/completed",
        json!({"threadId":P,"turnId":T,"item":{"type":"reasoning","id":"思考","summary":[]}}),
    );
}

/// 父线程 raw 里 send_input 的工具输出（上游 0.173.0：开新轮时 submission_id 就是新轮轮号）。
fn send_input_output(m: &mut Machine, item: &str, submission: &str) -> Vec<Action> {
    apply(
        m,
        Event::Notification {
            method: "rawResponseItem/completed".into(),
            params: Some(json!({"threadId":P,"turnId":T,"item":{
                "type":"function_call_output","call_id":item,
                "output":json!({"submission_id":submission}).to_string()}})),
        },
    )
}

/// 时钟推进到拿到 X 之后的等待窗口外，触发已排好的退避重试并答复这批回读。
fn gate_setup() -> (Machine, SubagentMock) {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    (m, mock)
}

fn proven(m: &Machine, item: &str, turn: &str) -> bool {
    op(m, item)
        .proven_turns
        .get(C)
        .is_some_and(|turns| turns.contains(turn))
}

fn discovery_id(action: &Action) -> Option<u64> {
    match action {
        Action::Request(context) => match &context.operation {
            crate::claim::Operation::Discovery { op_id, .. } => Some(*op_id),
            _ => None,
        },
        _ => None,
    }
}

fn answer_request(
    m: &mut Machine,
    mock: &SubagentMock,
    context: crate::claim::RequestContext,
) -> Vec<Action> {
    let value = if let crate::claim::Operation::ResultRead(read) = &context.operation {
        json!({"data":[{"turnId":read.turn_id,"item":{"id":"结果","type":"agentMessage","text":"子任务完成","phase":"final_answer"}}],"nextCursor":null})
    } else if matches!(context.operation, crate::claim::Operation::Discovery { .. }) {
        match context.method.as_str() {
            "thread/list" => {
                let data: Vec<_> = mock
                    .threads
                    .keys()
                    .filter(|thread| thread.as_str() != P)
                    .filter_map(|thread| mock.thread_info(thread))
                    .collect();
                json!({"data":data,"nextCursor":null})
            }
            "thread/loaded/list" => json!({"data":[],"nextCursor":null}),
            "thread/goal/get" => json!({"goal":null}),
            "thread/read" => {
                let thread = context.params.as_ref().unwrap()["threadId"]
                    .as_str()
                    .unwrap();
                if thread == P {
                    json!({"thread":{"id":P,"canAcceptDirectInput":true}})
                } else {
                    let mut info = mock.thread_info(thread).unwrap();
                    info["status"] = json!({"type":"idle"});
                    json!({"thread":info})
                }
            }
            "thread/turns/list" => {
                let thread = context.params.as_ref().unwrap()["threadId"]
                    .as_str()
                    .unwrap();
                json!({"data":mock.threads[thread]["turns"].clone(),"nextCursor":null})
            }
            method => panic!("未预期发现请求 {method}"),
        }
    } else {
        return vec![];
    };
    apply(
        m,
        Event::Reply {
            context,
            result: Ok(value),
        },
    )
}

/// 答复第一批发现；下一批发现的第一个请求出现时停下，供用例检查两批之间的状态。
fn replies_until_next_discovery(
    m: &mut Machine,
    mock: &SubagentMock,
    actions: Vec<Action>,
) -> (Vec<Action>, Vec<Action>) {
    let first_ids: std::collections::BTreeSet<_> =
        actions.iter().filter_map(discovery_id).collect();
    let mut all = actions.clone();
    let mut queue: std::collections::VecDeque<_> = actions.into();
    let mut count = 0;
    while let Some(action) = queue.pop_front() {
        count += 1;
        assert!(count < 512, "发现与结果读取回包链必须有界");
        if discovery_id(&action).is_some_and(|id| !first_ids.contains(&id)) {
            let mut rest = vec![action];
            rest.extend(queue);
            return (all, rest);
        }
        let Action::Request(context) = action else {
            continue;
        };
        let next = answer_request(m, mock, context);
        all.extend(next.iter().cloned());
        queue.extend(next);
    }
    (all, vec![])
}

#[test]
fn d1_门槛主场景正常成功路径零告警() {
    let (mut m, mut mock) = gate_setup();
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "门槛未解开时不能证明任何轮"
    );
    assert!(
        m.relations.aux.spawn_waits.contains_key(C),
        "等待位必须保留"
    );

    let mut all = vec![];
    all.extend(complete(&mut m, &mut mock, C, "T1", "completed"));
    all.extend(apply(&mut m, mock.turn_started(C, "T2")));
    all.extend(send_input_completed(&mut m, "跟进"));
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 submission_id 之前，新轮出现也不能配给这次 sendInput"
    );
    all.extend(send_input_output(&mut m, "跟进", "T2"));
    assert!(
        proven(&m, "跟进", "T2"),
        "轮号等于 submission_id 的新轮必须配给这次 sendInput"
    );
    assert!(!proven(&m, "跟进", "T1"), "T1 只能算进基线，不能当成新工作");
    assert!(m.binding(C, "T2").is_some(), "T2 必须绑定到本运行");

    all.extend(complete(&mut m, &mut mock, C, "T2", "completed"));
    all.extend(finish(&mut m, &mut mock));
    assert_eq!(
        m.runs.runs[R].children[0]
            .turn_ids
            .iter()
            .filter(|turn| turn.as_str() == "T1")
            .count(),
        1
    );
    assert_eq!(
        m.runs.runs[R].children[0]
            .turn_ids
            .iter()
            .filter(|turn| turn.as_str() == "T2")
            .count(),
        1
    );
    assert!(op(&m, "跟进").failure.is_none(), "正常路径不能有失败原因");
    assert!(
        !m.relations
            .bindings
            .values()
            .any(|b| b.status == BindingStatus::Unbound),
        "正常路径不能留下未绑定记录"
    );
    assert_no_alarm(&all);
}

#[test]
fn d1_门槛新轮先于旧轮完成证据() {
    let (mut m, mut mock) = gate_setup();
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 submission_id 之前，新轮出现不能配给这次操作"
    );
    send_input_output(&mut m, "跟进", "T2");
    assert!(
        proven(&m, "跟进", "T2"),
        "已观察到的 X 轮在拿到 X 时当场配上"
    );
    assert!(m.binding(C, "T2").is_some());
    assert!(
        !m.relations.aux.observed[C]
            .iter()
            .any(|t| t.turn == "T1" && t.completed),
        "新轮不能把 T1 记成已完成"
    );
    // 回读后来补上 T1 的完成证据；完成仍只由带轮号证据写入。
    for turn in mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
    {
        if turn["id"] == "T1" {
            turn["status"] = json!("completed");
        }
    }
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(m.relations.aux.observed[C]
        .iter()
        .any(|t| t.turn == "T1" && t.completed));
    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    replies(&mut m, &mock, actions);
    finish(&mut m, &mut mock);
}

#[test]
fn d1_门槛陈旧提示拿到随机提交号后回读无x则未确认零告警() {
    let (mut m, mut mock) = gate_setup();
    // 并入活动轮时上游返回的是不会成为轮号的随机值。
    let mut all = send_input_output(&mut m, "跟进", "随机-并入");
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "拿到 X 但还没有回读时不能定案"
    );
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    all.extend(replies(&mut m, &mock, actions));
    assert!(
        !proven(&m, "跟进", "T1"),
        "拿到随机 X 后的完整回读里没有 X，不能并入 T1"
    );
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛仍待硬上限收尾");
    assert!(m.binding(C, "T2").is_none(), "没有新轮不能新建绑定");
    all.extend(expire_gate_unconfirmed(&mut m, "跟进"));
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
    let actions = complete(&mut m, &mut mock, C, "T1", "completed");
    all.extend(replies(&mut m, &mock, actions));
    all.extend(finish(&mut m, &mut mock));
    assert_eq!(m.runs.runs[R].children[0].turn_ids, vec!["T1".to_owned()]);
    assert_no_alarm(&all);
}

#[test]
fn d1_门槛旧轮已结束且无提交号轮时到期未确认() {
    let (mut m, mut mock) = gate_setup();
    let mut all = complete(&mut m, &mut mock, C, "T1", "completed");
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "完成证据本身不并入旧轮"
    );
    all.extend(send_input_output(&mut m, "跟进", "随机-并入"));
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "拿到随机 X 本身也不并入旧轮，要等之后的回读"
    );
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    all.extend(replies(&mut m, &mock, actions));
    // 上游新轮的 TurnStarted 可能晚于刚拿到 X 时的回读：T1 已结束时这批没有 X 不能说明并入。
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "Tk 已结束、刚拿到 X 的那批回读没有 X 时不得并入"
    );
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛仍未定案");
    assert!(
        !proven(&m, "跟进", "T1"),
        "回读仍没有 X 时不能按等待窗口并入 T1"
    );
    all.extend(expire_gate_unconfirmed(&mut m, "跟进"));
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
    all.extend(finish(&mut m, &mut mock));
    assert!(
        !m.relations
            .bindings
            .values()
            .any(|b| b.status == BindingStatus::Unbound),
        "正常路径不能留下未绑定记录"
    );
    assert_no_alarm(&all);
}

#[test]
fn d1_门槛pending和非关闭终态替代值不触发() {
    for status in ["pendingInit", "shutdown", "notFound"] {
        let (mut m, mut mock) = setup();
        spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
        let mut states = serde_json::Map::new();
        states.insert(C.into(), json!({"status":status}));
        apply(
            &mut m,
            Event::Notification {
                method: "item/completed".into(),
                params: Some(json!({
                    "threadId": P,
                    "turnId": T,
                    "item": {"id":"等待","type":"collabAgentToolCall","tool":"wait","status":"completed","senderThreadId":P,"receiverThreadIds":[C],"agentsStates":serde_json::Value::Object(states)}
                })),
            },
        );
        send_input_started(&mut m, "跟进");
        assert!(proven(&m, "跟进", "T1"), "{status} 不能让门槛生效");
    }
}

#[test]
fn d1_门槛无提示或提示已答复时当步并入() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    send_input_started(&mut m, "无提示");
    assert!(proven(&m, "无提示", "T1"));

    let (mut m, _mock) = gate_setup();
    for ledger in m.convergences.ledgers.values_mut() {
        for hint in ledger.snapshot_hints.values_mut() {
            hint.answer_seq = hint.terminal_seq;
        }
    }
    send_input_started(&mut m, "已答复");
    assert!(proven(&m, "已答复", "T1"));

    wait_terminal_snapshot(&mut m, "另一个条目");
    send_input_started(&mut m, "新提示");
    assert!(
        op(&m, "新提示").proven_turns.is_empty(),
        "另一个条目带来的新终态提示必须重新打开门槛"
    );
}

#[test]
fn d1_门槛父轮先结束不判未绑定() {
    let (mut m, mut mock) = gate_setup();
    send_input_completed(&mut m, "跟进");
    let parent_actions = complete(&mut m, &mut mock, P, T, "completed");
    assert!(discovery_count(&parent_actions) <= 1);
    assert_eq!(op(&m, "跟进").outcome, EvidenceOutcome::Pending);
    assert_eq!(op(&m, "跟进").failure, None, "父轮结束不能判未绑定");
    let key = op(&m, "跟进").key.clone();
    assert!(
        m.convergences.ledgers[R].pending.contains(&key),
        "受门槛约束的操作必须仍挡着落定"
    );
    assert_ne!(
        m.runs.runs[R].state,
        RunState::Ended,
        "门槛未解开时运行不能落定"
    );
    assert!(
        m.relations.aux.spawn_waits.contains_key(C),
        "等待位必须保留"
    );
    complete(&mut m, &mut mock, C, "T1", "completed");
    apply(&mut m, mock.turn_started(C, "T2"));
    replies(&mut m, &mock, parent_actions);
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 X 时新轮和回读都不能定案"
    );
    assert_eq!(op(&m, "跟进").failure, None, "等 X 期间不能判未绑定");
    let actions = send_input_output(&mut m, "跟进", "T2");
    replies(&mut m, &mock, actions);
    assert!(proven(&m, "跟进", "T2"));
    assert!(m.binding(C, "T2").is_some());
    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    replies(&mut m, &mock, actions);
    finish(&mut m, &mut mock);

    // 父轮结束后运行失权：之后出现的新轮不能配给已作废的操作。
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, P, T, "completed");
    for operation in m.relations.operations.values_mut() {
        if operation.run_id == R {
            operation.outcome = EvidenceOutcome::Revoked;
            operation.proven_turns.clear();
        }
    }
    if let Some(context) = m.relations.contexts.get_mut(R) {
        context.authority = Authority::Revoked;
    }
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(op(&m, "跟进").proven_turns.is_empty());
    assert!(m.binding(C, "T2").is_none());
}

#[test]
fn d1_门槛截止只按登记起的硬上限() {
    let (mut m, mut mock) = gate_setup();
    m.clock.mono_ms += EVIDENCE_TTL_MS + 1;
    m.clock.now_ms += EVIDENCE_TTL_MS + 1;
    let mut actions = vec![];
    m.facts_expire(&mut actions);
    m.convergence_sync_facts(R);
    replies(&mut m, &mock, actions);
    assert_eq!(
        op(&m, "跟进").outcome,
        EvidenceOutcome::Pending,
        "登记起过了普通证据期限也不能判证据过期"
    );
    assert_eq!(op(&m, "跟进").failure, None);
    complete(&mut m, &mut mock, C, "T1", "completed");
    m.clock.mono_ms += EVIDENCE_TTL_MS - 1;
    m.clock.now_ms += EVIDENCE_TTL_MS - 1;
    apply(&mut m, mock.turn_started(C, "T2"));
    send_input_output(&mut m, "跟进", "T2");
    assert!(proven(&m, "跟进", "T2"), "完成证据后 29 秒的 X 轮必须配上");

    // Tk 完成证据（含重复通知）不再起算短期限：35 秒后到达的轮只看是否等于 X。
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    m.clock.mono_ms += 20_000;
    m.clock.now_ms += 20_000;
    complete(&mut m, &mut mock, C, "T1", "completed");
    m.clock.mono_ms += EVIDENCE_TTL_MS - 19_000;
    m.clock.now_ms += EVIDENCE_TTL_MS - 19_000;
    let mut actions = vec![];
    m.facts_expire(&mut actions);
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(!proven(&m, "跟进", "T2"), "没拿到 X 时 35 秒后的新轮不配");
    assert_eq!(op(&m, "跟进").failure, None, "硬上限前不能判证据过期");
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛仍等 X");
    send_input_output(&mut m, "跟进", "T2");
    assert!(proven(&m, "跟进", "T2"), "硬上限内拿到 X 后，X 轮必须配上");
}

#[test]
fn d1_门槛拿到提交号前发起的回读不算答复() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    parent_raw_seen(&mut m);
    // 父轮先结束，让一次发现在登记 sendInput、拿到 X 之前进入在途状态。
    let mut actions = complete(&mut m, &mut mock, P, T, "completed");
    assert!(discovery_count(&actions) == 1, "前置：登记前已发起发现");
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    assert!(op(&m, "跟进").send_input_gate_open(), "前置：门槛开着");
    let extra = send_input_output(&mut m, "跟进", "随机-并入");
    assert_eq!(
        discovery_count(&extra),
        0,
        "前置：在途发现未结束时不另起一批"
    );
    actions.extend(extra);
    assert!(op(&m, "跟进").proven_turns.is_empty());
    let (_, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(
        !rest.is_empty(),
        "拿到 X 前的回读答复后必须随即发起下一次发现"
    );
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "拿到 X 之前发起的那次回读即使没有 X 也不能定案"
    );
    let after = replies(&mut m, &mock, rest);
    assert!(discovery_count(&after) >= 1, "第二次回读必须真实完成");
    assert!(
        !proven(&m, "跟进", "T1"),
        "拿到随机 X 后回读没有 X，不能并入 T1"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1_门槛多个新轮只配等于提交号的那个() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    let turns = mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap();
    turns.push(json!({"id":"T2","status":"inProgress"}));
    turns.push(json!({"id":"T3","status":"inProgress"}));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 X 时多个新轮都不配"
    );
    assert_eq!(
        op(&m, "跟进").failure,
        None,
        "没拿到 X 时不能判首轮身份不明"
    );
    // T3 才是这次跟进开的轮；T2 是别的来源。
    let actions = send_input_output(&mut m, "跟进", "T3");
    replies(&mut m, &mock, actions);
    assert!(proven(&m, "跟进", "T3"), "轮号等于 X 的 T3 必须配上");
    assert!(!proven(&m, "跟进", "T2"), "别的新轮 T2 不能配给这次跟进");
    assert!(!proven(&m, "跟进", "T1"));
    assert_ne!(
        op(&m, "跟进").failure.as_deref(),
        Some("首轮身份不明"),
        "按 X 精确定案后不能判首轮身份不明"
    );
}

#[test]
fn d1_门槛等待位被接手先登记者未确认不降级旧轮() {
    let (mut m, mut mock) = gate_setup();
    let mut all = send_input_started(&mut m, "跟进二");
    assert_eq!(op(&m, "跟进").outcome, EvidenceOutcome::Unproven);
    assert_eq!(op(&m, "跟进").failure.as_deref(), Some("归属未确认"));
    assert!(
        !proven(&m, "跟进", "T1"),
        "等待位被接手、前一次未见 X 时不能并入 T1"
    );
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
    assert!(
        op(&m, "跟进二").proven_turns.is_empty(),
        "第二次仍受自己的门槛约束"
    );
    complete(&mut m, &mut mock, C, "T1", "completed");
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(
        op(&m, "跟进二").proven_turns.is_empty(),
        "没拿到 X 之前新轮不能配给第二次操作"
    );
    send_input_output(&mut m, "跟进二", "T2");
    assert!(proven(&m, "跟进二", "T2"), "X 轮配给接手等待位的第二次操作");
    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    replies(&mut m, &mock, actions);
    all.extend(finish(&mut m, &mut mock));
    assert!(m.runs.runs[R].children[0]
        .turn_ids
        .iter()
        .any(|t| t == "T1"));
    assert!(m.runs.runs[R].children[0]
        .turn_ids
        .iter()
        .any(|t| t == "T2"));
    all.extend(vec![]);
    assert_no_alarm(&all);
}

fn discovery_count(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Request(context) => match context.operation {
                crate::claim::Operation::Discovery { op_id, .. } => Some(op_id),
                _ => None,
            },
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[test]
fn d1_门槛旧轮在完成覆盖后完成时立即再发现() {
    let (mut m, mut mock) = gate_setup();
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "登记后的第一次发现必须先发起");
    discover(&mut m, false);
    assert!(
        m.convergences.progress[R].retry_at.is_some(),
        "前置：不完整发现后处于退避"
    );
    let actions = complete(&mut m, &mut mock, C, "T1", "completed");
    assert_eq!(
        discovery_count(&actions),
        1,
        "Tk 完成证据到达必须立即引出确认回读，不等重试定时器"
    );
    assert!(m.convergences.progress[R].retry_at.is_none());
}

#[test]
fn d1_门槛对照普通v1等待位父轮结束仍判未绑定() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v1", false, true);
    let (spawn_started, spawn_completed) = SubagentMock::v1_spawn(P, T, "派生", C, false);
    apply(&mut m, spawn_started);
    apply(&mut m, spawn_completed);
    // 没有活动轮，门槛不生效；这个 sendInput 只按现行规则等首轮。
    send_input_started(&mut m, "跟进");
    complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(
        op(&m, "跟进").failure.as_deref(),
        Some("父轮结束前未见首轮")
    );
}

#[test]
fn d1_门槛对照resume_agent不生效() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    wait_terminal_snapshot(&mut m, "等待");
    let (started, _) = SubagentMock::v1_message("resumeAgent", P, T, "恢复", C, false);
    apply(&mut m, started);
    assert_eq!(op(&m, "恢复").kind, EvidenceKind::V1ResumeAgent);
    assert!(
        op(&m, "恢复").send_input_gate.is_none(),
        "resumeAgent 不进入 sendInput 门槛"
    );
    assert!(
        proven(&m, "恢复", "T1"),
        "resumeAgent 仍按现行规则并入活动轮"
    );
}

#[test]
fn d1_门槛换代和失权作废() {
    for revoked in [false, true] {
        let (mut m, mut mock) = gate_setup();
        complete(&mut m, &mut mock, P, T, "completed");
        if revoked {
            for operation in m.relations.operations.values_mut() {
                if operation.run_id == R {
                    operation.outcome = EvidenceOutcome::Revoked;
                    operation.proven_turns.clear();
                }
            }
            if let Some(context) = m.relations.contexts.get_mut(R) {
                context.authority = Authority::Revoked;
            }
        } else {
            m.relations.conn_epoch += 1;
        }
        apply(&mut m, mock.turn_started(C, "T2"));
        assert!(op(&m, "跟进").proven_turns.is_empty());
        assert!(m.binding(C, "T2").is_none(), "作废后新轮不能建绑定");
    }
}

#[test]
fn d1_跟进登记本身不推进候选版本() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    wait_terminal_snapshot(&mut m, "等待");
    let before = m.relations.aux.candidate_versions.get(C).copied();
    send_input_started(&mut m, "跟进");
    assert_eq!(
        m.relations.aux.candidate_versions.get(C).copied(),
        before,
        "门槛登记时还没有新增证明，不能推进候选版本"
    );
}

#[test]
fn d1_长历史门槛开着时数据不变不能一直重读() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T01");
    for i in 1..18 {
        complete(&mut m, &mut mock, C, &format!("T{i:02}"), "completed");
        let item = format!("前序{i}");
        send_input_started(&mut m, &item);
        send_input_completed(&mut m, &item);
        apply(&mut m, mock.turn_started(C, &format!("T{:02}", i + 1)));
        assert!(
            m.binding(C, &format!("T{:02}", i + 1)).is_some(),
            "前置：每次跟进都配上新轮"
        );
    }
    assert!(
        m.relations.aux.observed[C].len() <= 16,
        "前置：本地只留最近 16 轮"
    );
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    assert!(
        op(&m, "跟进").send_input_gate.is_some(),
        "前置：门槛在 T18 上"
    );
    let mut rest = send_input_output(&mut m, "跟进", "随机-并入");
    rest.extend(complete(&mut m, &mut mock, P, T, "completed"));
    let mut batches = 0;
    while !rest.is_empty() && batches < 8 {
        let (_, next) = replies_until_next_discovery(&mut m, &mock, rest);
        rest = next;
        batches += 1;
    }
    assert!(
        batches <= 3,
        "数据不变时不能一批接一批重读：已读 {batches} 批"
    );
    assert!(
        !m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T01"),
        "比保留窗口还早的已结束轮不能重新进入本地轮表"
    );
    assert!(
        !proven(&m, "跟进", "T18"),
        "拿到随机 X 后回读没有 X，不能并入 T18"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T18").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1_回读缺门槛旧轮时窗口外旧轮不触发配对() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T01");
    for i in 1..18 {
        complete(&mut m, &mut mock, C, &format!("T{i:02}"), "completed");
        let item = format!("前序{i}");
        send_input_started(&mut m, &item);
        send_input_completed(&mut m, &item);
        apply(&mut m, mock.turn_started(C, &format!("T{:02}", i + 1)));
    }
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    // 回读暂时还没看到 Tk；没拿到 X 时保留窗口外的已结束轮也不能借着重放进配对。
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .retain(|turn| turn["id"] != json!("T18"));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert_ne!(
        op(&m, "跟进").failure.as_deref(),
        Some("首轮身份不明"),
        "保留窗口外的旧轮不能触发首轮身份不明"
    );
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "保留窗口外的旧轮不能配给这次跟进"
    );
    assert!(
        op(&m, "跟进").send_input_gate_open(),
        "没拿到 X 时门槛应保持未决"
    );
}

#[test]
fn d1_短历史门槛开着时数据不变不重读() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T01");
    for i in 1..10 {
        complete(&mut m, &mut mock, C, &format!("T{i:02}"), "completed");
        let item = format!("前序{i}");
        send_input_started(&mut m, &item);
        send_input_completed(&mut m, &item);
        apply(&mut m, mock.turn_started(C, &format!("T{:02}", i + 1)));
        assert!(
            m.binding(C, &format!("T{:02}", i + 1)).is_some(),
            "前置：每次跟进都配上新轮"
        );
    }
    assert!(
        m.relations.aux.observed[C].len() <= 16,
        "前置：本地只留最近 16 轮"
    );
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    assert!(
        op(&m, "跟进").send_input_gate.is_some(),
        "前置：门槛在 T10 上"
    );
    let mut rest = send_input_output(&mut m, "跟进", "随机-并入");
    rest.extend(complete(&mut m, &mut mock, P, T, "completed"));
    let mut batches = 0;
    while !rest.is_empty() && batches < 8 {
        let (_, next) = replies_until_next_discovery(&mut m, &mock, rest);
        rest = next;
        batches += 1;
    }
    assert!(
        batches <= 3,
        "数据不变时不能一批接一批重读：已读 {batches} 批"
    );
    assert!(
        !proven(&m, "跟进", "T10"),
        "拿到随机 X 后回读没有 X，不能并入 T10"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T10").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1_登记前未见的更早已结束轮不能当新轮() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v1", false, true);
    let (a, b) = SubagentMock::v1_spawn(P, T, "派生", C, false);
    apply(&mut m, a);
    apply(&mut m, b);
    let _ = mock.turn_started(C, "T0");
    let _ = mock.turn_completed(C, "T0", "completed");
    apply(&mut m, mock.turn_started(C, "T1"));
    notify(&mut m, "thread/goal/cleared", json!({"threadId":C}));
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    assert!(
        op(&m, "跟进").send_input_gate.is_some(),
        "前置：门槛在 T1 上"
    );
    let mut actions = send_input_output(&mut m, "跟进", "随机-并入");
    actions.extend(complete(&mut m, &mut mock, P, T, "completed"));
    replies(&mut m, &mock, actions);
    assert!(
        !proven(&m, "跟进", "T0"),
        "更早结束的 T0 不等于 X，不是这次跟进的新轮"
    );
    assert!(
        !proven(&m, "跟进", "T1"),
        "拿到随机 X 后回读没有 X，不能并入 T1"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1_本地观察缺失时登记前的旧轮仍不能当新轮() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v1", false, true);
    let (a, b) = SubagentMock::v1_spawn(P, T, "派生", C, false);
    apply(&mut m, a);
    apply(&mut m, b);
    let _ = mock.turn_started(C, "T0");
    let _ = mock.turn_completed(C, "T0", "completed");
    apply(&mut m, mock.turn_started(C, "T1"));
    notify(&mut m, "thread/goal/cleared", json!({"threadId":C}));
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_started(&mut m, "跟进");
    assert!(op(&m, "跟进").send_input_gate_open(), "前置：门槛开着");
    // 模拟本地观察记录受容量压力清掉；回读重放进来的 T0 不等于 X，仍不能配上。
    m.relations.aux.observed.remove(C);
    let mut actions = send_input_output(&mut m, "跟进", "随机-并入");
    actions.extend(complete(&mut m, &mut mock, P, T, "completed"));
    replies(&mut m, &mock, actions);
    assert!(
        !proven(&m, "跟进", "T0"),
        "没有本地观察记录时，更早结束的 T0 仍不是这次跟进的新轮"
    );
    assert!(
        !proven(&m, "跟进", "T1"),
        "回读没有 X，即使 T1 仍在进行也不能并入"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1_提交号轮早于提交号到达且批次晚完成仍精确配上() {
    let (mut m, mut mock) = gate_setup();
    let mut actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "前置：发现在途");
    actions.extend(complete(&mut m, &mut mock, C, "T1", "completed"));
    m.clock.mono_ms += EVIDENCE_TTL_MS - 1_000;
    m.clock.now_ms += EVIDENCE_TTL_MS - 1_000;
    actions.extend(apply(&mut m, mock.turn_started(C, "T2")));
    m.clock.mono_ms += 2_000;
    m.clock.now_ms += 2_000;
    replies(&mut m, &mock, actions);
    assert_eq!(
        op(&m, "跟进").failure,
        None,
        "批次在 Tk 完成后 31 秒才答完，也不能判过期"
    );
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 X 时回读里的 T2 不能配给这次跟进"
    );
    let actions = send_input_output(&mut m, "跟进", "T2");
    replies(&mut m, &mock, actions);
    assert!(
        proven(&m, "跟进", "T2"),
        "已观察到的 T2 等于 X，拿到 X 时配上"
    );
    assert!(!proven(&m, "跟进", "T1"));
}

#[test]
fn d1_缺状态的提交号轮不能被判成并入() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "T2"}));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(
        op(&m, "跟进").proven_turns.is_empty(),
        "没拿到 X 时缺状态的 T2 和 T1 都不能配"
    );
    // X 就是缺状态的 T2：回读里出现 X，不能因为它缺状态就判成并入 T1。
    let actions = send_input_output(&mut m, "跟进", "T2");
    replies(&mut m, &mock, actions);
    assert!(
        !proven(&m, "跟进", "T1"),
        "回读里有轮号等于 X 的 T2（缺状态），不能并入 T1"
    );
    apply(
        &mut m,
        Event::Notification {
            method: "turn/started".into(),
            params: Some(
                json!({"threadId": C, "turn": {"id": "T2", "items": [], "status": "inProgress", "error": null}}),
            ),
        },
    );
    assert!(
        proven(&m, "跟进", "T2"),
        "T2 的有效通知到达后应配给这次跟进"
    );
}

#[test]
fn d1_v2完成事件也登记终态提示() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v2", false, true);
    let (a, b) = SubagentMock::v2_activity("started", P, T, "派生", C);
    apply(&mut m, a);
    apply(&mut m, b);
    let actions = apply(&mut m, mock.turn_started(C, "T1"));
    replies(&mut m, &mock, actions);
    let (a, b) = SubagentMock::v2_activity("completed", P, T, "完成", C);
    apply(&mut m, a);
    apply(&mut m, b);
    assert!(
        m.convergences.ledgers.get(R).is_some_and(|l| l
            .snapshot_hints
            .contains_key(&(C.to_string(), "T1".to_string()))),
        "v2 subAgentActivity(completed) 必须和 v1 agentsStates 一样登记提示"
    );
}

#[test]
fn d1_操作表满时先淘汰最早的门槛操作() {
    let (mut m, _mock) = gate_setup();
    send_input_completed(&mut m, "跟进");
    let gate_key = op(&m, "跟进").key.clone();
    m.convergence_sync_facts(R);
    assert!(
        m.convergences.ledgers[R].pending.contains(&gate_key),
        "前置：门槛操作仍计入 pending"
    );
    let template = op(&m, "跟进").clone();
    m.relations.operations.clear();
    let mut gate_op = template.clone();
    gate_op.key = gate_key.clone();
    m.relations.operations.insert(gate_key.clone(), gate_op);
    for i in 0..crate::relations::MAX_OPERATIONS - 1 {
        let key = EvidenceKey {
            parent_thread_id: P.into(),
            parent_turn_id: T.into(),
            item_id: format!("占位{i}"),
        };
        let mut filler = template.clone();
        filler.key = key.clone();
        filler.send_input_gate = None;
        filler.outcome = EvidenceOutcome::Proven;
        filler.first_seen_ms = 0;
        m.relations.operations.insert(key, filler);
    }
    assert_eq!(
        m.relations.operations.len(),
        crate::relations::MAX_OPERATIONS
    );
    send_input_completed(&mut m, "后来的跟进");
    assert!(
        !m.relations.operations.contains_key(&gate_key),
        "表满必须先淘汰开着门槛的操作"
    );
    assert!(
        m.relations
            .operations
            .keys()
            .any(|k| k.item_id == "后来的跟进"),
        "淘汰门槛后必须接纳新证据"
    );
    assert!(
        !m.convergences.ledgers[R].pending.contains(&gate_key),
        "淘汰门槛后必须释放运行账本 pending"
    );
    let late = send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&gate_key),
        "容量淘汰键必须挡住同一键迟到通知重新开户"
    );
    assert!(
        late.iter()
            .any(|action| matches!(action, Action::Warn(w) if w.contains("已因容量淘汰"))),
        "重新开户被挡必须给告警：{late:?}"
    );
}

#[test]
fn d1_门槛到硬上限按未证明定案() {
    let (mut m, _mock) = gate_setup();
    send_input_completed(&mut m, "跟进");
    assert!(op(&m, "跟进").send_input_gate_open(), "前置：门槛开着");
    let key = op(&m, "跟进").key.clone();
    m.convergence_sync_facts(R);
    assert!(
        m.convergences.ledgers[R].pending.contains(&key),
        "前置：门槛操作仍计入 pending"
    );
    let due = op(&m, "跟进")
        .send_input_gate
        .as_ref()
        .map(|gate| gate.registered_ms + crate::relations::GATE_MAX_MS)
        .expect("门槛");
    assert_eq!(
        m.relations.aux.sweep.map(|(at, _)| at),
        Some(due),
        "门槛硬上限必须排进扫描点"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert!(
        !m.relations.aux.spawn_waits.contains_key(C),
        "到上限必须清掉等待位"
    );
    m.convergence_sync_facts(R);
    assert!(
        !m.convergences.ledgers[R].pending.contains(&key),
        "到上限定案后必须释放运行账本 pending"
    );
}

#[test]
fn d1_v2迟到完成快照不结束已开新轮() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v2", false, true);
    let (a, b) = SubagentMock::v2_activity("started", P, T, "派生", C);
    apply(&mut m, a);
    apply(&mut m, b);
    let actions = apply(&mut m, mock.turn_started(C, "T1"));
    replies(&mut m, &mock, actions);
    apply(&mut m, mock.turn_completed(C, "T1", "completed"));
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(
        m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T2" && !turn.completed),
        "前置：T2 已开且未结束"
    );
    let (a, b) = SubagentMock::v2_activity("completed", P, T, "完成", C);
    apply(&mut m, a);
    apply(&mut m, b);
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(
        m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T2" && !turn.completed),
        "迟到的 v2 完成快照在父轮完成后的回读定案中也不能把 T2 判成结束"
    );
}

#[test]
fn d1_v2_interrupted不登记终态提示() {
    let (mut m, mut mock) = setup();
    mock.register(C, Some(P), "v2", false, true);
    let (a, b) = SubagentMock::v2_activity("started", P, T, "派生", C);
    apply(&mut m, a);
    apply(&mut m, b);
    let actions = apply(&mut m, mock.turn_started(C, "T1"));
    replies(&mut m, &mock, actions);
    let (a, b) = SubagentMock::v2_activity("interrupted", P, T, "打断", C);
    apply(&mut m, a);
    apply(&mut m, b);
    assert!(
        m.convergences
            .ledgers
            .get(R)
            .is_none_or(|l| l.snapshot_hints.is_empty()),
        "v2 interrupted 不登记提示"
    );
}
#[test]
fn d1_普通发现不收集轮状态有提示才收集() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    let first_batch = *m
        .relations
        .aux
        .results
        .keys()
        .next_back()
        .expect("普通发现结果");
    assert!(
        m.relations
            .aux
            .results
            .values()
            .all(|result| result.verified_threads.is_empty()),
        "无提示、无门槛的普通发现不能收集 verified_threads"
    );
    let actions = wait_terminal_snapshot(&mut m, "等待");
    replies(&mut m, &mock, actions);
    assert!(
        m.relations.aux.results.iter().any(|(id, result)| {
            *id > first_batch
                && result
                    .verified_threads
                    .get(C)
                    .is_some_and(|turns| turns.iter().any(|(turn, _)| turn == "T1"))
        }),
        "有待答提示时必须照常收集 verified_threads"
    );
}

#[test]
fn d1_容量淘汰标记过了门槛硬上限仍挡同键迟到通知() {
    let (mut m, _mock) = gate_setup();
    send_input_completed(&mut m, "跟进");
    let gate_key = op(&m, "跟进").key.clone();
    let template = op(&m, "跟进").clone();
    m.relations.operations.clear();
    let mut gate_op = template.clone();
    gate_op.key = gate_key.clone();
    m.relations.operations.insert(gate_key.clone(), gate_op);
    for i in 0..crate::relations::MAX_OPERATIONS - 1 {
        let key = EvidenceKey {
            parent_thread_id: P.into(),
            parent_turn_id: T.into(),
            item_id: format!("占位{i}"),
        };
        let mut filler = template.clone();
        filler.key = key.clone();
        filler.send_input_gate = None;
        filler.outcome = EvidenceOutcome::Proven;
        filler.first_seen_ms = 0;
        m.relations.operations.insert(key, filler);
    }
    send_input_completed(&mut m, "后来的跟进");
    assert!(
        !m.relations.operations.contains_key(&gate_key),
        "前置：门槛操作已被容量淘汰"
    );
    // 同一运行、同一连接代际，只是过了 GATE_MAX_MS。
    m.clock.mono_ms += crate::relations::GATE_MAX_MS + 1;
    m.clock.now_ms += crate::relations::GATE_MAX_MS + 1;
    m.facts_expire(&mut vec![]);
    send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&gate_key),
        "淘汰标记不能按 5 分钟清掉，同一运行的迟到通知不能重新开户"
    );
}

#[test]
fn d1_运行回收后淘汰标记清空() {
    let (mut m, _mock) = gate_setup();
    seed_marker(&mut m, R, "运行淘汰");
    m.claims.clear();
    m.relations.requests.clear();
    if let Some(run) = m.runs.runs.get_mut(R) {
        run.ended_at = Some(0);
    }
    m.runs.tree_retained.remove(R);
    let context = m.relations.contexts.get_mut(R).expect("运行上下文");
    context.authority = crate::relations::Authority::Revoked;
    context.cleanup = None;
    m.prune_contexts();
    assert!(
        !m.relations.aux.evicted_runs.contains_key(R),
        "运行回收必须清它的淘汰标记和达到上限标志"
    );
}

#[test]
fn d1_暂存提交号过期后登记门槛不取用() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_output(&mut m, "跟进", "T2");
    m.clock.mono_ms += crate::relations::GATE_MAX_MS + 1;
    m.clock.now_ms += crate::relations::GATE_MAX_MS + 1;
    send_input_started(&mut m, "跟进");
    assert!(
        op(&m, "跟进")
            .send_input_gate
            .as_ref()
            .expect("门槛")
            .submission
            .is_none(),
        "暂存的提交号过期后，登记门槛不能取用"
    );
}

#[test]
fn d1_撤权后淘汰标记清空() {
    let (mut m, _mock) = gate_setup();
    seed_marker(&mut m, R, "撤权淘汰");
    m.revoke_child_requests(R, &mut vec![]);
    assert!(
        !m.relations.aux.evicted_runs.contains_key(R),
        "撤权必须清它的淘汰标记和达到上限标志"
    );
}

#[test]
fn d1_子代理发起的跟进未确认行按子代理身份定位调用() {
    const G: &str = "孙";
    const CT: &str = "旧轮";
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", CT);
    spawn(&mut m, &mut mock, C, CT, G, "派生孙", "孙轮");
    notify(
        &mut m,
        "rawResponseItem/completed",
        json!({"threadId":C,"turnId":CT,"item":{"type":"reasoning","id":"思考","summary":[]}}),
    );
    let mut states = serde_json::Map::new();
    states.insert(G.into(), json!({"status":"completed"}));
    apply(
        &mut m,
        Event::Notification {
            method: "item/completed".into(),
            params: Some(json!({
                "threadId": C,
                "turnId": CT,
                "item": {
                    "id": "等待孙",
                    "type": "collabAgentToolCall",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": C,
                    "receiverThreadIds": [G],
                    "agentsStates": serde_json::Value::Object(states),
                }
            })),
        },
    );
    let (started, _) = SubagentMock::v1_message("sendInput", C, CT, "孙跟进", G, false);
    apply(&mut m, started);
    let actions = expire_gate_unconfirmed_for(&mut m, "孙跟进", C, CT, G);
    let mut marked = false;
    for action in &actions {
        let Action::Store(crate::store::StoreOp::AppendLog { lines, .. }) = action else {
            continue;
        };
        for line in lines {
            let Some((_, payload)) = line.split_once("\t@cxb2 ") else {
                continue;
            };
            let row: serde_json::Value = serde_json::from_str(payload).unwrap();
            if row["attribution"] == "unconfirmed" && row["itemId"] == "孙跟进" {
                marked = true;
                assert_eq!(
                    row["sourceRole"], "subagent",
                    "子代理发起的调用必须是 subagent"
                );
                assert_eq!(
                    row["parentThreadId"], P,
                    "parentThreadId 必须是子代理的父线程"
                );
                assert_eq!(row["threadId"], C, "threadId 仍指向这次调用所在线程");
                assert_eq!(row["turnId"], CT, "turnId 仍指向这次调用所在轮");
            }
        }
    }
    assert!(marked, "必须找到子代理调用的归属未确认行");
}

fn key(item: &str) -> EvidenceKey {
    EvidenceKey {
        parent_thread_id: P.into(),
        parent_turn_id: T.into(),
        item_id: item.into(),
    }
}

/// 直接给运行放一条当前代际的淘汰标记，并置达到上限，供清理类用例用。
fn seed_marker(m: &mut Machine, run: &str, item: &str) {
    let epoch = m.relations.conn_epoch;
    let bucket = m.relations.aux.evicted_runs.entry(run.into()).or_default();
    bucket.keys.insert((epoch, key(item)));
    bucket.saturated = Some(epoch);
}

/// 门槛操作“跟进”加 MAX-1 个可淘汰占位把操作表填满；`gate_run` 改写门槛操作的所属运行。
fn fill_table_with_gate(m: &mut Machine, gate_run: &str) -> EvidenceOperation {
    send_input_completed(m, "跟进");
    let template = op(m, "跟进").clone();
    m.relations.operations.clear();
    let mut gate_op = template.clone();
    gate_op.run_id = gate_run.into();
    m.relations.operations.insert(key("跟进"), gate_op);
    for i in 0..crate::relations::MAX_OPERATIONS - 1 {
        let mut filler = template.clone();
        filler.key = key(&format!("占位{i}"));
        filler.send_input_gate = None;
        filler.outcome = EvidenceOutcome::Proven;
        filler.first_seen_ms = 0;
        m.relations.operations.insert(filler.key.clone(), filler);
    }
    template
}

/// 真实走操作表淘汰 `n` 次：每次来一个新调用挤掉一个操作，新操作随即改成可淘汰。
fn evict_storm(m: &mut Machine, n: usize) {
    for i in 0..n {
        m.clock.mono_ms += 1;
        m.clock.now_ms += 1;
        let item = format!("挤出{i}");
        send_input_completed(m, &item);
        let op = m
            .relations
            .operations
            .get_mut(&key(&item))
            .unwrap_or_else(|| panic!("第 {i} 次挤出没有开户"));
        op.outcome = EvidenceOutcome::Proven;
        op.send_input_gate = None;
        op.first_seen_ms = 0;
    }
}

fn unconfirmed_rows(actions: &[Action], item: &str) -> Vec<(String, serde_json::Value)> {
    let mut rows = vec![];
    for action in actions {
        let Action::Store(crate::store::StoreOp::AppendLog { lines, .. }) = action else {
            continue;
        };
        for line in lines {
            let Some((header, payload)) = line.split_once("\t@cxb2 ") else {
                continue;
            };
            let row: serde_json::Value = serde_json::from_str(payload).unwrap();
            if row["itemId"] == item && row["attribution"] == "unconfirmed" {
                assert!(row.get("coverageIssue").is_none(), "不能触发记录缺口");
                assert_ne!(header.split_whitespace().nth(2), Some("记录缺口"));
                let run = header
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                rows.push((run, row));
            }
        }
    }
    rows
}

#[test]
fn d1_淘汰超过1024条后同键迟到通知仍被挡() {
    let (mut m, _mock) = gate_setup();
    fill_table_with_gate(&mut m, R);
    evict_storm(&mut m, crate::relations::MAX_OPERATIONS + 1);
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：门槛操作已被容量淘汰"
    );
    let started = send_input_started(&mut m, "跟进");
    let completed = send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "淘汰超过 1024 条后，同键迟到的 started、completed 都不能重新开户"
    );
    let mut all = started;
    all.extend(completed);
    let rows = unconfirmed_rows(&all, "跟进");
    assert_eq!(rows.len(), 2, "两条迟到通知各留一行归属未确认：{rows:?}");
    assert!(rows.iter().all(|(run, _)| run == R));
}

#[test]
fn d1_淘汰超过1024条后新键完成先到和开始都照常开户() {
    let (mut m, _mock) = gate_setup();
    fill_table_with_gate(&mut m, R);
    evict_storm(&mut m, crate::relations::MAX_OPERATIONS + 1);
    let actions = send_input_completed(&mut m, "全新完成先到");
    assert!(
        m.relations.operations.contains_key(&key("全新完成先到")),
        "从没见过的新键 completed 先到，照旧开户"
    );
    assert!(unconfirmed_rows(&actions, "全新完成先到").is_empty());
    send_input_started(&mut m, "全新开始");
    assert!(
        m.relations.operations.contains_key(&key("全新开始")),
        "新的 started 正常开户"
    );
}

#[test]
fn d1_父轮认不出时淘汰键迟到通知记进标记里的运行() {
    let (mut m, _mock) = gate_setup();
    fill_table_with_gate(&mut m, R);
    send_input_completed(&mut m, "后来的跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：门槛操作已被容量淘汰"
    );
    m.claims.remove(P);
    m.relations.bindings.remove(&(P.to_string(), T.to_string()));
    assert_eq!(
        format!("{:?}", m.parent_run(P, T)),
        "AwaitBinding",
        "前置：父轮当下认不出"
    );
    let actions = send_input_completed(&mut m, "跟进");
    assert!(!m.relations.operations.contains_key(&key("跟进")));
    let rows = unconfirmed_rows(&actions, "跟进");
    assert_eq!(rows.len(), 1, "未确认行不能因父轮认不出而丢弃：{actions:?}");
    assert_eq!(rows[0].0, R, "未确认行记进标记里的所属运行");
}

#[test]
fn d1_运行淘汰标记达到上限后按父轮挡且只影响该运行() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    let template = fill_table_with_gate(&mut m, R);
    {
        let bucket = m.relations.aux.evicted_runs.entry(R.into()).or_default();
        for i in 0..crate::relations::MAX_EVICTED_PER_RUN {
            bucket.keys.insert((epoch, key(&format!("满额{i}"))));
        }
    }
    let other = EvidenceKey {
        parent_thread_id: "0别的线程".into(),
        parent_turn_id: "别的轮".into(),
        item_id: "别的运行操作".into(),
    };
    let mut other_op = template.clone();
    other_op.key = other.clone();
    other_op.run_id = "别的运行".into();
    other_op.send_input_gate = None;
    other_op.outcome = EvidenceOutcome::Proven;
    other_op.first_seen_ms = 0;
    m.relations.operations.remove(&key("占位0"));
    m.relations.operations.insert(other.clone(), other_op);
    // 别的运行仍在：有上下文才建淘汰标记桶。
    let mut other_context = m.relations.contexts[R].clone();
    other_context.identity.execution_thread_id = "0别的线程".into();
    m.relations
        .contexts
        .insert("别的运行".into(), other_context);
    // 先挤掉别的运行的操作，再挤掉本运行的占位：门槛操作改成较晚的已决操作。
    let gate = m.relations.operations.get_mut(&key("跟进")).unwrap();
    gate.send_input_gate = None;
    gate.outcome = EvidenceOutcome::Proven;
    gate.first_seen_ms = 5;
    send_input_completed(&mut m, "后来的跟进");
    send_input_completed(&mut m, "再来的跟进");
    assert!(
        !m.relations.operations.contains_key(&other),
        "前置：别的运行的操作也被淘汰"
    );
    let bucket = &m.relations.aux.evicted_runs[R];
    assert!(
        bucket
            .turns
            .contains(&(epoch, P.to_string(), T.to_string())),
        "精确键满额后按父轮记"
    );
    assert_eq!(bucket.saturated, None, "父轮没满，不记达到上限");
    assert_eq!(
        bucket.keys.len(),
        crate::relations::MAX_EVICTED_PER_RUN,
        "满额后不再增长"
    );
    let other_bucket = &m.relations.aux.evicted_runs["别的运行"];
    assert!(other_bucket.keys.contains(&(epoch, other.clone())));
    assert_eq!(other_bucket.saturated, None, "别的运行不受影响");
    let actions = send_input_started(&mut m, "满额后的新调用");
    assert!(
        !m.relations.operations.contains_key(&key("满额后的新调用")),
        "按父轮记过的轮上，首次见到的通知一律不开户"
    );
    let rows = unconfirmed_rows(&actions, "满额后的新调用");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, R);
}

#[test]
fn d1_换代后淘汰标记清空() {
    let (mut m, _mock) = gate_setup();
    seed_marker(&mut m, R, "换代淘汰");
    m.relations
        .aux
        .evicted_unowned
        .insert(key("无主淘汰"), (m.relations.conn_epoch, 0));
    m.relations.conn_epoch += 1;
    m.facts_expire(&mut vec![]);
    assert!(
        m.relations.aux.evicted_runs.is_empty(),
        "换代必须清按运行的淘汰标记"
    );
    assert!(
        m.relations.aux.evicted_unowned.is_empty(),
        "换代必须清运行号为空的淘汰标记"
    );
}

#[test]
fn d1_运行号为空的淘汰标记桶满后丢最早() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, "");
    for i in 0..crate::relations::MAX_EVICTED_UNOWNED {
        m.relations
            .aux
            .evicted_unowned
            .insert(key(&format!("无主{i}")), (epoch, i as u64));
    }
    m.clock.mono_ms += crate::relations::MAX_EVICTED_UNOWNED as u64;
    send_input_completed(&mut m, "后来的跟进");
    let unowned = &m.relations.aux.evicted_unowned;
    assert_eq!(unowned.len(), crate::relations::MAX_EVICTED_UNOWNED);
    assert!(!unowned.contains_key(&key("无主0")), "满了丢最早的");
    assert!(unowned.contains_key(&key("跟进")), "新淘汰的无主键进小桶");
    assert!(
        !m.relations
            .aux
            .evicted_runs
            .values()
            .any(|b| b.keys.iter().any(|(_, k)| k.item_id == "跟进")),
        "运行号为空的标记不记进任何运行"
    );
}

#[test]
fn d1_运行号为空命中淘汰标记只告警不写未确认行() {
    let (mut m, _mock) = gate_setup();
    m.relations
        .aux
        .evicted_unowned
        .insert(key("无主迟到"), (m.relations.conn_epoch, 0));
    let actions = send_input_completed(&mut m, "无主迟到");
    assert!(
        !m.relations.operations.contains_key(&key("无主迟到")),
        "小桶命中的迟到通知不能重新开户"
    );
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Warn(warning) if warning.contains("无主迟到"))),
        "小桶命中必须留 Warn"
    );
    assert!(
        unconfirmed_rows(&actions, "无主迟到").is_empty(),
        "没有运行可写归属未确认行"
    );
    for action in &actions {
        let Action::Store(crate::store::StoreOp::AppendLog { lines, .. }) = action else {
            continue;
        };
        for line in lines {
            let Some((header, payload)) = line.split_once("\t@cxb2 ") else {
                continue;
            };
            let row: serde_json::Value = serde_json::from_str(payload).unwrap();
            if row["itemId"] == "无主迟到" {
                assert!(row.get("coverageIssue").is_none(), "不能触发记录缺口");
                assert_ne!(header.split_whitespace().nth(2), Some("记录缺口"));
            }
        }
    }
    assert!(
        !m.relations
            .aux
            .evicted_runs
            .values()
            .any(|bucket| bucket.keys.iter().any(|(_, k)| k.item_id == "无主迟到")),
        "小桶命中不能记进任何运行"
    );
}

/// 把运行 R 走完回收：认领、请求都已结清，运行已结束，上下文已撤权。
fn reclaim_run(m: &mut Machine) {
    m.claims.clear();
    m.relations.requests.clear();
    if let Some(run) = m.runs.runs.get_mut(R) {
        run.ended_at = Some(0);
    }
    m.runs.tree_retained.remove(R);
    let context = m.relations.contexts.get_mut(R).expect("运行上下文");
    context.authority = crate::relations::Authority::Revoked;
    context.cleanup = None;
    m.prune_contexts();
}

#[test]
fn d1_运行回收后再淘汰它的旧操作不重建该运行的桶() {
    let (mut m, _mock) = gate_setup();
    fill_table_with_gate(&mut m, R);
    reclaim_run(&mut m);
    assert!(!m.relations.contexts.contains_key(R), "前置：运行已回收");
    assert_eq!(
        op(&m, "跟进").outcome,
        EvidenceOutcome::Revoked,
        "前置：回收只把旧操作改成 Revoked，记录还在"
    );
    evict_storm(&mut m, 3);
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：回收运行的旧操作被容量淘汰"
    );
    assert!(
        !m.relations.aux.evicted_runs.contains_key(R),
        "已回收的运行不能重建淘汰标记桶，否则再没有清理点"
    );
    let actions = send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "回收运行被淘汰的旧键迟到时不能重新开户"
    );
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Warn(warning) if warning.contains("跟进"))),
        "被挡的迟到通知留 Warn"
    );
    assert!(
        unconfirmed_rows(&actions, "跟进").is_empty(),
        "运行已回收，没有运行可写未确认行"
    );
}

#[test]
fn d1_换代后首次清理前写入淘汰标记先清旧代际() {
    let (mut m, _mock) = gate_setup();
    let old = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    {
        let bucket = m.relations.aux.evicted_runs.entry(R.into()).or_default();
        for i in 0..crate::relations::MAX_EVICTED_PER_RUN {
            bucket.keys.insert((old, key(&format!("旧代{i}"))));
        }
        bucket.saturated = Some(old);
    }
    m.relations.conn_epoch += 1;
    let epoch = m.relations.conn_epoch;
    send_input_completed(&mut m, "后来的跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：门槛操作已被容量淘汰"
    );
    let bucket = &m.relations.aux.evicted_runs[R];
    assert_eq!(bucket.keys.len(), 1, "写入前先清掉旧代际的键");
    assert!(
        bucket.keys.contains(&(epoch, key("跟进"))),
        "新代际的淘汰键照常记下"
    );
    assert_eq!(bucket.saturated, None, "旧代际的达到上限不能带进新代际");
    send_input_started(&mut m, "换代后的新调用");
    assert!(
        m.relations.operations.contains_key(&key("换代后的新调用")),
        "新代际里该运行没有达到上限，新调用照常开户"
    );
}

/// 把父线程的认领改成另一运行的定案中：此时 parent_run 不看父轮，一律给出这个运行。
fn settle_parent_as(m: &mut Machine, run: &str) {
    let claim = m.claims.get_mut(P).expect("父线程认领");
    let owner = claim.owner().cloned().expect("认领方");
    claim.run_id = Some(run.into());
    claim.state = crate::claim::State::Starting {
        owner,
        req: crate::claim::ReqKind::TurnStart,
        turn_id: None,
        cont: None,
        settling: true,
        undecided: None,
        submitted_at: 0,
        held: vec![],
    };
}

#[test]
fn d1_运行淘汰标记满额后迟到通知在别的运行定案中仍按旧父轮挡() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    {
        let bucket = m.relations.aux.evicted_runs.entry(R.into()).or_default();
        for i in 0..crate::relations::MAX_EVICTED_PER_RUN {
            bucket.keys.insert((epoch, key(&format!("满额{i}"))));
        }
    }
    send_input_completed(&mut m, "后来的跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：门槛操作在运行满额后被淘汰"
    );
    settle_parent_as(&mut m, "乙运行");
    assert_eq!(
        format!("{:?}", m.parent_run(P, T)),
        r#"Settling { claim_id: 1, run: "乙运行" }"#
            .replace("1", &m.claims[P].claim_id.to_string()),
        "前置：父线程已进入另一运行的定案"
    );
    let actions = send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "满额后被淘汰的旧键迟到时，不能以定案中的另一运行开户"
    );
    let rows = unconfirmed_rows(&actions, "跟进");
    assert_eq!(rows.len(), 1, "被挡的迟到通知留一行归属未确认：{actions:?}");
    assert_eq!(rows[0].0, R, "未确认行记进原运行");
    let (started, _) = SubagentMock::v1_message("sendInput", P, "乙轮", "乙的跟进", C, false);
    apply(&mut m, started);
    assert_eq!(
        m.relations
            .operations
            .get(&EvidenceKey {
                parent_thread_id: P.into(),
                parent_turn_id: "乙轮".into(),
                item_id: "乙的跟进".into(),
            })
            .map(|op| op.run_id.as_str()),
        Some("乙运行"),
        "另一运行自己轮上的新调用照常开户"
    );
}

#[test]
fn d1_运行淘汰父轮也满额后按线程挡() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    {
        let bucket = m.relations.aux.evicted_runs.entry(R.into()).or_default();
        for i in 0..crate::relations::MAX_EVICTED_PER_RUN {
            bucket.keys.insert((epoch, key(&format!("满额{i}"))));
        }
        for i in 0..crate::relations::MAX_EVICTED_TURNS_PER_RUN {
            bucket.turns.insert((epoch, P.into(), format!("满额轮{i}")));
        }
    }
    m.relations
        .aux
        .evicted_runs
        .entry("别的运行".into())
        .or_default()
        .keys
        .insert((epoch, key("别的运行操作")));
    send_input_completed(&mut m, "后来的跟进");
    assert_eq!(
        m.relations.aux.evicted_runs["别的运行"].saturated, None,
        "只有父轮也满的那个运行达到上限，别的运行不受影响"
    );
    let bucket = &m.relations.aux.evicted_runs[R];
    assert_eq!(bucket.saturated, Some(epoch), "父轮也满了才记达到上限");
    assert_eq!(
        bucket.turns.len(),
        crate::relations::MAX_EVICTED_TURNS_PER_RUN,
        "父轮满额后不再增长"
    );
    settle_parent_as(&mut m, "乙运行");
    let (started, _) = SubagentMock::v1_message("sendInput", P, "乙轮", "乙的跟进", C, false);
    let actions = apply(&mut m, started);
    assert!(
        !m.relations.operations.contains_key(&EvidenceKey {
            parent_thread_id: P.into(),
            parent_turn_id: "乙轮".into(),
            item_id: "乙的跟进".into(),
        }),
        "达到上限运行的线程上，首次见到的通知一律不开户，定案中的另一运行也挡"
    );
    let rows = unconfirmed_rows(&actions, "乙的跟进");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, R, "未确认行记进达到上限的运行");
    m.relations.conn_epoch += 1;
    m.facts_expire(&mut vec![]);
    assert!(
        !m.relations.aux.evicted_runs.contains_key(R),
        "换代必须连父轮标记和达到上限一起清"
    );
}

fn assert_buckets_have_contexts(m: &Machine) {
    for run in m.relations.aux.evicted_runs.keys() {
        assert!(
            m.relations.contexts.contains_key(run),
            "有淘汰标记桶的运行一定有上下文：{run}"
        );
    }
}

#[test]
fn d1_运行回收后失败完成改写旧操作再淘汰也不重建该运行的桶() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    m.relations
        .operations
        .get_mut(&key("跟进"))
        .expect("门槛操作")
        .completed_seen = false;
    reclaim_run(&mut m);
    assert_eq!(
        op(&m, "跟进").outcome,
        EvidenceOutcome::Revoked,
        "前置：回收把只见过开始的旧操作改成 Revoked"
    );
    let (_, failed) = SubagentMock::v1_message("sendInput", P, T, "跟进", C, true);
    apply(&mut m, failed);
    assert_eq!(
        op(&m, "跟进").outcome,
        EvidenceOutcome::Failed,
        "前置：迟到的失败完成把 Revoked 改成 Failed"
    );
    evict_storm(&mut m, 3);
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：旧操作被容量淘汰"
    );
    assert!(
        !m.relations.aux.evicted_runs.contains_key(R),
        "上下文已回收的运行不能重建淘汰标记桶"
    );
    assert_buckets_have_contexts(&m);
    assert!(
        m.relations
            .aux
            .evicted_unowned
            .get(&key("跟进"))
            .is_some_and(|(at_epoch, _)| *at_epoch == epoch),
        "标记转入小桶"
    );
    let actions = send_input_completed(&mut m, "跟进");
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "迟到通知被小桶挡，不重新开户"
    );
    assert!(unconfirmed_rows(&actions, "跟进").is_empty());
}

#[test]
fn d1_定案判非自有且从没建过上下文的运行淘汰时不建桶() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    settle_parent_as(&mut m, "乙运行");
    let claim_id = m.claims[P].claim_id;
    send_input_started(&mut m, "乙的跟进");
    let b = key("乙的跟进");
    assert_eq!(
        m.relations.operations[&b].run_id, "乙运行",
        "前置：定案中开户记下定案中的运行号"
    );
    assert!(
        !m.relations.contexts.contains_key("乙运行"),
        "前置：定案中开户不建上下文"
    );
    let mut actions = vec![];
    m.on_claim_settled(P, claim_id, false, &mut actions);
    let op_b = m.relations.operations.get_mut(&b).expect("乙的操作");
    assert_eq!(
        op_b.outcome,
        EvidenceOutcome::Unproven,
        "前置：定案判非自有转未证明"
    );
    assert_eq!(op_b.run_id, "乙运行", "前置：运行号仍在");
    op_b.send_input_gate = None;
    op_b.first_seen_ms = 0;
    for (k, op) in m.relations.operations.iter_mut() {
        if *k != b {
            op.first_seen_ms = 1;
        }
    }
    evict_storm(&mut m, 1);
    assert!(
        !m.relations.operations.contains_key(&b),
        "前置：乙的操作被容量淘汰"
    );
    assert!(!m.relations.contexts.contains_key("乙运行"));
    assert!(
        !m.relations.aux.evicted_runs.contains_key("乙运行"),
        "从没建过上下文的运行不能建淘汰标记桶，否则没有回收点"
    );
    assert_buckets_have_contexts(&m);
    assert!(
        m.relations
            .aux
            .evicted_unowned
            .get(&b)
            .is_some_and(|(at_epoch, _)| *at_epoch == epoch),
        "标记转入小桶"
    );
}

#[test]
fn d1_上下文还在的运行淘汰时照常建桶且未确认行记进该运行() {
    let (mut m, _mock) = gate_setup();
    let epoch = m.relations.conn_epoch;
    fill_table_with_gate(&mut m, R);
    assert!(m.relations.contexts.contains_key(R), "前置：运行上下文还在");
    evict_storm(&mut m, 3);
    assert!(
        !m.relations.operations.contains_key(&key("跟进")),
        "前置：门槛操作被容量淘汰"
    );
    assert!(
        m.relations
            .aux
            .evicted_runs
            .get(R)
            .is_some_and(|bucket| bucket.keys.contains(&(epoch, key("跟进")))),
        "上下文还在的运行照常建桶"
    );
    assert!(!m.relations.aux.evicted_unowned.contains_key(&key("跟进")));
    assert_buckets_have_contexts(&m);
    let actions = send_input_completed(&mut m, "跟进");
    assert!(!m.relations.operations.contains_key(&key("跟进")));
    let rows = unconfirmed_rows(&actions, "跟进");
    assert_eq!(rows.len(), 1, "被挡的迟到通知留一行归属未确认：{actions:?}");
    assert_eq!(rows[0].0, R, "未确认行记进这个运行");
}
