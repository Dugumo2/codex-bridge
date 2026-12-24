//! 主动推送登记表、触发与保密边界测试。

use super::*;
use crate::inbox::{InboxOrigin, ReplyOutcome};
use crate::notify::{DeliverFailure, NotifyInput, NotifyTarget, Secret};
use crate::runs::types::{NotifyEvent, NotifyRecord, NotifyState, NotifyVia};
use crate::runs::{RunOpen, RunState, RunStatus};
use crate::store::StoreOp;
use crate::test_support::subagent::SubagentMock;

const TOKEN: &str = "cxb-test-token-0123456789abcdef";
const ENDPOINT: &str = r"\\.\pipe\LOCAL\cc-msg-0123456789abcdef0123456789abcdef";
const RUN: &str = "run-测试-000001";

fn target(endpoint: &str) -> NotifyTarget {
    NotifyTarget {
        endpoint: endpoint.into(),
        token: Secret::new(TOKEN.into()),
    }
}

fn register_input(endpoint: &str) -> crate::notify::registry::NotifyInputValue {
    crate::notify::registry::NotifyInputValue(NotifyInput::Register(target(endpoint)))
}

fn machine_with_run(run: &str) -> Machine {
    machine_with_named_run(run, "线程")
}

fn machine_with_named_run(run: &str, thread: &str) -> Machine {
    let mut machine = Machine::new(false);
    machine.clock.now_ms = 1_000;
    machine.record(thread).subscribed = true;
    machine.run_opened(
        RunOpen {
            thread_id: thread.into(),
            run_id: run.into(),
            conn: Some(1),
            kind: ReqKind::TurnStart,
            joined: false,
            input: "输入".into(),
            continued_from: None,
        },
        &mut vec![],
    );
    machine
}

fn complete_record(machine: &mut Machine, run: &str) {
    let record = machine.runs.runs.get_mut(run).expect("运行存在");
    record.status = Some(RunStatus::Completed);
}

fn notify_actions(actions: &[Action]) -> Vec<(u64, String, String)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notify {
                seq, target, text, ..
            } => Some((*seq, target.0.endpoint.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

fn batch_timer(actions: &[Action]) -> (String, u64) {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Schedule {
                kind: TimerKind::NotifyBatch { run, generation },
                ..
            } => Some((run.clone(), *generation)),
            _ => None,
        })
        .expect("应登记推送批量计时")
}

fn add_item(machine: &mut Machine, run: &str, method: &str, n: u64, actions: &mut Vec<Action>) {
    machine.inbox_register_request(
        InboxOrigin {
            thread_id: "线程".into(),
            claim_id: 1,
            run_id: Some(run.into()),
            turn_id: Some("本轮".into()),
        },
        HeldRequest {
            id: json!(format!("srv-{n}")),
            forward_id: format!("fw-{n}"),
            method: method.into(),
            params: Some(json!({"threadId":"线程","turnId":"本轮"})),
        },
        Some(machine.clock.now_ms + 60_000),
        actions,
    );
}

fn connected(machine: &mut Machine, conn: u64) {
    apply(machine, Event::Connected { conn });
    apply(machine, Event::Initialized { conn, cxb: true });
}

#[test]
fn 登记终态投出一次并解除登记() {
    let mut machine = machine_with_run(RUN);
    complete_record(&mut machine, RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    assert!(machine.notify_registry.registration(RUN).is_some());

    machine.notify_run_ended(RUN, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, ENDPOINT);
    let short_id = machine.runs.runs[RUN].short_id.clone();
    assert_eq!(
        sent[0].2,
        format!("[cxb] 线程 {short_id} 运行已结束：完成。查看结果：cxb show {short_id}")
    );
    assert!(machine.notify_registry.registration(RUN).is_none());

    machine.notify_done(RUN, sent[0].0, Ok(()), &mut actions);
    let notify = machine.runs.runs[RUN]
        .notify
        .as_ref()
        .expect("推送状态存在");
    assert_eq!(notify.state, NotifyState::Sent);
    assert_eq!(notify.armed, Some(false));
    assert_eq!(notify.last_event, Some(NotifyEvent::Ended));
    assert_eq!(machine.notify_registry.inflight_len(), 0);

    let before = actions.len();
    machine.notify_run_ended(RUN, &mut actions);
    assert_eq!(actions.len(), before, "解除后终态不得再投");
}

#[test]
fn 同运行二次登记覆盖端点只投新端点() {
    let mut machine = machine_with_run(RUN);
    complete_record(&mut machine, RUN);
    let old = r"\\.\pipe\LOCAL\cc-msg-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let new = r"\\.\pipe\LOCAL\cc-msg-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(old),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_register(
        RUN,
        target(new),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_run_ended(RUN, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, new);
    assert_ne!(sent[0].1, old);
}

#[test]
fn 删除线程与重启恢复均不再推送() {
    let mut machine = machine_with_run(RUN);
    complete_record(&mut machine, RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_purge_thread("线程");
    machine.notify_run_ended(RUN, &mut actions);
    assert!(notify_actions(&actions).is_empty(), "rm 受理后不得推送");

    let mut restored = machine_with_run("run-恢复");
    restored.runs.runs.get_mut("run-恢复").unwrap().notify = Some(NotifyRecord {
        state: NotifyState::Registered,
        reason: None,
        via: Some(NotifyVia::Detach),
        armed: Some(true),
        last_event: None,
        updated_at: Some(1),
    });
    assert!(Machine::notify_mark_dropped_on_restore(
        restored.runs.runs.get_mut("run-恢复").unwrap(),
        2_000,
    ));
    let notify = restored.runs.runs["run-恢复"].notify.as_ref().unwrap();
    assert_eq!(notify.state, NotifyState::Dropped);
    assert_eq!(notify.armed, Some(false));
    restored.notify_run_ended("run-恢复", &mut actions);
    assert!(notify_actions(&actions).is_empty(), "重启后内存登记不存在");
}

/// 父线程上运行 RUN 已开轮，并派生一个仍在运行的子代理。
fn machine_with_running_child() -> (Machine, SubagentMock) {
    const CHILD: &str = "子线程";
    const CHILD_TURN: &str = "子轮";
    let mut machine = Machine::default();
    machine.clock.mono_ms = 1_000;
    machine.clock.now_ms = 100_000;
    apply(&mut machine, Event::Connected { conn: 1 });
    apply(&mut machine, Event::Initialized { conn: 1, cxb: true });
    machine.record("线程").subscribed = true;
    let out = apply(
        &mut machine,
        Event::ClientRequest {
            request: request(
                1,
                1,
                "turn/start",
                json!({"threadId":"线程","input":[{"type":"text","text":"任务"}]}),
            ),
            run_id: Some(RUN.into()),
            notify: None,
        },
    );
    let context = out
        .iter()
        .find_map(|a| match a {
            Action::Request(c) if c.method == "turn/start" => Some(c.clone()),
            _ => None,
        })
        .expect("开轮请求");
    reply(&mut machine, &context, Ok(json!({"turn":{"id":"本轮"}})));
    apply(
        &mut machine,
        notify(
            "turn/started",
            json!({"threadId":"线程","turn":{"id":"本轮","status":"inProgress","items":[]}}),
        ),
    );
    let mut mock = SubagentMock::default();
    mock.register("线程", None, "v1", false, true);
    mock.register(CHILD, Some("线程"), "v1", false, true);
    let (started, completed) = SubagentMock::v1_spawn("线程", "本轮", "派生", CHILD, false);
    apply(&mut machine, started);
    apply(&mut machine, completed);
    apply(&mut machine, mock.turn_started(CHILD, CHILD_TURN));
    (machine, mock)
}

#[test]
fn 父轮完成但子代理仍运行时不触发终态推送() {
    let (mut machine, _) = machine_with_running_child();
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    let parent_done = apply(
        &mut machine,
        notify(
            "turn/completed",
            json!({"threadId":"线程","turn":{"id":"本轮","status":"completed","error":null,"itemsView":"full",
                "items":[{"type":"agentMessage","id":"答","text":"阶段结果","phase":"final_answer"}]}}),
        ),
    );
    assert_eq!(
        machine.runs.runs[RUN].turns.last().map(|turn| turn.ready),
        Some(crate::runs::Ready::Ready),
        "父轮结果应已就绪，才会经过单轮结果通知"
    );
    assert!(
        matches!(machine.claims["线程"].state, State::FinishingTree { .. }),
        "夹具应处于整树收尾"
    );
    assert!(
        notify_actions(&parent_done).is_empty(),
        "只有收敛完成后的运行结束通知才可触发推送"
    );
}

/// 登记推送、改好记录后结束，返回推送正文。
fn ended_text(edit: impl FnOnce(&mut Machine)) -> String {
    let (mut machine, _) = running();
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    edit(&mut machine);
    machine.runs.runs.get_mut(RUN).unwrap().state = RunState::Ended;
    machine.notify_run_ended(RUN, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    sent[0].2.clone()
}

#[test]
fn 停止没确认的运行推送说可能还在跑() {
    use crate::runs::{InterruptReason, StopOutcome};
    let interrupted = |machine: &mut Machine| {
        machine.runs.runs.get_mut(RUN).unwrap().status = Some(RunStatus::Interrupted);
    };
    // 到期限没确认：整树停止提交结束时写下未确认，原因不是主动停止。
    let text = ended_text(|machine| {
        interrupted(machine);
        let record = machine.runs.runs.get_mut(RUN).unwrap();
        record.interrupt_reason = Some(InterruptReason::GoalLoop);
        record.stop_outcome = Some(StopOutcome::Unconfirmed);
    });
    assert!(text.contains("还没确认停下，可能还在跑（刹车）"), "{text}");
    // 刚开始停就被打断（例如别的客户端接手）：没有结论，也不能说已停止或已结束。
    for (reason, result) in [
        (StopReason::Stop, "已要求停止"),
        (StopReason::StallTimeout, "中断"),
    ] {
        let text = ended_text(|machine| {
            machine.begin_stop("线程", reason, false, &mut vec![]);
            assert_eq!(machine.runs.runs[RUN].stop_outcome, None);
            interrupted(machine);
        });
        assert!(
            text.contains(&format!("还没确认停下，可能还在跑（{result}）")),
            "{text}"
        );
    }
    // 主动停止但没有停止诊断。
    let text = ended_text(|machine| {
        interrupted(machine);
        machine.runs.runs.get_mut(RUN).unwrap().interrupt_reason = Some(InterruptReason::Stop);
    });
    assert!(
        text.contains("还没确认停下，可能还在跑（已要求停止）"),
        "{text}"
    );
    // 确认停下、没要求过停止、停止前已自然完成：都不说没确认。
    let text = ended_text(|machine| {
        machine.begin_stop("线程", StopReason::Stop, false, &mut vec![]);
        machine.run_stop_confirmed(RUN, &mut vec![]);
        interrupted(machine);
    });
    assert!(text.contains("运行已结束：已停止"), "{text}");
    let text = ended_text(interrupted);
    assert!(text.contains("运行已结束：中断"), "{text}");
    let text = ended_text(|machine| {
        machine.begin_stop("线程", StopReason::Stop, false, &mut vec![]);
        complete_record(machine, RUN);
    });
    assert!(text.contains("运行已结束：完成"), "{text}");
}

/// 期望值与 CLI 的 stopUnproven 表驱动用例一致。
#[test]
fn 能不能说停下了按状态判断() {
    use crate::runs::{InterruptReason, StopOutcome};
    let (mut machine, _) = running();
    machine.begin_stop("线程", StopReason::Stop, false, &mut vec![]);
    let stopped = machine.runs.runs[RUN].clone();
    assert!(stopped.stop_diagnostics.is_some());
    let check = |state, status, reason: Option<InterruptReason>, outcome, diagnosed: bool| {
        let mut record = stopped.clone();
        record.state = state;
        record.status = status;
        record.interrupt_reason = reason;
        record.stop_outcome = outcome;
        if !diagnosed {
            record.stop_diagnostics = None;
        }
        record.stop_unproven()
    };
    use {InterruptReason as R, RunState as S, RunStatus as T, StopOutcome as O};
    assert!(!check(S::Stopping, None, Some(R::Stop), None, true));
    assert!(check(
        S::Stopping,
        None,
        Some(R::Stop),
        Some(O::Unconfirmed),
        true
    ));
    assert!(check(S::Lost, None, Some(R::BrokerLost), None, false));
    assert!(!check(
        S::Lost,
        None,
        Some(R::BrokerLost),
        Some(O::Confirmed),
        false
    ));
    assert!(check(
        S::Ended,
        Some(T::Interrupted),
        Some(R::Stop),
        None,
        false
    ));
    assert!(check(S::Ended, Some(T::Failed), None, None, true));
    assert!(!check(S::Ended, Some(T::Failed), None, None, false));
    assert!(!check(
        S::Ended,
        Some(T::Completed),
        Some(R::Stop),
        None,
        true
    ));
}

#[test]
fn 运行结束通知触发终态推送一次() {
    let (mut machine, _) = running();
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    let completed = apply(&mut machine, turn("turn/completed", "本轮"));
    let sent = notify_actions(&completed);
    assert_eq!(sent.len(), 1, "运行结束通知应触发一次终态推送");
    assert_eq!(sent[0].1, ENDPOINT);
    assert!(machine.notify_registry.registration(RUN).is_none());
}

#[test]
fn guard在线终态不推且断开后终态推() {
    let mut machine = machine_with_run(RUN);
    complete_record(&mut machine, RUN);
    machine.live_conns.insert(7);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        Some(7),
        NotifyVia::Wait,
        true,
        &mut actions,
    );
    machine.notify_run_ended(RUN, &mut actions);
    assert!(notify_actions(&actions).is_empty());
    let notify = machine.runs.runs[RUN].notify.as_ref().unwrap();
    assert_eq!(notify.reason.as_deref(), Some("wait 已接收"));
    assert!(machine.notify_registry.registration(RUN).is_none());

    let mut disconnected = machine_with_run("run-断开");
    disconnected.runs.runs.get_mut("run-断开").unwrap().status = Some(RunStatus::Completed);
    disconnected.live_conns.insert(7);
    disconnected.notify_register(
        "run-断开",
        target(ENDPOINT),
        Some(7),
        NotifyVia::Wait,
        true,
        &mut actions,
    );
    disconnected.notify_disconnect(7);
    disconnected.notify_run_ended("run-断开", &mut actions);
    assert_eq!(notify_actions(&actions).len(), 1);
}

#[test]
fn 投递失败不重试并解除登记() {
    let mut machine = machine_with_run(RUN);
    complete_record(&mut machine, RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_run_ended(RUN, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    let before_done = notify_actions(&actions).len();
    machine.notify_done(RUN, sent[0].0, Err(DeliverFailure::Refused), &mut actions);
    assert_eq!(
        notify_actions(&actions).len(),
        before_done,
        "失败回执不得产生重试动作"
    );
    assert_eq!(machine.notify_registry.inflight_len(), 0);
    assert!(machine.notify_registry.registration(RUN).is_none());
    let notify = machine.runs.runs[RUN].notify.as_ref().unwrap();
    assert_eq!(notify.state, NotifyState::Failed);
    assert_eq!(notify.reason.as_deref(), Some("连接被拒"));
    let before = actions.len();
    machine.notify_run_ended(RUN, &mut actions);
    assert_eq!(actions.len(), before, "失败后不得重试");

    let mut pending_machine = machine_with_run("run-待答失败");
    let mut pending_actions = vec![];
    pending_machine.notify_register(
        "run-待答失败",
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut pending_actions,
    );
    pending_actions.clear();
    add_item(
        &mut pending_machine,
        "run-待答失败",
        "item/commandExecution/requestApproval",
        1,
        &mut pending_actions,
    );
    let (run, generation) = batch_timer(&pending_actions);
    pending_machine.notify_batch_due(&run, generation, &mut pending_actions);
    let sent = notify_actions(&pending_actions);
    assert_eq!(sent.len(), 1);
    let before_done = notify_actions(&pending_actions).len();
    pending_machine.notify_done(
        "run-待答失败",
        sent[0].0,
        Err(DeliverFailure::ConnectTimeout),
        &mut pending_actions,
    );
    assert_eq!(
        notify_actions(&pending_actions).len(),
        before_done,
        "待答投递失败不得立即重试"
    );
    assert!(pending_machine
        .notify_registry
        .registration("run-待答失败")
        .is_none());
    let notify = pending_machine.runs.runs["run-待答失败"]
        .notify
        .as_ref()
        .unwrap();
    assert_eq!(notify.state, NotifyState::Failed);
    assert_eq!(notify.last_event, Some(NotifyEvent::Pending));
}

#[test]
fn 两个运行登记不同端点互不串() {
    let mut machine = machine_with_named_run("run-一", "线程");
    machine.run_opened(
        RunOpen {
            thread_id: "线程二".into(),
            run_id: "run-二".into(),
            conn: Some(1),
            kind: ReqKind::TurnStart,
            joined: false,
            input: "输入".into(),
            continued_from: None,
        },
        &mut vec![],
    );
    machine.runs.runs.get_mut("run-一").unwrap().status = Some(RunStatus::Completed);
    machine.runs.runs.get_mut("run-二").unwrap().status = Some(RunStatus::Completed);
    let endpoint_two = r"\\.\pipe\LOCAL\cc-msg-cccccccccccccccccccccccccccccccc";
    let mut actions = vec![];
    machine.notify_register(
        "run-一",
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_register(
        "run-二",
        target(endpoint_two),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    machine.notify_run_ended("run-一", &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, ENDPOINT);
    assert!(machine.notify_registry.registration("run-二").is_some());
}

#[test]
fn 同拍三个待答合并一条且已推事项不再计入() {
    let mut machine = machine_with_run(RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    actions.clear();
    add_item(
        &mut machine,
        RUN,
        "item/commandExecution/requestApproval",
        1,
        &mut actions,
    );
    add_item(
        &mut machine,
        RUN,
        "item/tool/requestUserInput",
        2,
        &mut actions,
    );
    add_item(
        &mut machine,
        RUN,
        "mcpServer/elicitation/request",
        3,
        &mut actions,
    );
    let timers: Vec<_> = actions
        .iter()
        .filter(|action| {
            matches!(
                action,
                Action::Schedule {
                    kind: TimerKind::NotifyBatch { .. },
                    ..
                }
            )
        })
        .collect();
    assert_eq!(timers.len(), 1, "同批事项只排一次合并计时");
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.contains("有 3 个待答事项"));
    assert!(sent[0].2.contains("审批 1"));
    assert!(sent[0].2.contains("提问 1"));
    assert!(sent[0].2.contains("MCP 1"));
    machine.notify_done(RUN, sent[0].0, Ok(()), &mut actions);
    assert_eq!(
        machine.runs.runs[RUN].notify.as_ref().unwrap().armed,
        Some(true)
    );

    actions.clear();
    add_item(
        &mut machine,
        RUN,
        "item/tool/requestUserInput",
        4,
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].2.contains("有 1 个待答事项"),
        "已推过的旧事项不得重复计数"
    );
}

#[test]
fn 批量期内被回答则不推() {
    let mut machine = machine_with_run(RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    actions.clear();
    add_item(
        &mut machine,
        RUN,
        "item/commandExecution/requestApproval",
        1,
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    let item = machine.inbox_pending_run_items(RUN)[0].clone();
    machine.inbox_request(
        ClientRequest {
            conn: 1,
            id: json!(9),
            method: "broker/inbox/resolve".into(),
            params: Some(json!({"id":item.id,"answer":{"decision":"accept"}})),
        },
        &mut actions,
    );
    let op = actions
        .iter()
        .find_map(|action| match action {
            Action::AppReplyAcked { op, .. } => Some(*op),
            _ => None,
        })
        .expect("回答应进入带确认写出");
    apply(
        &mut machine,
        Event::AppReplyWritten {
            op,
            outcome: ReplyOutcome::Written,
        },
    );
    machine.notify_batch_due(&run, generation, &mut actions);
    assert!(
        notify_actions(&actions).is_empty(),
        "批量期内已回答的事项不得推送"
    );
}

#[test]
fn 登记时已有待答不推且登记后新增才进入批量() {
    let mut machine = machine_with_run(RUN);
    let mut actions = vec![];
    add_item(
        &mut machine,
        RUN,
        "item/commandExecution/requestApproval",
        1,
        &mut actions,
    );
    actions.clear();
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            Action::Schedule {
                kind: TimerKind::NotifyBatch { .. },
                ..
            }
        )),
        "登记时已有事项不得进入推送批量"
    );
    add_item(
        &mut machine,
        RUN,
        "item/tool/requestUserInput",
        2,
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].2.contains("有 1 个待答事项（提问 1）"),
        "登记时已展示的事项不得计入：{}",
        sent[0].2
    );
}

#[test]
fn 主动detach没展示的已有待答进入批量() {
    let mut machine = machine_with_run(RUN);
    let mut actions = vec![];
    add_item(
        &mut machine,
        RUN,
        "item/tool/requestUserInput",
        1,
        &mut actions,
    );
    actions.clear();
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        false,
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.contains("有 1 个待答事项（提问 1）"));
}

/// 运行 RUN 已开轮，连接 7 上的 wait 已登记推送。
fn machine_with_wait() -> Machine {
    let (mut machine, _) = running();
    connected(&mut machine, 7);
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        Some(7),
        NotifyVia::Wait,
        true,
        &mut vec![],
    );
    machine
}

#[test]
fn wait只带走第一条事项_同批其余照推() {
    let mut machine = machine_with_wait();
    let mut actions = vec![];
    add_item(
        &mut machine,
        RUN,
        "item/tool/requestUserInput",
        1,
        &mut actions,
    );
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            Action::Schedule {
                kind: TimerKind::NotifyBatch { .. },
                ..
            }
        )),
        "wait 会带着第一条退出，不得再推"
    );
    add_item(
        &mut machine,
        RUN,
        "item/commandExecution/requestApproval",
        2,
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].2.contains("有 1 个待答事项（审批 1）"),
        "只推 wait 没带走的那条：{}",
        sent[0].2
    );
}

#[test]
fn wait在线时guardian拒绝照推() {
    let mut machine = machine_with_wait();
    let mut actions = vec![];
    machine.inbox_guardian_review(
        "线程",
        &Some(
            json!({"threadId":"线程","turnId":"本轮","reviewId":"审查","review":{"status":"denied"},
            "action":{"type":"command","command":"x"}}),
        ),
        &mut actions,
    );
    let (run, generation) = batch_timer(&actions);
    machine.notify_batch_due(&run, generation, &mut actions);
    let sent = notify_actions(&actions);
    assert_eq!(sent.len(), 1, "wait 不理会 Guardian，应推送");
    assert!(sent[0].2.contains("有 1 个待答事项（Guardian 1）"));
}

#[test]
fn 停止中的运行仍可由wait登记() {
    let mut machine = machine_with_run(RUN);
    connected(&mut machine, 7);
    for (state, expected) in [
        (crate::runs::RunState::Stopping, "registered"),
        (crate::runs::RunState::Ended, "ended"),
        (crate::runs::RunState::Lost, "ended"),
    ] {
        machine.runs.runs.get_mut(RUN).unwrap().state = state;
        let actions = apply(
            &mut machine,
            Event::ClientRequest {
                request: request(
                    7,
                    99,
                    "broker/notify/register",
                    json!({"threadId":"线程","runId":RUN}),
                ),
                run_id: None,
                notify: Some(register_input(ENDPOINT)),
            },
        );
        let reply = sends(&actions)
            .into_iter()
            .find(|(_, message)| message["id"] == 99)
            .expect("登记请求应回包")
            .1;
        assert_eq!(reply["result"]["notify"], expected, "{state:?}");
    }
}

#[test]
fn wait登记校验归属并通过回包报告结束运行() {
    let mut machine = machine_with_run(RUN);
    connected(&mut machine, 7);
    let actions = apply(
        &mut machine,
        Event::ClientRequest {
            request: request(
                7,
                99,
                "broker/notify/register",
                json!({"threadId":"线程","runId":RUN}),
            ),
            run_id: None,
            notify: Some(register_input(ENDPOINT)),
        },
    );
    let reply = sends(&actions)
        .into_iter()
        .find(|(_, message)| message["id"] == 99)
        .expect("登记请求应回包")
        .1;
    assert_eq!(reply["result"]["notify"], "registered");
    assert!(machine.notify_registry.registration(RUN).is_some());

    let mismatch = apply(
        &mut machine,
        Event::ClientRequest {
            request: request(
                7,
                98,
                "broker/notify/register",
                json!({"threadId":"别的线程","runId":RUN}),
            ),
            run_id: None,
            notify: Some(register_input(ENDPOINT)),
        },
    );
    let reply = sends(&mismatch)
        .into_iter()
        .find(|(_, message)| message["id"] == 98)
        .expect("错误归属应回包")
        .1;
    assert_eq!(reply["error"]["data"]["reason"], "runMismatch");
}

#[test]
fn detach成功路径登记并回显推送状态() {
    let (mut machine, _) = running();
    connected(&mut machine, 1);
    let actions = apply(
        &mut machine,
        Event::ClientRequest {
            request: request(
                1,
                99,
                "broker/threads/detach",
                json!({"threadId":"线程","runId":RUN,"policy":"auto"}),
            ),
            run_id: Some(RUN.into()),
            notify: Some(register_input(ENDPOINT)),
        },
    );
    let reply = sends(&actions)
        .into_iter()
        .find(|(_, message)| message["id"] == 99)
        .expect("detach 应回包")
        .1;
    assert_eq!(reply["result"]["outcome"], "detached");
    assert_eq!(reply["result"]["notify"], "registered");
    assert!(machine.notify_registry.registration(RUN).is_some());
}

#[test]
fn 调试与运行记录序列化不含令牌和端点() {
    let input = register_input(ENDPOINT);
    let req = request(
        1,
        42,
        "broker/threads/detach",
        json!({"threadId":"线程","runId":RUN,"policy":"auto"}),
    );
    let pending = PendingDetach {
        request: req.clone(),
        policy: crate::policy::Policy::Auto,
        approvals_reviewer: None,
        notify: Some(input.clone()),
        pending_shown: true,
    };
    let event = Event::ClientRequest {
        request: req,
        run_id: Some(RUN.into()),
        notify: Some(input),
    };
    for debug in [format!("{pending:?}"), format!("{event:?}")] {
        assert!(!debug.contains(TOKEN), "调试输出不得含令牌");
        assert!(!debug.contains("cc-msg-"), "调试输出不得含信箱地址");
    }

    let mut machine = machine_with_run(RUN);
    let mut actions = vec![];
    machine.notify_register(
        RUN,
        target(ENDPOINT),
        None,
        NotifyVia::Detach,
        true,
        &mut actions,
    );
    let serialized = serde_json::to_string(&machine.runs.runs[RUN]).unwrap();
    assert!(!serialized.contains(TOKEN), "运行记录不得含令牌");
    assert!(!serialized.contains("cc-msg-"), "运行记录不得含信箱地址");
    for action in &actions {
        match action {
            Action::Store(StoreOp::PutRun(record)) => {
                let stored = serde_json::to_string(&record).unwrap();
                assert!(!stored.contains(TOKEN));
                assert!(!stored.contains("cc-msg-"));
            }
            Action::Store(StoreOp::AppendLog { lines, .. }) => {
                for line in lines {
                    assert!(!line.contains(TOKEN), "运行日志不得含令牌");
                    assert!(!line.contains("cc-msg-"), "运行日志不得含信箱地址");
                }
            }
            _ => {}
        }
    }
}
