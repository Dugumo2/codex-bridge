//! D1：父快照只登记待核实提示，不结束或改写子线程活动轮。
use super::causal_pairing::{assert_no_alarm, finish, C};
use super::placeholder::replies;
use super::*;
use crate::relations::convergence::ConvergenceLedger;
use crate::relations::rollout_pairing::{ReadTicket, ReadTicketState};

fn snapshot_on(
    parent: &str,
    parent_turn: &str,
    child: &str,
    item: &str,
    tool: &str,
    completed: bool,
    child_status: &str,
) -> Event {
    let mut states = serde_json::Map::new();
    states.insert(child.into(), json!({"status": child_status}));
    Event::Notification {
        method: if completed {
            "item/completed"
        } else {
            "item/started"
        }
        .into(),
        params: Some(json!({
            "threadId": parent,
            "turnId": parent_turn,
            "item": {
                "id": item,
                "type": "collabAgentToolCall",
                "tool": tool,
                "status": if completed { "completed" } else { "inProgress" },
                "senderThreadId": parent,
                "receiverThreadIds": [child],
                "agentsStates": serde_json::Value::Object(states),
            }
        })),
    }
}

fn snapshot(item: &str, tool: &str, completed: bool, child_status: &str) -> Event {
    snapshot_on(P, T, C, item, tool, completed, child_status)
}

fn send_input_started(m: &mut Machine, item: &str) {
    let (started, _) = SubagentMock::v1_message("sendInput", P, T, item, C, false);
    apply(m, started);
}

fn turn_completed_flag(m: &Machine, turn: &str) -> bool {
    m.relations
        .aux
        .observed
        .get(C)
        .is_some_and(|turns| turns.iter().any(|t| t.turn == turn && t.completed))
}

fn activity_result(m: &Machine, turn: &str) -> Option<ActivityResultStatus> {
    m.convergences
        .observations
        .get(&(C.into(), turn.into()))
        .and_then(|o| o.result)
}

fn activity_kind(m: &Machine, turn: &str) -> MemberActivity {
    m.convergences
        .observations
        .get(&(C.into(), turn.into()))
        .map(|o| o.activity)
        .unwrap_or(MemberActivity::Unknown)
}

fn followup_with_new_turn(snapshot_status: &str) -> (Machine, SubagentMock) {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_started(&mut m, "跟进");
    apply(&mut m, mock.turn_started(C, "T2"));
    apply(&mut m, snapshot("跟进", "sendInput", true, snapshot_status));
    (m, mock)
}

fn assert_t2_not_ended(m: &Machine) {
    assert!(!turn_completed_flag(m, "T2"), "T2 的完成标志不能被快照置真");
    assert_eq!(
        activity_result(m, "T2"),
        None,
        "T2 的活动结果不能被快照改写"
    );
    assert_eq!(activity_kind(m, "T2"), MemberActivity::Running);
}

#[test]
fn d1_迟到completed快照不结束跟进新轮() {
    let (mut m, mut mock) = followup_with_new_turn("completed");
    assert_t2_not_ended(&m);

    let actions = complete(&mut m, &mut mock, P, T, "completed");
    let actions = replies(&mut m, &mock, actions);
    assert_eq!(m.runs.runs[R].state, RunState::Running);
    assert!(m.convergences.progress[R].reading.is_none());
    let result_reads: Vec<_> = actions
        .iter()
        .filter(|action| {
            matches!(
                action,
                Action::Request(context)
                    if matches!(&context.operation, crate::claim::Operation::ResultRead(read)
                        if read.thread_id == C && read.turn_id == "T2")
            )
        })
        .collect();
    assert!(result_reads.is_empty(), "不应提前读结果：{result_reads:?}");

    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    replies(&mut m, &mock, actions);
    finish(&mut m, &mut mock);
    assert!(m.runs.runs[R].children[0]
        .turn_ids
        .iter()
        .any(|turn| turn == "T2"));
}

#[test]
fn d1_interrupted和errored快照不改写跟进新轮结果() {
    for status in ["interrupted", "errored"] {
        let (mut m, mut mock) = followup_with_new_turn(status);
        assert_t2_not_ended(&m);
        let actions = complete(&mut m, &mut mock, P, T, "completed");
        replies(&mut m, &mock, actions);
        assert!(m.convergences.progress[R].reading.is_none());
        let actions = complete(&mut m, &mut mock, C, "T2", "completed");
        replies(&mut m, &mock, actions);
        finish(&mut m, &mut mock);
        assert!(!m.convergences.ledgers.contains_key(R));
    }
}

fn run_snapshot_order(snapshot_first: bool) -> (ConvergenceLedger, Vec<Action>) {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    complete(&mut m, &mut mock, C, "T1", "completed");
    let mut all = vec![];
    send_input_started(&mut m, "跟进");
    if snapshot_first {
        all.extend(apply(
            &mut m,
            snapshot("跟进", "sendInput", true, "completed"),
        ));
    }
    let actions = apply(&mut m, mock.turn_started(C, "T2"));
    all.extend(replies(&mut m, &mock, actions));
    if !snapshot_first {
        all.extend(apply(
            &mut m,
            snapshot("跟进", "sendInput", true, "completed"),
        ));
    }
    assert_t2_not_ended(&m);

    let actions = complete(&mut m, &mut mock, C, "T2", "completed");
    all.extend(replies(&mut m, &mock, actions));
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    all.extend(replies(&mut m, &mock, actions));
    for _ in 0..8 {
        if m.convergences.progress[R].reading.is_some() {
            break;
        }
        if m.convergences.progress[R].retry_at.is_none() {
            break;
        }
        let actions = retry(&mut m);
        all.extend(replies(&mut m, &mock, actions));
    }
    assert!(m.convergences.progress[R].reading.is_some());
    let ledger = m.convergences.ledgers[R].clone();
    confirm_parent_with_actions(&mut m, &mut all);
    let actions = complete(&mut m, &mut mock, P, "汇总轮", "completed");
    all.extend(replies(&mut m, &mock, actions));
    assert_eq!(m.runs.runs[R].state, RunState::Ended);
    assert_eq!(m.runs.runs[R].status, Some(RunStatus::Completed));
    (ledger, all)
}

#[test]
fn d1_正常成功路径两种到达顺序一致且零误报() {
    let (snapshot_first, actions_first) = run_snapshot_order(true);
    let (turn_first, actions_turn) = run_snapshot_order(false);
    let mut normalized_first = snapshot_first;
    let mut normalized_turn = turn_first;
    normalized_first.snapshot_hint_seq = 0;
    normalized_turn.snapshot_hint_seq = 0;
    assert_eq!(normalized_first, normalized_turn);
    assert_no_alarm(&actions_first);
    assert_no_alarm(&actions_turn);
}

#[test]
fn d1_wait快照不结束后由子轮完成通知结束() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    apply(&mut m, snapshot("等待", "wait", true, "completed"));
    assert!(!turn_completed_flag(&m, "T1"));
    assert_eq!(activity_result(&m, "T1"), None);

    complete(&mut m, &mut mock, C, "T1", "completed");
    assert!(turn_completed_flag(&m, "T1"));
    assert_eq!(
        activity_result(&m, "T1"),
        Some(ActivityResultStatus::Completed)
    );
}

#[test]
fn d1_真完成先到时后来的终态快照不再改写() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_started(&mut m, "跟进");
    apply(&mut m, mock.turn_started(C, "T2"));
    complete(&mut m, &mut mock, C, "T2", "completed");
    apply(&mut m, snapshot("跟进", "sendInput", true, "completed"));
    assert!(turn_completed_flag(&m, "T2"));
    assert_eq!(
        activity_result(&m, "T2"),
        Some(ActivityResultStatus::Completed)
    );
    complete(&mut m, &mut mock, P, T, "completed");
}

#[test]
fn d1_防御性failed和not_loaded快照也不结束活动轮() {
    for status in ["failed", "notLoaded"] {
        let (mut m, mut mock) = setup();
        spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
        apply(&mut m, snapshot("等待", "wait", true, status));
        assert!(
            !turn_completed_flag(&m, "T1"),
            "{status} 快照不能结束活动轮"
        );
        assert_eq!(activity_result(&m, "T1"), None);
        assert_eq!(activity_kind(&m, "T1"), MemberActivity::Running);
    }
}

#[test]
fn d1_close_agent关闭前running快照不结束也不记关闭() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    apply(&mut m, snapshot("关闭", "closeAgent", true, "running"));
    apply(&mut m, snapshot("等待启动", "wait", true, "pendingInit"));
    apply(&mut m, snapshot("等待关闭", "wait", true, "shutdown"));
    assert!(!turn_completed_flag(&m, "T1"));
    assert_eq!(activity_result(&m, "T1"), None);
    assert_eq!(activity_kind(&m, "T1"), MemberActivity::Running);
    assert!(!m.convergences.closed_threads.contains(C));
}

fn discovery_ops(actions: &[Action]) -> std::collections::BTreeSet<u64> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Request(context) => match &context.operation {
                crate::claim::Operation::Discovery { op_id, .. } => Some(*op_id),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn hint(m: &Machine, thread: &str, turn: &str) -> (u64, u64, u64) {
    let hint = &m.convergences.ledgers[R].snapshot_hints[&(thread.into(), turn.into())];
    (hint.verify_seq, hint.terminal_seq, hint.answer_seq)
}

fn terminal_hint_open(m: &Machine, thread: &str, turn: &str) -> bool {
    m.snapshot_terminal_hint_open(R, thread, turn)
}

fn reply_value(
    mock: &SubagentMock,
    context: &crate::claim::RequestContext,
    one_turn_per_page: bool,
) -> Option<serde_json::Value> {
    if let crate::claim::Operation::ResultRead(read) = &context.operation {
        return Some(
            json!({"data":[{"turnId":read.turn_id,"item":{"id":"结果","type":"agentMessage","text":"子任务完成","phase":"final_answer"}}],"nextCursor":null}),
        );
    }
    if !matches!(context.operation, crate::claim::Operation::Discovery { .. }) {
        return None;
    }
    Some(match context.method.as_str() {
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
            let params = context.params.as_ref().unwrap();
            let thread = params["threadId"].as_str().unwrap();
            let turns = mock.threads[thread]["turns"].as_array().unwrap();
            if !one_turn_per_page {
                json!({"data":turns,"nextCursor":null})
            } else {
                let start = params
                    .get("cursor")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|cursor| {
                        turns
                            .iter()
                            .position(|turn| turn["id"].as_str() == Some(cursor))
                            .map(|index| index + 1)
                    })
                    .unwrap_or(0);
                let end = (start + 1).min(turns.len());
                let data = &turns[start..end];
                let next = if end < turns.len() {
                    data.last().unwrap()["id"].clone()
                } else {
                    serde_json::Value::Null
                };
                json!({"data":data,"nextCursor":next})
            }
        }
        method => panic!("未预期发现请求 {method}"),
    })
}

fn replies_with_turn_pages(
    m: &mut Machine,
    mock: &SubagentMock,
    actions: Vec<Action>,
    one_turn_per_page: bool,
) -> (Vec<Action>, usize) {
    let mut all = actions.clone();
    let mut queue: std::collections::VecDeque<_> = actions.into();
    let mut turn_pages = 0;
    let mut count = 0;
    while let Some(action) = queue.pop_front() {
        count += 1;
        assert!(count < 512, "发现与结果读取回包链必须有界");
        let Action::Request(context) = action else {
            continue;
        };
        if context.method == "thread/turns/list" {
            turn_pages += 1;
        }
        let Some(value) = reply_value(mock, &context, one_turn_per_page) else {
            continue;
        };
        let next = apply(
            m,
            Event::Reply {
                context,
                result: Ok(value),
            },
        );
        all.extend(next.iter().cloned());
        queue.extend(next);
    }
    (all, turn_pages)
}

fn retrying_with_active_child() -> (Machine, SubagentMock) {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(
        m.convergences.progress[R].retry_at.is_some(),
        "活动轮未结束时发现完成应进入退避"
    );
    (m, mock)
}

#[test]
fn d1_收敛退避中的新终态提示立即引出新发现() {
    const G: &str = "孙";
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生子", "T1");
    spawn(&mut m, &mut mock, C, "T1", G, "派生孙", "孙轮");
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    replies(&mut m, &mock, actions);
    assert!(m.convergences.progress[R].retry_at.is_some());

    let actions = apply(
        &mut m,
        snapshot_on(C, "T1", G, "看孙", "wait", true, "completed"),
    );
    assert!(
        !discovery_ops(&actions).is_empty(),
        "新提示必须不等退避定时器，立即发起发现"
    );
    assert!(
        m.convergences.progress[R].retry_at.is_none(),
        "退避等待必须取消"
    );
}

#[test]
fn d1_分页回读补上一轮完成后进入汇总() {
    let (mut m, mut mock) = retrying_with_active_child();
    mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"id":"T0","status":"completed"}));
    let actions = apply(&mut m, snapshot("等待", "wait", true, "completed"));
    // 上游实际已完成，但完成通知没有到达 broker；只有回读分页能证明这一点。
    for turn in mock.threads.get_mut(C).unwrap()["turns"]
        .as_array_mut()
        .unwrap()
    {
        if turn["id"] == "T1" {
            turn["status"] = json!("completed");
        }
    }
    let (_, pages) = replies_with_turn_pages(&mut m, &mock, actions, true);
    assert!(pages >= 2, "回读必须真实走过至少两页，实际 {pages}");
    assert!(turn_completed_flag(&m, "T1"));
    assert_eq!(
        activity_result(&m, "T1"),
        Some(ActivityResultStatus::Completed)
    );

    finish(&mut m, &mut mock);
    assert!(m.runs.runs[R].children[0]
        .turn_ids
        .iter()
        .any(|turn| turn == "T1"));
}

fn apply_wait_snapshot(m: &mut Machine, item: &str, status: &str) -> Vec<Action> {
    apply(m, snapshot(item, "wait", true, status))
}

#[test]
fn d1_重复通知不重读而新来源重新打开终态提示() {
    let (mut m, mock) = retrying_with_active_child();
    let first = apply_wait_snapshot(&mut m, "等待甲", "completed");
    assert_eq!(discovery_ops(&first).len(), 1);
    for _ in 0..2 {
        let repeat = apply_wait_snapshot(&mut m, "等待甲", "completed");
        assert!(discovery_ops(&repeat).is_empty(), "同来源重放不引出发现");
    }
    replies(&mut m, &mock, first);
    assert!(!terminal_hint_open(&m, C, "T1"));
    let repeat = apply_wait_snapshot(&mut m, "等待甲", "completed");
    assert!(
        discovery_ops(&repeat).is_empty(),
        "答复后的同来源重放不引出发现"
    );

    let another = apply_wait_snapshot(&mut m, "等待乙", "completed");
    assert_eq!(discovery_ops(&another).len(), 1, "另一个条目必须再读一次");
    assert!(terminal_hint_open(&m, C, "T1"));
}

#[test]
fn d1_多条提示在收敛前合并进同一次发现() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    for item in ["等待甲", "等待乙", "等待丙"] {
        apply_wait_snapshot(&mut m, item, "completed");
    }
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    let (actions, _) = replies_with_turn_pages(&mut m, &mock, actions, false);
    assert_eq!(
        discovery_ops(&actions).len(),
        1,
        "收敛前到达的多条提示由第一次发现合并答复"
    );
    assert!(!terminal_hint_open(&m, C, "T1"));
}

#[test]
fn d1_pending_init只引核实不开终态门槛查询() {
    let (mut m, _mock) = retrying_with_active_child();
    let actions = apply_wait_snapshot(&mut m, "等待甲", "pendingInit");
    assert_eq!(discovery_ops(&actions).len(), 1);
    let (verify, terminal, _) = hint(&m, C, "T1");
    assert!(verify > 0);
    assert_eq!(terminal, 0);
    assert!(!terminal_hint_open(&m, C, "T1"));
}

#[test]
fn d1_旧批次不吞批后新提示() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    complete(&mut m, &mut mock, C, "T1", "completed");
    send_input_started(&mut m, "跟进");
    apply(&mut m, mock.turn_started(C, "T2"));
    let first = complete(&mut m, &mut mock, P, T, "completed");
    let first_op = discovery_ops(&first)
        .into_iter()
        .next()
        .expect("第一次发现");
    let work_epoch = m.convergences.ledgers[R].work_epoch;
    let mut all = first.clone();
    let mut queue = first;
    let c_check = |action: &Action, method: &str| match action {
        Action::Request(context) => {
            matches!(
                context.operation,
                crate::claim::Operation::Discovery { op_id, .. } if op_id == first_op
            ) && context.method == method
                && context.params.as_ref().unwrap()["threadId"].as_str() == Some(C)
        }
        _ => false,
    };
    while !queue.iter().any(|action| c_check(action, "thread/read"))
        || !queue
            .iter()
            .any(|action| c_check(action, "thread/goal/get"))
    {
        let pos = queue
            .iter()
            .position(|action| match action {
                Action::Request(context) => {
                    matches!(
                        context.operation,
                        crate::claim::Operation::Discovery { op_id, .. } if op_id == first_op
                    ) && !c_check(action, "thread/read")
                        && !c_check(action, "thread/goal/get")
                }
                _ => false,
            })
            .expect("先完成发现枚举，排出 C 的两条检查");
        let Action::Request(context) = queue.remove(pos) else {
            unreachable!()
        };
        let value = reply_value(&mock, &context, false).expect("枚举回包");
        let next = apply(
            &mut m,
            Event::Reply {
                context,
                result: Ok(value),
            },
        );
        all.extend(next.iter().cloned());
        queue.extend(next);
    }
    for method in ["thread/read", "thread/turns/list"] {
        let pos = queue
            .iter()
            .position(|action| c_check(action, method))
            .unwrap_or_else(|| panic!("必须发出 C 的 {method}"));
        let Action::Request(context) = queue.remove(pos) else {
            unreachable!()
        };
        let value = reply_value(&mock, &context, false).expect("回读回包");
        let next = apply(
            &mut m,
            Event::Reply {
                context,
                result: Ok(value),
            },
        );
        all.extend(next.iter().cloned());
        queue.extend(next);
    }
    assert_eq!(
        m.convergences.progress[R].discovery,
        Some((first_op, work_epoch)),
        "注入提示时第一次发现必须仍在进行"
    );
    // C 的轮次已经读完（T2 仍在进行），但批次尚未完成；这条提示只属于下一批。
    all.extend(apply(&mut m, snapshot("等待", "wait", true, "completed")));

    let mut second_started = false;
    while let Some(action) = queue.first().cloned() {
        queue.remove(0);
        let Action::Request(context) = action else {
            continue;
        };
        let crate::claim::Operation::Discovery { op_id, .. } = context.operation else {
            continue;
        };
        if op_id != first_op {
            second_started = true;
            break;
        }
        let Some(value) = reply_value(&mock, &context, false) else {
            continue;
        };
        let next = apply(
            &mut m,
            Event::Reply {
                context,
                result: Ok(value),
            },
        );
        all.extend(next.iter().cloned());
        queue.extend(next);
    }
    assert!(second_started, "旧批次完成后必须立即发起第二次发现");
    assert_ne!(
        m.convergences.ledgers[R].covered_epoch,
        Some(work_epoch),
        "批后提示未答复时不能盖覆盖标记"
    );
    let second: Vec<_> = all
        .into_iter()
        .filter(|action| match action {
            Action::Request(context) => matches!(
                context.operation,
                crate::claim::Operation::Discovery { op_id, .. } if op_id != first_op
            ),
            _ => false,
        })
        .collect();
    assert_eq!(discovery_ops(&second).len(), 1);
    replies(&mut m, &mock, second);
    assert_eq!(
        m.convergences.ledgers[R].covered_epoch,
        Some(work_epoch),
        "第二次发现答复后才允许覆盖"
    );
    let (verify, _, answer) = hint(&m, C, "T2");
    assert_eq!(verify, 1);
    assert_eq!(answer, 1, "第二次读到 T2 仍在进行后才算答复");
}

#[test]
fn d1_批内未核实不压住批后新提示() {
    const A: &str = "子甲";
    const B: &str = "子乙";
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, A, "派生甲", "甲轮");
    spawn(&mut m, &mut mock, P, T, B, "派生乙", "乙轮");
    let pre_batch = apply(
        &mut m,
        snapshot_on(P, T, A, "批内未核实", "wait", true, "completed"),
    );
    assert!(
        discovery_ops(&pre_batch).is_empty(),
        "父轮未结束时不能抢先发现"
    );
    let first = complete(&mut m, &mut mock, P, T, "completed");
    let first_op = discovery_ops(&first)
        .into_iter()
        .next()
        .expect("第一次发现");

    // 上游回读漏掉甲的活动轮是合法的未完成核实；乙的新提示登记在批次上限之后。
    mock.threads.get_mut(A).unwrap()["turns"] = json!([]);
    let post_batch = apply(
        &mut m,
        snapshot_on(P, T, B, "批后新提示", "wait", true, "completed"),
    );
    assert!(
        discovery_ops(&post_batch).is_empty(),
        "在途发现时不能重复发起"
    );

    let mut queue: std::collections::VecDeque<_> = first.into();
    let mut second_started = false;
    let mut count = 0;
    while let Some(action) = queue.pop_front() {
        count += 1;
        assert!(count < 512, "发现回包链必须有界");
        let Action::Request(context) = action else {
            continue;
        };
        if matches!(
            context.operation,
            crate::claim::Operation::Discovery { op_id, .. } if op_id != first_op
        ) {
            second_started = true;
            break;
        }
        let Some(value) = reply_value(&mock, &context, false) else {
            continue;
        };
        let next = apply(
            &mut m,
            Event::Reply {
                context,
                result: Ok(value),
            },
        );
        queue.extend(next);
    }
    assert!(
        second_started,
        "批后新提示必须在旧批完成当步引出新发现，即使批内另有未核实提示"
    );
    assert!(
        m.convergences.progress[R].retry_at.is_none(),
        "批后新提示不能走失败退避"
    );
    let (a_verify, _, a_answer) = hint(&m, A, "甲轮");
    let (b_verify, _, b_answer) = hint(&m, B, "乙轮");
    assert_eq!(a_answer, 0, "甲轮没进 verified_threads，不能答复");
    assert!(b_verify > a_verify, "乙提示必须登记在批次上限之后");
    assert_eq!(b_answer, 0, "批后乙提示不能被旧批次答复");
}

#[test]
fn d1_not_loaded重放仍使会话文件读失效() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    apply_wait_snapshot(&mut m, "未载", "notLoaded");
    m.relations.aux.rollout.rollout_reads.insert(
        1,
        ReadTicket {
            id: 1,
            thread: C.into(),
            conn_epoch: m.relations.conn_epoch,
            deadline: u64::MAX,
            state: ReadTicketState::Active,
        },
    );
    apply_wait_snapshot(&mut m, "未载", "notLoaded");
    assert_ne!(
        m.relations.aux.rollout.rollout_reads[&1].state,
        ReadTicketState::Active,
        "同来源重放也必须沿用 notLoaded 的会话文件读失效"
    );
}

#[test]
fn d1_来源槽溢出后重放和新来源都不再推进() {
    let (mut m, mock) = retrying_with_active_child();
    let first = apply_wait_snapshot(&mut m, "来源1", "completed");
    assert_eq!(discovery_ops(&first).len(), 1);
    for index in 2..=9 {
        apply_wait_snapshot(&mut m, &format!("来源{index}"), "completed");
    }
    let (all, _) = replies_with_turn_pages(&mut m, &mock, first, false);
    assert!(
        discovery_ops(&all).len() >= 2,
        "批内晚到的新来源按批次规则引出后续发现"
    );
    assert!(!terminal_hint_open(&m, C, "T1"));

    let before = m.convergences.progress[R].retry_at;
    assert!(before.is_some(), "回读答复后必须先处于退避");
    let actions = apply_wait_snapshot(&mut m, "来源9", "completed");
    assert!(
        discovery_ops(&actions).is_empty(),
        "来源9 重放不能再引出发现"
    );
    assert_eq!(
        m.convergences.progress[R].retry_at, before,
        "来源9 重放不能取消退避"
    );
    assert!(!terminal_hint_open(&m, C, "T1"));

    let reread = retry(&mut m);
    assert_eq!(discovery_ops(&reread).len(), 1, "退避后必须再完整回读一次");
    replies(&mut m, &mock, reread);
    assert!(
        m.convergences.progress[R].retry_at.is_some(),
        "第二次完整回读后必须重新进入退避"
    );

    let before = m.convergences.progress[R].retry_at;
    let actions = apply_wait_snapshot(&mut m, "来源10", "completed");
    assert!(discovery_ops(&actions).is_empty(), "来源10 不能再引出发现");
    assert_eq!(
        m.convergences.progress[R].retry_at, before,
        "来源10 不能取消退避"
    );
    assert!(!terminal_hint_open(&m, C, "T1"));

    let (mut control, control_mock) = retrying_with_active_child();
    let first = apply_wait_snapshot(&mut control, "未满1", "completed");
    replies(&mut control, &control_mock, first);
    let actions = apply_wait_snapshot(&mut control, "未满2", "completed");
    assert_eq!(discovery_ops(&actions).len(), 1, "槽未满的新来源仍推进");
    assert!(terminal_hint_open(&control, C, "T1"));
}
