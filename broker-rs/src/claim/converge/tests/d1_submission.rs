//! D1：跟进门槛按 send_input 工具输出里的 submission_id（X）精确定案。
//! 上游语义：跟进开新轮时 X 等于新轮轮号；并入活动轮时 X 是不会成为轮号的随机值；
//! 没提交成功时工具输出是错误文本，没有 submission_id。
use super::causal_pairing::{assert_no_alarm, expire_gate_unconfirmed, finish, op, C};
use super::placeholder::replies;
use super::*;

// ─── 辅助函数（照抄 d1_gate.rs 的私有实现，保持同样的事件形状） ───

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

/// 父线程 raw 里任意形状的条目。
fn parent_raw(m: &mut Machine, item: serde_json::Value) -> Vec<Action> {
    apply(
        m,
        Event::Notification {
            method: "rawResponseItem/completed".into(),
            params: Some(json!({"threadId":P,"turnId":T,"item":item})),
        },
    )
}

/// send_input 的工具输出：JSON 文本形状（上游最常见的形状）。
fn send_input_output(m: &mut Machine, item: &str, submission: &str) -> Vec<Action> {
    parent_raw(
        m,
        json!({"type":"function_call_output","call_id":item,
            "output":json!({"submission_id":submission}).to_string()}),
    )
}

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

fn gate(m: &Machine, item: &str) -> crate::relations::FollowupGate {
    op(m, item).send_input_gate.clone().expect("门槛")
}

/// 前置：门槛确实开着且还没拿到 X。
fn assert_gate_open_without_x(m: &Machine) {
    assert!(op(m, "跟进").send_input_gate_open(), "前置：门槛开着");
    assert_eq!(gate(m, "跟进").submission, None, "前置：还没拿到 X");
    assert!(
        op(m, "跟进").proven_turns.is_empty(),
        "前置：门槛未解开时不证明任何轮"
    );
}

fn stash_key() -> EvidenceKey {
    EvidenceKey {
        parent_thread_id: P.into(),
        parent_turn_id: T.into(),
        item_id: "跟进".into(),
    }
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

fn discovery_count(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter_map(discovery_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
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

/// 让这批之后的下一次回读发起：已排队的直接用；处于退避时触发重试定时器。
fn next_batch(m: &mut Machine, rest: Vec<Action>) -> Vec<Action> {
    if discovery_count(&rest) > 0 {
        return rest;
    }
    if m.convergences.progress[R].retry_at.is_some() {
        let mut actions = rest;
        actions.extend(retry(m));
        return actions;
    }
    rest
}

fn unbound_left(m: &Machine) -> bool {
    m.relations
        .bindings
        .values()
        .any(|b| b.status == BindingStatus::Unbound)
}

// ─── 1. 工具输出解析 ───
// parse_send_input_output 在 relations 的私有子模块 v2_pairing 里（pub(super)），
// 本测试模块够不着；按「只新增测试、不改产品代码」的约束，改由真实 raw 事件驱动、
// 看门槛是否记下 X 来覆盖同一组输入形状。

#[test]
fn d1x_工具输出三种形状都能取到submission_id() {
    let cases = [
        (
            "JSON 文本",
            json!(json!({"submission_id":"X文本"}).to_string()),
            "X文本",
        ),
        (
            "content 数组里的 text",
            json!({"content":[{"type":"output_text","text":json!({"submission_id":"X数组"}).to_string()}]}),
            "X数组",
        ),
        (
            "裸数组里的 text",
            json!([{"type":"input_text","text":json!({"submission_id":"X裸数组"}).to_string()}]),
            "X裸数组",
        ),
        (
            "对象直接带 submission_id",
            json!({"submission_id":"X对象"}),
            "X对象",
        ),
    ];
    for (name, output, expected) in cases {
        let (mut m, _mock) = gate_setup();
        assert_gate_open_without_x(&m);
        parent_raw(
            &mut m,
            json!({"type":"function_call_output","call_id":"跟进","output":output}),
        );
        assert_eq!(
            gate(&m, "跟进").submission.as_deref(),
            Some(expected),
            "{name}：必须取到 submission_id"
        );
    }
}

#[test]
fn d1x_工具输出无效形状一律忽略() {
    let cases = [
        (
            "错误文本",
            json!({"type":"function_call_output","call_id":"跟进","output":"agent not found: 子"}),
        ),
        (
            "缺 call_id",
            json!({"type":"function_call_output","output":json!({"submission_id":"X"}).to_string()}),
        ),
        (
            "call_id 为空串",
            json!({"type":"function_call_output","call_id":"","output":json!({"submission_id":"X"}).to_string()}),
        ),
        (
            "type 不是 function_call_output",
            json!({"type":"custom_tool_call_output","call_id":"跟进","output":json!({"submission_id":"X"}).to_string()}),
        ),
        (
            "submission_id 为空串",
            json!({"type":"function_call_output","call_id":"跟进","output":json!({"submission_id":""}).to_string()}),
        ),
        (
            "submission_id 不是字符串",
            json!({"type":"function_call_output","call_id":"跟进","output":json!({"submission_id":7}).to_string()}),
        ),
    ];
    for (name, item) in cases {
        let (mut m, _mock) = gate_setup();
        assert_gate_open_without_x(&m);
        parent_raw(&mut m, item);
        assert_eq!(gate(&m, "跟进").submission, None, "{name}：不能当成 X");
        assert!(
            m.relations.aux.send_input_submissions.is_empty(),
            "{name}：也不能进暂存表"
        );
        assert!(
            op(&m, "跟进").send_input_gate_open(),
            "{name}：门槛保持未决"
        );
    }
}

// ─── 2. 工具输出早于门槛登记到达 ───

#[test]
fn d1x_工具输出早于登记时登记后取用暂存的x() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    let mut all = send_input_output(&mut m, "跟进", "T2");
    assert_eq!(
        m.relations
            .aux
            .send_input_submissions
            .get(&stash_key())
            .map(|(x, epoch, _)| (x.as_str(), *epoch)),
        Some(("T2", m.relations.conn_epoch)),
        "前置：操作还没登记，X 先按操作键暂存"
    );
    all.extend(send_input_started(&mut m, "跟进"));
    all.extend(send_input_completed(&mut m, "跟进"));
    assert!(op(&m, "跟进").send_input_gate.is_some(), "前置：门槛已登记");
    assert_eq!(
        gate(&m, "跟进").submission.as_deref(),
        Some("T2"),
        "登记门槛时必须取用暂存的 X（不取用则门槛只能等到硬上限）"
    );
    assert!(
        !m.relations
            .aux
            .send_input_submissions
            .contains_key(&stash_key()),
        "取用后暂存必须清掉"
    );
    assert!(
        op(&m, "跟进").send_input_gate_open(),
        "X 轮还没出现，门槛仍开着"
    );
    all.extend(complete(&mut m, &mut mock, C, "T1", "completed"));
    assert!(op(&m, "跟进").proven_turns.is_empty());
    all.extend(apply(&mut m, mock.turn_started(C, "T2")));
    assert!(proven(&m, "跟进", "T2"), "X 轮出现即配对");
    assert!(!proven(&m, "跟进", "T1"));
    assert!(m.binding(C, "T2").is_some());
    all.extend(complete(&mut m, &mut mock, C, "T2", "completed"));
    all.extend(finish(&mut m, &mut mock));
    assert!(op(&m, "跟进").failure.is_none());
    assert!(!unbound_left(&m), "正常路径不能留下未绑定记录");
    assert_no_alarm(&all);
}

#[test]
fn d1x_换代前暂存的x不被取用() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    parent_raw_seen(&mut m);
    wait_terminal_snapshot(&mut m, "等待");
    send_input_output(&mut m, "跟进", "T2");
    let old_epoch = m.relations.conn_epoch;
    assert_eq!(
        m.relations
            .aux
            .send_input_submissions
            .get(&stash_key())
            .map(|(x, epoch, _)| (x.as_str(), *epoch)),
        Some(("T2", old_epoch)),
        "前置：旧代际暂存了 X"
    );
    // 直接加 conn_epoch 会让派生绑定、活动轮观察一并失效、门槛根本不登记；
    // 这里只把暂存项改成另一连接代际留下的，其余状态保持当前代际。
    m.relations.aux.send_input_submissions.insert(
        stash_key(),
        ("T2".to_owned(), old_epoch.wrapping_add(7), m.clock.mono_ms),
    );
    send_input_started(&mut m, "跟进");
    assert!(op(&m, "跟进").send_input_gate.is_some(), "前置：门槛已登记");
    assert_eq!(
        gate(&m, "跟进").submission,
        None,
        "旧代际暂存的 X 不能被新代际的门槛取用"
    );
    assert!(op(&m, "跟进").send_input_gate_open());
    complete(&mut m, &mut mock, C, "T1", "completed");
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(
        !proven(&m, "跟进", "T2"),
        "没有本代际的 X，新轮不能配给这次跟进"
    );
}

// ─── 3. 父线程从没送过 raw ───

#[test]
fn d1x_父线程没送过raw不开门槛按现行规则当步处理() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    wait_terminal_snapshot(&mut m, "等待");
    assert!(
        !m.relations.aux.v2_raw_threads.contains_key(P),
        "前置：父线程从没送过 raw"
    );
    assert!(
        m.convergences.ledgers.get(R).is_some_and(|l| l
            .snapshot_hints
            .contains_key(&(C.to_string(), "T1".to_string()))),
        "前置：有未答复的终态提示（其余门槛条件都成立）"
    );
    send_input_started(&mut m, "跟进");
    assert!(
        op(&m, "跟进").send_input_gate.is_none(),
        "拿不到 X 时不设门槛"
    );
    assert!(proven(&m, "跟进", "T1"), "按现行规则当步并入活动轮");

    // 对照：同样的场景父线程送过 raw，门槛就开。
    let (m, _mock) = gate_setup();
    assert!(
        op(&m, "跟进").send_input_gate.is_some(),
        "对照：送过 raw 时开门槛"
    );
}

// ─── 4. 拿到 X 之前发起的回读不定案 ───

#[test]
fn d1x_拿到x之前的回读有新轮也不定案() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    // T2 只出现在回读里。
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"T2","status":"inProgress"}));
    assert_gate_open_without_x(&m);
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "前置：拿到 X 之前发起了回读");
    let (_, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(
        m.relations.aux.observed[C].iter().any(|t| t.turn == "T2"),
        "前置：回读已把 T2 带进本地观察"
    );
    assert!(
        !proven(&m, "跟进", "T2"),
        "没有 X 时不能按「唯一新轮」推断配 T2"
    );
    assert!(!proven(&m, "跟进", "T1"));
    assert_eq!(op(&m, "跟进").failure, None);
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛保持未决");

    let mut after = send_input_output(&mut m, "跟进", "T2");
    after.extend(rest);
    let after = next_batch(&mut m, after);
    replies(&mut m, &mock, after);
    assert!(proven(&m, "跟进", "T2"), "拿到 X=T2 后配 T2");
    assert!(!proven(&m, "跟进", "T1"));
    assert!(m.binding(C, "T2").is_some());
}

#[test]
fn d1x_回读在途时才拿到x这批不定案() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    assert_gate_open_without_x(&m);
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "前置：回读已在途");
    // X 在回读在途期间到达；这批回读发起时还没有 X，读不到 X 也不能据此定案。
    send_input_output(&mut m, "跟进", "随机-在途");
    assert!(gate(&m, "跟进").discovery_needed, "拿到 X 后需要一批新回读");
    let (_, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(
        !proven(&m, "跟进", "T1"),
        "拿到 X 之前发起的回读不能用来判并入"
    );
    assert!(op(&m, "跟进").send_input_gate_open());
    assert!(
        discovery_count(&rest) > 0 || m.convergences.progress[R].retry_at.is_some(),
        "必须安排拿到 X 之后的新回读"
    );
}

// ─── 5. 两个新轮，X 指定其中一个 ───

#[test]
fn d1x_两个新轮只配x那一轮() {
    let (mut m, mut mock) = gate_setup();
    let mut all = complete(&mut m, &mut mock, C, "T1", "completed");
    {
        let turns = mock.threads.get_mut(C).unwrap()["turns"]
            .as_array_mut()
            .unwrap();
        turns.push(json!({"id":"T2","status":"inProgress"}));
        turns.push(json!({"id":"T3","status":"inProgress"}));
    }
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    let (seen, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    all.extend(seen);
    assert!(op(&m, "跟进").send_input_gate_open(), "前置：门槛开着");
    assert!(
        ["T2", "T3"]
            .iter()
            .all(|t| m.relations.aux.observed[C].iter().any(|o| o.turn == *t)),
        "前置：T2、T3 都已观察到"
    );
    assert_ne!(
        op(&m, "跟进").failure.as_deref(),
        Some("首轮身份不明"),
        "拿到 X 之前两个新轮不能判首轮身份不明"
    );
    let mut after = send_input_output(&mut m, "跟进", "T3");
    after.extend(rest);
    let after = next_batch(&mut m, after);
    all.extend(replies(&mut m, &mock, after));
    assert!(proven(&m, "跟进", "T3"), "只配 X=T3");
    assert!(!proven(&m, "跟进", "T2"), "T2 不是这次跟进开的轮");
    assert_eq!(op(&m, "跟进").failure, None, "不能判首轮身份不明");
    assert!(m.binding(C, "T3").is_some());
    assert!(m.binding(C, "T2").is_none(), "T2 不能绑到本运行");
    let actions = complete(&mut m, &mut mock, C, "T3", "completed");
    all.extend(replies(&mut m, &mock, actions));
    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    all.extend(replies(&mut m, &mock, actions));
    all.extend(finish(&mut m, &mut mock));
    assert_no_alarm(&all);
}

// ─── 5b. 方案甲精确边界 ───

#[test]
fn d1x_回读有提交号但本地观察缺失仍精确绑定() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_output(&mut m, "跟进", "T2");
    // T2 只在完整回读里出现，且缺状态；发现应用不会把它放进本地观察表。
    // 轮号逐字等于 X 本身已是精确证据，不能先定案再因零匹配挂起。
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"T2"}));
    assert!(
        !m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T2"),
        "前置：本地观察表没有 T2"
    );
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(proven(&m, "跟进", "T2"), "回读里的 X 必须直接落实归属");
    assert!(
        m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T2"),
        "落实归属前必须把 X 补进本地观察表"
    );
    assert!(!op(&m, "跟进").send_input_gate_open(), "不能因零匹配挂起");
    assert!(m.relations.aux.spawn_waits.get(C) != Some(&op(&m, "跟进").key));
}

#[test]
fn d1x_steered输入在下一轮被消费也不误配() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    apply(&mut m, mock.turn_started(C, "T2"));
    send_input_output(&mut m, "跟进", "随机-steered");
    assert!(
        !proven(&m, "跟进", "T2"),
        "随机 X 不等于 T2；即使输入后来可能被 T2 消费也不能推断"
    );
    assert!(!proven(&m, "跟进", "T1"));
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1x_接手时前一次已见提交号则精确保留() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_output(&mut m, "跟进", "T2");
    // 模拟完整回读已经先把 X 写进观察表、但发现批次尚未结算；此时接手要按已见 X 精确定案。
    m.relations
        .aux
        .observed
        .entry(C.into())
        .or_default()
        .push_back(crate::relations::TurnObservation {
            turn: "T2".into(),
            started: true,
            completed: false,
            seen_ms: m.clock.mono_ms,
        });
    assert!(
        !proven(&m, "跟进", "T2"),
        "前置：批次未结算时第一次尚未配 T2"
    );
    send_input_started(&mut m, "跟进二");
    assert!(proven(&m, "跟进", "T2"), "接手时前一次已见 X，必须精确保留");
    assert_eq!(op(&m, "跟进").failure, None);
    assert!(
        op(&m, "跟进二").failure.is_none(),
        "第二次接手后按自己的证据继续，不继承第一次结论"
    );
}

#[test]
fn d1x_接手时前一次拿到提交号但未见x轮则未确认() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_output(&mut m, "跟进", "T2");
    assert!(
        !m.relations.aux.observed[C]
            .iter()
            .any(|turn| turn.turn == "T2"),
        "前置：第一次拿到了 X=T2，但本地还没见到 X 轮"
    );
    send_input_started(&mut m, "跟进二");
    assert_eq!(op(&m, "跟进").outcome, EvidenceOutcome::Unproven);
    assert_eq!(op(&m, "跟进").failure.as_deref(), Some("归属未确认"));
    assert!(
        !proven(&m, "跟进", "T2"),
        "只拿到 X、还没观察到 X 轮时不能精确定案"
    );
    assert!(
        !gate(&m, "跟进").exact_turn && gate(&m, "跟进").turn == "T1",
        "未确认收尾不能改写这次调用原等待的 Tk"
    );
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
    assert!(
        op(&m, "跟进二").failure.is_none() && op(&m, "跟进二").proven_turns.is_empty(),
        "第二次接手后按自己的证据继续"
    );
}

#[test]
fn d1x_回读没有提交号时不安排重读() {
    let (mut m, _mock) = gate_setup();
    send_input_output(&mut m, "跟进", "随机-不重读");
    // 模拟拿到 X 后的那批发现已经发起：发现启动时清掉重读标记。
    if let Some(gate) = m
        .relations
        .operations
        .get_mut(&stash_key())
        .and_then(|operation| operation.send_input_gate.as_mut())
    {
        gate.discovery_needed = false;
    }
    let verified = std::collections::BTreeMap::from([(
        C.to_owned(),
        vec![("T1".to_owned(), "completed".to_owned())],
    )]);
    let mut actions = vec![];
    m.resolve_send_input_gates_from_discovery(R, &verified, &mut actions);
    assert!(
        !gate(&m, "跟进").discovery_needed,
        "完整回读没有 X 时不能重新置重读标记"
    );
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛保持到硬上限");
}

#[test]
fn d1x_回读未覆盖接收方时下一批再读并精确绑定() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_output(&mut m, "跟进", "T2");
    // 发现启动会清掉重读标记；本批没覆盖接收方时必须重新置上，不能凭缺失推断。
    if let Some(gate) = m
        .relations
        .operations
        .get_mut(&stash_key())
        .and_then(|operation| operation.send_input_gate.as_mut())
    {
        gate.discovery_needed = false;
    }
    let mut direct_actions = vec![];
    m.resolve_send_input_gates_from_discovery(
        R,
        &std::collections::BTreeMap::new(),
        &mut direct_actions,
    );
    assert!(
        gate(&m, "跟进").discovery_needed,
        "回读没读完接收方时必须保留到下一批核实"
    );
    // 模拟这一批没有覆盖接收方：成员上下文与上游列表都暂时没有它。
    let mut child = mock.threads.remove(C).expect("前置：接收方在 mock 中");
    if let Some(context) = m.relations.contexts.get_mut(R) {
        context.members.remove(C);
    }
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "前置：拿到 X 后的第一批回读");
    let (_, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(
        discovery_count(&rest) > 0 || m.convergences.progress[R].retry_at.is_some(),
        "本批没读完接收方时必须留到下一批再读"
    );
    child["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"T2","status":"inProgress"}));
    mock.threads.insert(C.into(), child);
    let next = next_batch(&mut m, rest);
    assert!(discovery_count(&next) > 0, "前置：第二批回读已发起");
    replies(&mut m, &mock, next);
    assert!(proven(&m, "跟进", "T2"), "第二批读到 X 后必须精确绑定");
    assert!(!proven(&m, "跟进", "T1"));
}

#[test]
fn d1x_未确认时接收方正文全文仍可回读() {
    let (mut m, mut mock) = gate_setup();
    m.convergences.test_read = None;
    send_input_output(&mut m, "跟进", "随机-全文");
    expire_gate_unconfirmed(&mut m, "跟进");
    let actions = complete(&mut m, &mut mock, C, "T1", "completed");
    let mut all = replies(&mut m, &mock, actions);
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    all.extend(replies(&mut m, &mock, actions));
    let read = all
        .iter()
        .find_map(|action| match action {
            Action::Request(context)
                if matches!(
                    context.operation,
                    crate::claim::Operation::ChildResultRead { .. }
                ) =>
            {
                Some(context.clone())
            }
            _ => None,
        })
        .expect("未确认不能挡住 Tk 既有结果的现有读取路径");
    let long = "接收方这一轮的正文必须完整回读，而不是只剩日志里的二百四十字摘要。".repeat(8);
    assert!(long.chars().count() > 240, "前置：正文超过日志摘要上限");
    let actions = apply(
        &mut m,
        Event::Reply {
            context: read,
            result: Ok(crate::test_support::status_read::items_page(
                "T1",
                &[json!({"type":"agentMessage","text":long.clone()})],
                None,
            )),
        },
    );
    let request = actions
        .iter()
        .find_map(|action| match action {
            Action::Request(context)
                if matches!(
                    context.operation,
                    crate::claim::Operation::StartReconciliation { .. }
                ) =>
            {
                Some(context)
            }
            _ => None,
        })
        .expect("完整正文读完后必须进入现有汇总投递");
    let input = request.params.as_ref().unwrap()["input"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        input.contains(&long),
        "现有结果读取路径必须带回超过 240 字的完整正文"
    );
}

// ─── 6. X 是随机值（并入活动轮） ───

#[test]
fn d1x_随机x且tk仍在进行时到期未确认() {
    let (mut m, mut mock) = gate_setup();
    assert_gate_open_without_x(&m);
    // 没有 X 时，回读说 T1 仍在进行也不定案（旧推断会当场并入 T1）。
    let mut all = complete(&mut m, &mut mock, P, T, "completed");
    let (seen, rest) = replies_until_next_discovery(&mut m, &mock, all.clone());
    all.extend(seen);
    assert!(
        !proven(&m, "跟进", "T1"),
        "没有 X 时不能靠回读推断并入（退回旧推断会在此并入 T1）"
    );
    assert!(op(&m, "跟进").send_input_gate_open());

    let mut after = send_input_output(&mut m, "跟进", "随机-a");
    after.extend(rest);
    let after = next_batch(&mut m, after);
    all.extend(replies(&mut m, &mock, after));
    assert!(
        !proven(&m, "跟进", "T1"),
        "拿到随机 X 后的回读没有 X，不能并入 T1"
    );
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
    assert!(!unbound_left(&m), "正常路径不能留下未绑定记录");
    assert_no_alarm(&all);
}

#[test]
fn d1x_随机x且tk已结束时到期未确认() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    assert_gate_open_without_x(&m);
    let x_ms = m.clock.mono_ms;
    send_input_output(&mut m, "跟进", "随机-b");
    assert_eq!(
        gate(&m, "跟进").submission.as_deref(),
        Some("随机-b"),
        "前置：门槛拿到 X"
    );
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert_eq!(discovery_count(&actions), 1, "前置：拿到 X 之后发起了回读");
    let (_, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(
        !proven(&m, "跟进", "T1"),
        "Tk 已结束、刚拿到 X 的那批回读没有 X：新轮通知可能还没到，不能并入"
    );
    assert!(op(&m, "跟进").send_input_gate_open(), "门槛保持未决");
    assert_eq!(op(&m, "跟进").failure, None);

    m.clock.mono_ms = x_ms + EVIDENCE_TTL_MS + 1;
    m.clock.now_ms += EVIDENCE_TTL_MS + 1;
    let after = next_batch(&mut m, rest);
    if discovery_count(&after) > 0 {
        replies(&mut m, &mock, after);
    }
    assert!(
        !proven(&m, "跟进", "T1"),
        "等待窗口不是归属证据，回读仍没有 X 时不能并入 T1"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert_eq!(
        m.binding(C, "T1").map(|binding| binding.status.clone()),
        Some(BindingStatus::Bound),
        "未确认不能降级 Tk 已有绑定"
    );
}

#[test]
fn d1x_随机x回读没有x随后x轮通知到达配x不并入() {
    let (mut m, mut mock) = gate_setup();
    let mut all = complete(&mut m, &mut mock, C, "T1", "completed");
    assert_gate_open_without_x(&m);
    all.extend(send_input_output(&mut m, "跟进", "T2"));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    let (seen, rest) = replies_until_next_discovery(&mut m, &mock, actions);
    all.extend(seen);
    assert!(
        !proven(&m, "跟进", "T1"),
        "Tk 已结束、回读还没有 X：不能并入"
    );
    assert!(op(&m, "跟进").send_input_gate_open());
    all.extend(apply(&mut m, mock.turn_started(C, "T2")));
    assert!(proven(&m, "跟进", "T2"), "X 轮通知到达即配 X");
    assert!(!proven(&m, "跟进", "T1"), "不能并入 T1");
    all.extend(replies(&mut m, &mock, rest));
    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    all.extend(replies(&mut m, &mock, actions));
    all.extend(finish(&mut m, &mut mock));
    assert!(!unbound_left(&m), "正常路径不能留下未绑定记录");
    assert_no_alarm(&all);
}

// ─── 7. 没提交成功：错误文本 ───

#[test]
fn d1x_错误文本输出不定案到硬上限按未证明释放() {
    let (mut m, mut mock) = gate_setup();
    send_input_completed(&mut m, "跟进");
    assert_gate_open_without_x(&m);
    parent_raw(
        &mut m,
        json!({"type":"function_call_output","call_id":"跟进","output":"failed to send input: agent is closed"}),
    );
    assert_eq!(gate(&m, "跟进").submission, None, "错误文本不是 X");
    complete(&mut m, &mut mock, C, "T1", "completed");
    apply(&mut m, mock.turn_started(C, "T2"));
    assert!(
        !proven(&m, "跟进", "T2"),
        "没有 X 时新轮不能配给这次跟进（退回旧推断会配 T2）"
    );
    assert!(op(&m, "跟进").send_input_gate_open(), "不定案");
    let key = op(&m, "跟进").key.clone();
    m.convergence_sync_facts(R);
    assert!(
        m.convergences.ledgers[R].pending.contains(&key),
        "前置：门槛操作仍计入 pending"
    );
    let due = gate(&m, "跟进").registered_ms + crate::relations::GATE_MAX_MS;
    assert_eq!(
        m.relations.aux.sweep.map(|(at, _)| at),
        Some(due),
        "门槛硬上限必须排进扫描点"
    );
    expire_gate_unconfirmed(&mut m, "跟进");
    assert!(op(&m, "跟进").proven_turns.is_empty());
    assert!(
        m.relations.aux.spawn_waits.get(C) != Some(&key),
        "到上限必须释放这次跟进的等待位"
    );
    m.convergence_sync_facts(R);
    assert!(
        !m.convergences.ledgers[R].pending.contains(&key),
        "到上限定案后必须释放运行账本 pending"
    );
}

#[test]
fn d1x_发现在读时拿到提交号_本批完整读到x当批精确绑定() {
    let (mut m, mut mock) = gate_setup();
    complete(&mut m, &mut mock, C, "T1", "completed");
    // X 的轮只在完整回读里出现且缺状态，不会进本地观察表。
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"T2"}));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    assert!(discovery_count(&actions) > 0, "前置：一批发现已发起");
    send_input_output(&mut m, "跟进", "T2");
    assert!(
        gate(&m, "跟进").discovery_needed,
        "前置：X 在本批读完前到达"
    );
    let (_, _rest) = replies_until_next_discovery(&mut m, &mock, actions);
    assert!(proven(&m, "跟进", "T2"), "本批完整读到 X 必须当批精确绑定");
}

#[test]
fn d1x_归属未确认行定位到这次调用本身() {
    let (mut m, _mock) = gate_setup();
    let actions = expire_gate_unconfirmed(&mut m, "跟进");
    let mut rows = vec![];
    for action in &actions {
        let Action::Store(crate::store::StoreOp::AppendLog { lines, .. }) = action else {
            continue;
        };
        for line in lines {
            let Some((_, payload)) = line.split_once("\t@cxb2 ") else {
                continue;
            };
            let row: serde_json::Value = serde_json::from_str(payload).unwrap();
            if row["attribution"] == "unconfirmed" && row["itemId"] == "跟进" {
                rows.push(row);
            }
        }
    }
    assert_eq!(rows.len(), 1, "这次调用只写一行：{rows:?}");
    let row = &rows[0];
    assert_eq!(row["threadId"], P, "threadId 必须是这次调用所在的父线程");
    assert_eq!(row["turnId"], T, "turnId 必须是这次调用所在的父轮");
    assert_eq!(
        row["sourceRole"], "run",
        "父线程是根线程时 sourceRole 为 run"
    );
    assert!(
        row["summary"].as_str().unwrap().contains(C),
        "接收方线程必须写进正文：{row}"
    );
}
