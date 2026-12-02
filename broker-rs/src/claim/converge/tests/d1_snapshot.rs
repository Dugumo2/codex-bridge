//! D1：父快照只登记待核实提示，不结束或改写子线程活动轮。
use super::causal_pairing::{assert_no_alarm, finish, C};
use super::placeholder::replies;
use super::*;
use crate::relations::convergence::ConvergenceLedger;

fn snapshot(item: &str, tool: &str, completed: bool, child_status: &str) -> Event {
    let mut states = serde_json::Map::new();
    states.insert(C.into(), json!({"status": child_status}));
    Event::Notification {
        method: if completed { "item/completed" } else { "item/started" }.into(),
        params: Some(json!({
            "threadId": P,
            "turnId": T,
            "item": {
                "id": item,
                "type": "collabAgentToolCall",
                "tool": tool,
                "status": if completed { "completed" } else { "inProgress" },
                "senderThreadId": P,
                "receiverThreadIds": [C],
                "agentsStates": serde_json::Value::Object(states),
            }
        })),
    }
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
    assert_eq!(activity_result(m, "T2"), None, "T2 的活动结果不能被快照改写");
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
        .filter(|action| matches!(
            action,
            Action::Request(context)
                if matches!(&context.operation, crate::claim::Operation::ResultRead(read)
                    if read.thread_id == C && read.turn_id == "T2")
        ))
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
        assert!(m.convergences.ledgers.get(R).is_none());
    }
}

fn run_snapshot_order(snapshot_first: bool) -> (ConvergenceLedger, Vec<Action>) {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
    complete(&mut m, &mut mock, C, "T1", "completed");
    let mut all = vec![];
    send_input_started(&mut m, "跟进");
    if snapshot_first {
        all.extend(apply(&mut m, snapshot("跟进", "sendInput", true, "completed")));
    }
    let actions = apply(&mut m, mock.turn_started(C, "T2"));
    all.extend(replies(&mut m, &mock, actions));
    if !snapshot_first {
        all.extend(apply(&mut m, snapshot("跟进", "sendInput", true, "completed")));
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
    assert_eq!(activity_result(&m, "T1"), Some(ActivityResultStatus::Completed));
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
    assert_eq!(activity_result(&m, "T2"), Some(ActivityResultStatus::Completed));
    complete(&mut m, &mut mock, P, T, "completed");
}

#[test]
fn d1_防御性failed和not_loaded快照也不结束活动轮() {
    for status in ["failed", "notLoaded"] {
        let (mut m, mut mock) = setup();
        spawn(&mut m, &mut mock, P, T, C, "派生", "T1");
        apply(&mut m, snapshot("等待", "wait", true, status));
        assert!(!turn_completed_flag(&m, "T1"), "{status} 快照不能结束活动轮");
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
