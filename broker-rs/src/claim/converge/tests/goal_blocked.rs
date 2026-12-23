//! 线程目标曾被标成受阻，用户清除后再设新目标、或直接设新目标，
//! 新运行一开子代理就被判 goalBlocked。判定读的是根线程记录里的 `goal_status`（`drive.rs` 的
//! `convergence_drive_once`）；这里核对清除、换新目标之后它不会残留旧的 `blocked`。
//! 清除和设目标各有「只有回包」「只有通知」两种到达方式，分别覆盖。
use super::*;

/// 客户端发一个请求，并让上游按 `result` 回包（找不到对应的上游请求就直接返回，由调用方断言）。
fn request_and_reply(
    m: &mut Machine,
    id: u64,
    method: &str,
    params: serde_json::Value,
    result: serde_json::Value,
) -> bool {
    let out = apply(
        m,
        Event::ClientRequest {
            request: ClientRequest {
                conn: 1,
                id: json!(id),
                method: method.into(),
                params: Some(params),
            },
            run_id: None,
            notify: None,
        },
    );
    let Some(context) = out.into_iter().find_map(|a| match a {
        Action::Request(c) if c.method == method => Some(c),
        _ => None,
    }) else {
        return false;
    };
    apply(
        m,
        Event::Reply {
            context,
            result: Ok(result),
        },
    );
    true
}

#[derive(Clone, Copy, Debug)]
enum Clear {
    /// 不清除，直接设新目标（`cxb run --resume <线程> --goal …`）。
    None,
    /// `cxb stop --clear`：只有 thread/goal/clear 的回包，没有通知。
    ReplyOnly,
    /// 只收到 thread/goal/cleared 通知。
    NotificationOnly,
}

#[derive(Clone, Copy, Debug)]
enum NewGoal {
    /// 不设新目标（对照组：旧目标一直受阻）。
    None,
    /// 只有 thread/goal/set 的回包。
    ReplyOnly,
    /// 只收到 thread/goal/updated 通知。
    NotificationOnly,
}

/// 旧目标受阻 → 按 `clear` 清除 → 按 `new_goal` 设新目标 → 开新运行、派一个子代理并完成。
fn run_after_blocked(clear: Clear, new_goal: NewGoal) -> (Machine, SubagentMock) {
    let mut m = Machine {
        shared: false,
        ..Machine::default()
    };
    m.clock.mono_ms = 1_000;
    m.clock.now_ms = 100_000;
    assert!(m.enable_convergence(ready()));
    apply(&mut m, Event::Connected { conn: 1 });
    apply(&mut m, Event::Initialized { conn: 1, cxb: true });
    m.record(P).subscribed = true;

    // 上一次运行留下的受阻目标。
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"threadId":P,"objective":"旧目标","status":"blocked","createdAt":1}}),
    );
    assert_eq!(
        m.records[P].goal_status.as_deref(),
        Some("blocked"),
        "前置：旧目标已记成受阻"
    );

    match clear {
        Clear::None => {}
        Clear::ReplyOnly => assert!(
            request_and_reply(
                &mut m,
                101,
                "thread/goal/clear",
                json!({"threadId":P}),
                json!({})
            ),
            "清除请求应转发给上游"
        ),
        Clear::NotificationOnly => {
            notify(&mut m, "thread/goal/cleared", json!({"threadId":P}));
        }
    }
    let new = json!({"threadId":P,"objective":"新目标","status":"active","createdAt":2});
    match new_goal {
        NewGoal::None => {}
        NewGoal::ReplyOnly => assert!(
            request_and_reply(
                &mut m,
                102,
                "thread/goal/set",
                json!({"threadId":P,"objective":"新目标","status":"active"}),
                json!({"goal":new}),
            ),
            "设目标请求应转发给上游"
        ),
        NewGoal::NotificationOnly => {
            notify(
                &mut m,
                "thread/goal/updated",
                json!({"threadId":P,"goal":new}),
            );
        }
    }

    // 新运行：开轮、派一个子代理并完成，父轮结束进入收敛。
    let out = apply(
        &mut m,
        Event::ClientRequest {
            request: ClientRequest {
                conn: 1,
                id: json!(1),
                method: "turn/start".into(),
                params: Some(json!({"threadId":P,"input":[{"type":"text","text":"任务"}]})),
            },
            run_id: Some(R.into()),
            notify: None,
        },
    );
    let context = out
        .into_iter()
        .find_map(|a| match a {
            Action::Request(c) if c.method == "turn/start" => Some(c),
            _ => None,
        })
        .expect("新运行应发出 turn/start");
    m.convergences
        .capabilities
        .insert(P.into(), (m.relations.conn_epoch, true));
    m.convergences.test_budget = Some(BudgetAdmission::Allowed);
    m.convergences.test_read = Some(BatchReadId(9));
    let mut mock = SubagentMock::default();
    mock.register(P, None, "v1", false, true);
    apply(
        &mut m,
        Event::Reply {
            context,
            result: Ok(json!({"turn":{"id":T}})),
        },
    );
    notify(
        &mut m,
        "turn/started",
        json!({"threadId":P,"turn":{"id":T,"status":"inProgress","items":[]}}),
    );
    spawn(&mut m, &mut mock, P, T, "子", "派生", "子轮");
    complete(&mut m, &mut mock, "子", "子轮", "completed");
    (m, mock)
}

fn goal_blocked(m: &Machine) -> bool {
    m.runs.runs[R].status == Some(RunStatus::GoalBlocked)
        || m.runs.runs[R]
            .subagent_join
            .as_ref()
            .is_some_and(|j| j.terminal_reason == Some(TerminalReason::GoalBlocked))
}

#[test]
fn 对照_旧目标仍受阻时新运行开子代理后判goalblocked() {
    // 证明下面的检查路径确实会走到：受阻状态还在时，派子代理、父轮结束后就判 goalBlocked。
    let (mut m, mut mock) = run_after_blocked(Clear::None, NewGoal::None);
    complete(&mut m, &mut mock, P, T, "completed");
    assert!(
        goal_blocked(&m),
        "旧目标仍受阻时应判 goalBlocked：status={:?} join={:?}",
        m.runs.runs[R].status,
        m.runs.runs[R].subagent_join
    );
}

#[test]
fn 受阻目标清除或换新目标后新运行开子代理不再判goalblocked() {
    for clear in [Clear::None, Clear::ReplyOnly, Clear::NotificationOnly] {
        for new_goal in [NewGoal::ReplyOnly, NewGoal::NotificationOnly] {
            let (mut m, mut mock) = run_after_blocked(clear, new_goal);
            assert_eq!(
                m.records[P].goal_status.as_deref(),
                Some("active"),
                "{clear:?}/{new_goal:?}：换新目标后根线程记录应是 active"
            );
            assert!(
                !goal_blocked(&m),
                "{clear:?}/{new_goal:?}：派子代理后不得判 goalBlocked"
            );
            complete(&mut m, &mut mock, P, T, "completed");
            assert!(
                !goal_blocked(&m),
                "{clear:?}/{new_goal:?}：父轮结束后不得判 goalBlocked：status={:?} join={:?}",
                m.runs.runs[R].status,
                m.runs.runs[R].subagent_join
            );
        }
    }
}

#[test]
fn 受阻目标只清除不设新目标_新运行开子代理不判goalblocked() {
    for clear in [Clear::ReplyOnly, Clear::NotificationOnly] {
        let (mut m, mut mock) = run_after_blocked(clear, NewGoal::None);
        assert_eq!(
            m.records[P].goal_status, None,
            "{clear:?}：清除后根线程记录不应残留受阻状态"
        );
        complete(&mut m, &mut mock, P, T, "completed");
        assert!(
            !goal_blocked(&m),
            "{clear:?}：父轮结束后不得判 goalBlocked：status={:?} join={:?}",
            m.runs.runs[R].status,
            m.runs.runs[R].subagent_join
        );
    }
}
