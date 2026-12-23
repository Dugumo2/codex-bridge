//! 协调器的发现按「多久没有回包」判超时：慢但一直有回包能走完，真卡住仍按期失败，总期限仍是上限。
use super::lineage_safety::machine;
use super::*;
use crate::claim::{ClientRequest, Operation, RequestContext, TimerKind};
use crate::stop::tree::LifecycleCheck;
use serde_json::Value;

fn begin_tree(m: &mut Machine) -> (u64, Vec<Action>) {
    let mut actions = Vec::new();
    let op = m.begin_discovery(
        P,
        DiscoveryScope::Run { run_id: R.into() },
        DiscoveryCaller::TreeStop {
            tree_op: 1,
            round: 1,
        },
        &mut actions,
    );
    (op, actions)
}

fn archive_request() -> ClientRequest {
    ClientRequest {
        conn: 1,
        id: json!(11),
        method: "broker/threads/archive".into(),
        params: Some(json!({"threadId": P})),
    }
}

fn begin_lifecycle(m: &mut Machine, first: Option<u64>) -> (u64, Vec<Action>) {
    let mut actions = Vec::new();
    let op = m.begin_discovery(
        P,
        DiscoveryScope::Subtree,
        DiscoveryCaller::Lifecycle {
            request: archive_request(),
            attempt: 1,
            first_started_at_ms: first,
        },
        &mut actions,
    );
    (op, actions)
}

/// 登记一个待挂回的子线程，使发现先过挂回屏障。
fn released_child(m: &mut Machine, child: &str) {
    m.relations.edges.insert(
        child.into(),
        RelationEdge {
            child_thread_id: child.into(),
            parent_thread_id: P.into(),
            kind: RelationKind::Subagent,
            source_summary: Value::Null,
            can_accept_direct_input: None,
            agent_version: AgentVersion::V1,
            discovered_by: DiscoveredBy::SpawnEvent,
        },
    );
    m.relations.aux.released.insert(
        child.into(),
        crate::relations::release::Released {
            op: 1,
            resume: false,
            result: crate::relations::release::SubscriptionResult::Unknown,
            context: RequestContext {
                resume_retried: false,
                stream_id: None,
                review_id: None,
                oversize: None,
                sent_conn_epoch: None,
                client: None,
                token: None,
                operation: Operation::ChildSubscription {
                    thread: child.into(),
                    op: 1,
                },
                method: "thread/unsubscribe".into(),
                params: Some(json!({"threadId": child})),
            },
            probe: None,
            probe_stamp: None,
            failures: 0,
            retry_at: 0,
            compensations: 0,
            compensation_at: 0,
        },
    );
}

fn barrier_timer(m: &mut Machine, mock: &mut SubagentMock, op: u64) -> Vec<Action> {
    let waiter = crate::relations::ChildWaiter::Discovery(op);
    let op = m.relations.aux.child_barriers[&waiter].op;
    mock.inject(
        m,
        Event::Timer {
            token: Machine::relation_token(),
            kind: TimerKind::ChildBarrier { waiter, op },
        },
    )
}

/// 答完发现后续发出的全部请求；`answer_with` 决定每条回包内容。
fn drain(m: &mut Machine, mock: &mut SubagentMock, queue: VecDeque<Action>, gap_ms: u64) {
    let mut queue = queue;
    let mut calls = 0;
    while let Some(action) = queue.pop_front() {
        let Action::Request(context) = action else {
            continue;
        };
        let thread = context
            .params
            .as_ref()
            .and_then(|p| p["threadId"].as_str())
            .unwrap_or_default()
            .to_owned();
        let result = match context.method.as_str() {
            "thread/list" | "thread/loaded/list" => {
                json!({"data": [], "nextCursor": null})
            }
            "thread/read" => {
                let mut info = mock
                    .thread_info(&thread)
                    .unwrap_or_else(|| json!({"id": thread}));
                info["status"] = json!({"type": "idle"});
                json!({"thread": info})
            }
            "thread/turns/list" => json!({"data": [], "nextCursor": null}),
            "thread/goal/get" => json!({"goal": null}),
            _ => continue,
        };
        calls += 1;
        assert!(calls < 64, "发现请求必须有界完成");
        m.clock.mono_ms += gap_ms;
        queue.extend(answer(m, mock, context, Ok(result)));
    }
}

fn begin_converge(m: &mut Machine) -> (u64, Vec<Action>) {
    let token = m.convergences.runs[R].token.clone();
    let epoch = m.convergences.ledgers[R].work_epoch;
    let mut actions = Vec::new();
    let op = m.begin_discovery(
        P,
        DiscoveryScope::Run { run_id: R.into() },
        DiscoveryCaller::Converge {
            token,
            work_epoch: epoch,
        },
        &mut actions,
    );
    let progress = m.convergences.progress.get_mut(R).unwrap();
    progress.discovery = Some((op, epoch));
    progress.discovery_generation = m.relations.discoveries[&op].generation;
    (op, actions)
}

fn request(actions: &[Action], method: &str, archived: Option<bool>) -> RequestContext {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Request(c)
                if c.method == method
                    && archived.is_none_or(|x| c.params.as_ref().unwrap()["archived"] == x) =>
            {
                Some(c.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("缺少请求 {method}"))
}

fn empty_page() -> Result<Value, Value> {
    Ok(json!({"data": [], "nextCursor": null}))
}

fn answer(
    m: &mut Machine,
    mock: &mut SubagentMock,
    context: RequestContext,
    result: Result<Value, Value>,
) -> Vec<Action> {
    mock.inject(m, Event::Reply { context, result })
}

fn fire(m: &mut Machine, mock: &mut SubagentMock, op: u64) -> Vec<Action> {
    let generation = m.relations.discoveries[&op].generation;
    mock.inject(
        m,
        Event::Timer {
            token: Machine::relation_token(),
            kind: TimerKind::DiscoveryDeadline {
                op_id: op,
                generation,
            },
        },
    )
}

fn rescheduled(actions: &[Action], op: u64) -> Option<u64> {
    actions.iter().find_map(|a| match a {
        Action::Schedule {
            kind: TimerKind::DiscoveryDeadline { op_id, .. },
            delay_ms,
            ..
        } if *op_id == op => Some(*delay_ms),
        _ => None,
    })
}

fn timed_out(m: &Machine, op: u64) -> bool {
    m.discovery_outcome(op)
        .expect("发现已结束")
        .state
        .incomplete_reasons
        .contains(&"timeout".to_owned())
}

#[test]
fn 一直有回包时超过二十秒也不算超时并能完成() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);

    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    // 最初的定时器到点：已收到回包，不结束，只按剩余时间重新定时。
    m.clock.mono_ms = t0 + 20_000;
    let timer = fire(&mut m, &mut mock, op);
    assert!(m.discovery_outcome(op).is_none(), "还有进展，不能判超时");
    assert_eq!(rescheduled(&timer, op), Some(15_000));

    m.clock.mono_ms = t0 + 30_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(true)),
        empty_page(),
    );
    m.clock.mono_ms = t0 + 35_000;
    let timer = fire(&mut m, &mut mock, op);
    assert_eq!(rescheduled(&timer, op), Some(15_000));

    m.clock.mono_ms = t0 + 45_000;
    let mut queue: VecDeque<_> = answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/loaded/list", None),
        empty_page(),
    )
    .into_iter()
    .collect();
    // 后面的核对请求也慢：每个隔 15 秒回。
    let mut calls = 0;
    while let Some(action) = queue.pop_front() {
        let Action::Request(context) = action else {
            continue;
        };
        let thread = context.params.as_ref().unwrap()["threadId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let result = match context.method.as_str() {
            "thread/read" => {
                let mut info = mock.thread_info(&thread).expect("线程已登记");
                info["status"] = json!({"type": "idle"});
                json!({"thread": info})
            }
            "thread/turns/list" => json!({"data": [], "nextCursor": null}),
            "thread/goal/get" => json!({"goal": null}),
            _ => continue,
        };
        calls += 1;
        assert!(calls < 64, "发现请求必须有界完成");
        m.clock.mono_ms += 15_000;
        queue.extend(answer(&mut m, &mut mock, context, Ok(result)));
    }
    assert!(calls > 0, "应走到核对请求");
    assert!(
        m.clock.mono_ms - t0 > 2 * DISCOVERY_MS,
        "总用时要明显超过单次期限"
    );
    assert!(!timed_out(&m, op), "慢但一直有回包不算超时");
    assert!(
        m.discovery_outcome(op).unwrap().state.complete,
        "走完的发现必须是完整的"
    );
}

#[test]
fn 本地超时和连接失败不算进展() {
    for local in ["timeout", "transport"] {
        let (mut m, mut mock) = machine();
        let t0 = m.clock.mono_ms;
        let (op, actions) = begin_converge(&mut m);
        let context = request(&actions, "thread/list", Some(false));
        let error = json!({"code": -32603, "message": "本地失败"});
        m.clock.mono_ms = t0 + 15_000;
        let event = if local == "timeout" {
            Event::TimedOut {
                tag: 1,
                deadline: std::time::Instant::now(),
                context,
                error,
            }
        } else {
            Event::TransportFailed { context, error }
        };
        mock.inject(&mut m, event);
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + DISCOVERY_MS,
            "{local} 不能延后期限"
        );
        m.clock.mono_ms = t0 + DISCOVERY_MS;
        let timer = fire(&mut m, &mut mock, op);
        assert_eq!(rescheduled(&timer, op), None);
        assert!(timed_out(&m, op), "{local} 之后上游仍没有回话，按期超时");
    }
}

/// 迟到回包不延期是有意的：请求一旦本地失败，这次发现已注定不完整，早点结束才能早点重试。
#[test]
fn 本地超时后的迟到回包不延期且发现仍不完整() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    let timed_out_request = request(&actions, "thread/list", Some(false));
    m.clock.mono_ms = t0 + 5_000;
    mock.inject(
        &mut m,
        Event::TimedOut {
            tag: 1,
            deadline: std::time::Instant::now(),
            context: timed_out_request.clone(),
            error: json!({"code": -32603, "message": "本地超时"}),
        },
    );
    m.clock.mono_ms = t0 + 10_000;
    let mut queue: VecDeque<Action> = mock
        .inject(
            &mut m,
            Event::LateReply {
                context: timed_out_request,
                result: empty_page(),
            },
        )
        .into_iter()
        .collect();
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + DISCOVERY_MS,
        "迟到回包不延期"
    );
    queue.extend(actions);
    // 其余请求都正常回复，看它最后会不会判完整。
    let mut calls = 0;
    while m.discovery_outcome(op).is_none() {
        let action = queue.pop_front().expect("发现应当走完");
        let Action::Request(context) = action else {
            continue;
        };
        if context.method == "thread/list" && context.params.as_ref().unwrap()["archived"] == false
        {
            continue;
        }
        let thread = context
            .params
            .as_ref()
            .and_then(|p| p["threadId"].as_str())
            .unwrap_or_default()
            .to_owned();
        let result = match context.method.as_str() {
            "thread/list" | "thread/loaded/list" => json!({"data": [], "nextCursor": null}),
            "thread/read" => {
                let mut info = mock.thread_info(&thread).expect("线程已登记");
                info["status"] = json!({"type": "idle"});
                json!({"thread": info})
            }
            "thread/turns/list" => json!({"data": [], "nextCursor": null}),
            "thread/goal/get" => json!({"goal": null}),
            _ => continue,
        };
        calls += 1;
        assert!(calls < 64, "发现请求必须有界完成");
        queue.extend(answer(&mut m, &mut mock, context, Ok(result)));
    }
    let state = &m.discovery_outcome(op).unwrap().state;
    assert!(!state.complete, "本地失败过的发现不能判完整");
    assert!(state
        .incomplete_reasons
        .contains(&"pageError:unarchived".to_owned()));
}

#[test]
fn 重查换代后旧定时器不影响新期限() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    let old_generation = m.relations.discoveries[&op].generation;
    m.relations.aux.version += 1;
    m.clock.mono_ms = t0 + 5_000;
    let mut queue: VecDeque<Action> = actions.into_iter().collect();
    let mut calls = 0;
    while m.relations.discoveries[&op].generation == old_generation {
        let action = queue.pop_front().expect("应走到重查");
        let Action::Request(context) = action else {
            continue;
        };
        let thread = context
            .params
            .as_ref()
            .and_then(|p| p["threadId"].as_str())
            .unwrap_or_default()
            .to_owned();
        let result = match context.method.as_str() {
            "thread/list" | "thread/loaded/list" => json!({"data": [], "nextCursor": null}),
            "thread/read" => {
                let mut info = mock.thread_info(&thread).expect("线程已登记");
                info["status"] = json!({"type": "idle"});
                json!({"thread": info})
            }
            "thread/turns/list" => json!({"data": [], "nextCursor": null}),
            "thread/goal/get" => json!({"goal": null}),
            _ => continue,
        };
        calls += 1;
        assert!(calls < 64, "发现请求必须有界完成");
        queue.extend(answer(&mut m, &mut mock, context, Ok(result)));
    }
    let deadline = m.relations.discoveries[&op].deadline_ms;
    assert_eq!(deadline, t0 + 5_000 + DISCOVERY_MS, "重查不重置期限");

    // 旧代际的定时器到点：不结束，也不重新定时。
    m.clock.mono_ms = t0 + DISCOVERY_MS;
    let stale = mock.inject(
        &mut m,
        Event::Timer {
            token: Machine::relation_token(),
            kind: TimerKind::DiscoveryDeadline {
                op_id: op,
                generation: old_generation,
            },
        },
    );
    assert_eq!(rescheduled(&stale, op), None);
    assert!(m.discovery_outcome(op).is_none());
    assert_eq!(m.relations.discoveries[&op].deadline_ms, deadline);

    // 新一代的回包继续算进展；之后不再回话，按新期限超时。
    let requests: Vec<_> = queue
        .into_iter()
        .filter_map(|a| match a {
            Action::Request(c) if c.method == "thread/list" => Some(c),
            _ => None,
        })
        .collect();
    assert!(!requests.is_empty(), "重查应重新遍历来源");
    m.clock.mono_ms = t0 + 21_000;
    answer(&mut m, &mut mock, requests[0].clone(), empty_page());
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 21_000 + DISCOVERY_MS
    );
    m.clock.mono_ms = t0 + 21_000 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

#[test]
fn 旧连接的回包不算进展() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    m.relations.conn_epoch += 1;
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
}

#[test]
fn 续期后关闭时静默取消() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    let generation = m.relations.discoveries[&op].generation;
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    mock.inject(&mut m, Event::Shutdown);
    assert!(m.discovery_outcome(op).is_none(), "关闭不产生结果");
    assert!(m.relations.aux.work.is_empty());
    // 已登记的定时器到点也不会把它救活。
    m.clock.mono_ms = t0 + 20_000;
    let late = mock.inject(
        &mut m,
        Event::Timer {
            token: Machine::relation_token(),
            kind: TimerKind::DiscoveryDeadline {
                op_id: op,
                generation,
            },
        },
    );
    assert_eq!(rescheduled(&late, op), None);
    assert!(m.discovery_outcome(op).is_none());
}

#[test]
fn 发现在途时总期限到达如实异常收尾() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.convergences.runs.get_mut(R).unwrap().deadline_mono_ms = t0 + 25_000;
    let (_op, actions) = begin_converge(&mut m);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    m.clock.mono_ms = t0 + 25_000;
    let token = m.convergences.runs[R].token.clone();
    mock.inject(
        &mut m,
        Event::Timer {
            token: token.claim.clone(),
            kind: TimerKind::ConvergeDeadline { token },
        },
    );
    let join = m.runs.runs[R].subagent_join.as_ref().unwrap();
    assert_eq!(
        join.terminal_reason,
        Some(crate::subagent_join::TerminalReason::DiscoveryIncomplete),
        "发现没走完就到总期限，如实报发现不完整"
    );
}

#[test]
fn 完全没有回包时二十秒判超时() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, _) = begin_converge(&mut m);
    m.clock.mono_ms = t0 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

#[test]
fn 中途停止回包时从最后一个回包算起二十秒判超时() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    m.clock.mono_ms = t0 + 20_000;
    fire(&mut m, &mut mock, op);
    assert!(m.discovery_outcome(op).is_none());
    m.clock.mono_ms = t0 + 15_000 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

#[test]
fn 旧代际的迟到回包不算进展() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    let generation = m.relations.discoveries[&op].generation;
    let mut late = request(&actions, "thread/list", Some(false));
    late.operation = Operation::Discovery {
        op_id: op,
        generation: generation + 1000,
    };
    m.clock.mono_ms = t0 + 15_000;
    answer(&mut m, &mut mock, late, empty_page());
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
    m.clock.mono_ms = t0 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op), "旧回包不能让卡住的发现继续等");
}

#[test]
fn 期限不超过总期限() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.convergences.runs.get_mut(R).unwrap().deadline_mono_ms = t0 + 25_000;
    let (op, actions) = begin_converge(&mut m);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 25_000,
        "回包只能推到总期限"
    );
    m.clock.mono_ms = t0 + 25_000;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));

    // 开始时总期限已不足一个间隔：定时也不超过它。
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.convergences.runs.get_mut(R).unwrap().deadline_mono_ms = t0 + 5_000;
    let (op, _) = begin_converge(&mut m);
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + 5_000);
    m.clock.mono_ms = t0 + 5_000;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

// 整树停止，第 15 秒收到回包，期限后移到 35 秒；20 秒的旧定时器到点只重排、不结束。
#[test]
fn 整树停止_回包续期到回包时刻加空闲期() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    assert_eq!(
        m.relations.discoveries[&op].idle_timeout_ms,
        Some(DISCOVERY_MS)
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 15_000 + DISCOVERY_MS,
        "回包把期限续到 35 秒"
    );
    m.clock.mono_ms = t0 + 20_000;
    let timer = fire(&mut m, &mut mock, op);
    assert!(m.discovery_outcome(op).is_none(), "旧定时器到点不结束");
    assert_eq!(rescheduled(&timer, op), Some(15_000));
    m.clock.mono_ms = t0 + 35_000;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

// 整树停止，没有屏障、完全没有回包：登记后 20 秒整判 timeout。
#[test]
fn 整树停止_没有屏障没有回包_二十秒判超时() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, _) = begin_tree(&mut m);
    // 期限前一毫秒触发定时器：只重排到期限，发现不结束。
    m.clock.mono_ms = t0 + DISCOVERY_MS - 1;
    let actions = fire(&mut m, &mut mock, op);
    assert!(m.discovery_outcome(op).is_none(), "早 1ms 不判超时");
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Schedule {
                kind: TimerKind::DiscoveryDeadline { op_id, .. },
                delay_ms: 1,
                ..
            } if *op_id == op
        )),
        "早触发只重排 1ms 后期限"
    );
    m.clock.mono_ms = t0 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

// 整树停止，慢但健康：相邻回包间隔 15 秒，收齐超过 20 秒也能完成且完整。
#[test]
fn 整树停止_慢但一直有回包能完成() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    let mut queue: VecDeque<_> = actions.into_iter().collect();
    // 三个来源各两页：第一页带游标，第二页收尾，共 6 个回包、相邻 15 秒。
    let mut calls = 0;
    while m.discovery_outcome(op).is_none() {
        let action = queue.pop_front().expect("发现应当走完");
        let Action::Request(context) = action else {
            continue;
        };
        let result = match context.method.as_str() {
            "thread/list" | "thread/loaded/list" => {
                json!({"data": [], "nextCursor": null})
            }
            _ => continue,
        };
        calls += 1;
        assert!(calls < 8);
        m.clock.mono_ms += 15_000;
        queue.extend(answer(&mut m, &mut mock, context, Ok(result)));
    }
    assert!(m.clock.mono_ms - t0 > DISCOVERY_MS, "总耗时超过单次空闲期");
    assert!(m.discovery_outcome(op).unwrap().state.complete);
}

// 整树停止，一直有回包但收不齐：120 秒硬上限整判 timeout，期限不再后移。
#[test]
fn 整树停止_一百二十秒硬上限() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    assert_eq!(
        m.relations.discoveries[&op].hard_deadline_ms,
        t0 + TREE_DISCOVERY_HARD_MS
    );
    // 不停地回：每条分页永远给下一页游标，发现收不齐。
    let mut pending: VecDeque<RequestContext> = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::Request(c) => Some(c),
            _ => None,
        })
        .collect();
    let mut calls = 0;
    while m.clock.mono_ms < t0 + TREE_DISCOVERY_HARD_MS && m.discovery_outcome(op).is_none() {
        let Some(context) = pending.pop_front() else {
            break;
        };
        m.clock.mono_ms += 15_000;
        let out = answer(
            &mut m,
            &mut mock,
            context,
            Ok(json!({"data": [], "nextCursor": format!("还有{calls}")})),
        );
        calls += 1;
        assert!(calls < 64);
        for a in out {
            if let Action::Request(c) = a {
                pending.push_back(c);
            }
        }
    }
    assert!(
        m.relations
            .discoveries
            .get(&op)
            .is_none_or(|d| d.deadline_ms <= t0 + TREE_DISCOVERY_HARD_MS),
        "期限不超过硬上限"
    );
    if m.discovery_outcome(op).is_none() {
        m.clock.mono_ms = t0 + TREE_DISCOVERY_HARD_MS;
        fire(&mut m, &mut mock, op);
    }
    let outcome = m.discovery_outcome(op).expect("发现已结束");
    assert!(
        outcome
            .state
            .incomplete_reasons
            .contains(&"timeout".to_owned()),
        "硬上限到期判超时：{:?}",
        outcome.state.incomplete_reasons
    );
}

// 生命周期共享 40 秒硬上限。
#[test]
fn 生命周期_单次续期不超过四十秒上限() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_lifecycle(&mut m, None);
    assert_eq!(
        m.relations.discoveries[&op].hard_deadline_ms,
        t0 + LIFECYCLE_DISCOVERY_MS
    );
    m.clock.mono_ms = t0 + 30_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + LIFECYCLE_DISCOVERY_MS,
        "续期被 40 秒上限截住"
    );
    m.clock.mono_ms = t0 + LIFECYCLE_DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
}

#[test]
fn 生命周期_换代后第二次只用剩余余额() {
    for (regen_at, expected_left) in [(10_000, 20_000), (39_000, 1_000)] {
        let (mut m, _mock) = setup(false);
        let t0 = m.clock.mono_ms;
        let (op, _actions) = begin_lifecycle(&mut m, None);
        // 第一次检查在 regen_at 触发血缘变化：重查第二次，共用 t0+40s 硬上限。
        m.trees.aux.lifecycle.insert(
            op,
            LifecycleCheck {
                request: archive_request(),
                thread: P.into(),
                attempt: 1,
                first_started_at_ms: t0,
            },
        );
        m.clock.mono_ms = t0 + regen_at;
        let mut actions = Vec::new();
        m.lifecycle_lineage_changed(P, &mut actions);
        let second: Vec<u64> = m.trees.aux.lifecycle.keys().copied().collect();
        assert_eq!(second.len(), 1, "重新登记第二次发现");
        let new_op = second[0];
        assert_ne!(new_op, op);
        let discover = &m.relations.discoveries[&new_op];
        assert_eq!(
            discover.hard_deadline_ms,
            t0 + LIFECYCLE_DISCOVERY_MS,
            "硬上限仍从第一次登记起算"
        );
        assert_eq!(
            discover.deadline_ms,
            (t0 + regen_at + DISCOVERY_MS).min(t0 + LIFECYCLE_DISCOVERY_MS),
            "第二次初始期限 = 现在加空闲期且不超硬上限（{regen_at}）"
        );
        assert_eq!(
            discover.deadline_ms - (t0 + regen_at),
            expected_left.min(LIFECYCLE_DISCOVERY_MS - regen_at)
        );
    }
}

#[test]
fn 生命周期_余额为零不再登记直接拒绝() {
    for regen_at in [40_000, 45_000] {
        let (mut m, _mock) = setup(false);
        let t0 = m.clock.mono_ms;
        let (op, _actions) = begin_lifecycle(&mut m, None);
        m.trees.aux.lifecycle.insert(
            op,
            LifecycleCheck {
                request: archive_request(),
                thread: P.into(),
                attempt: 1,
                first_started_at_ms: t0,
            },
        );
        m.clock.mono_ms = t0 + regen_at;
        let mut actions = Vec::new();
        m.lifecycle_lineage_changed(P, &mut actions);
        assert!(
            m.trees.aux.lifecycle.is_empty(),
            "余额为零不再登记发现（{regen_at}）"
        );
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Request(c)
                if matches!(c.operation, Operation::Discovery { .. }))),
            "不发出发现请求（{regen_at}）"
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Send { message, .. }
                if message.to_string().contains("discoveryIncomplete"))),
            "直接拒绝并记 discoveryIncomplete（{regen_at}）"
        );
    }
}

// 屏障成功放行（第 15 秒）续到第 35 秒；之后无回包第 35 秒判 timeout；无 attachmentMissing。
#[test]
fn 屏障成功放行算进展且续期() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    released_child(&mut m, C);
    let (op, actions) = begin_tree(&mut m);
    assert!(
        m.relations
            .aux
            .child_barriers
            .contains_key(&crate::relations::ChildWaiter::Discovery(op)),
        "发现先过屏障"
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
    // 探针回报 notLoaded 且无新活动：确认未加载，屏障放行。
    m.clock.mono_ms = t0 + 15_000;
    let probe = request(&actions, "thread/read", None);
    let actions = answer(
        &mut m,
        &mut mock,
        probe,
        Ok(json!({"thread": {"id": C, "status": {"type": "notLoaded"}}})),
    );
    let list = request(&actions, "thread/loaded/list", None);
    assert!(
        matches!(list.operation, Operation::ChildSubscription { .. }),
        "是屏障的复核，不是来源查询"
    );
    answer(&mut m, &mut mock, list, empty_page());
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 15_000 + DISCOVERY_MS,
        "放行续期到第 35 秒"
    );
    m.clock.mono_ms = t0 + 35_000;
    fire(&mut m, &mut mock, op);
    let outcome = m.discovery_outcome(op).expect("发现已结束");
    assert!(timed_out(&m, op));
    assert!(
        !outcome
            .state
            .incomplete_reasons
            .contains(&"attachmentMissing".to_owned()),
        "放行成功不记 attachmentMissing"
    );
}

// 屏障超时（第 15 秒）续到第 35 秒；attachmentMissing 照旧记。
#[test]
fn 屏障超时也算进展且保留attachment_missing() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    released_child(&mut m, C);
    let (op, actions) = begin_tree(&mut m);
    m.clock.mono_ms = t0 + 15_000;
    let out = barrier_timer(&mut m, &mut mock, op);
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 15_000 + DISCOVERY_MS,
        "屏障超时续到第 35 秒"
    );
    drain(&mut m, &mut mock, out.into_iter().collect(), 0);
    let outcome = m.discovery_outcome(op).expect("发现已结束");
    assert!(!outcome.state.complete);
    assert!(outcome
        .state
        .incomplete_reasons
        .contains(&"attachmentMissing".to_owned()));
    assert!(outcome
        .state
        .missing
        .get(C)
        .is_some_and(|r| r.contains(&"attachmentMissing".to_owned())));
    let _ = actions;
}

/// 换连接后旧发现的屏障放行不能续期。
#[test]
fn 换连接后旧发现的屏障放行不续期() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    released_child(&mut m, C);
    let (op, actions) = begin_tree(&mut m);
    let initial = m.relations.discoveries[&op].deadline_ms;
    let first_probe = request(&actions, "thread/read", None);
    // 旧连接上的探针回报作废后，会在新连接代次重新探针。
    m.relations.conn_epoch += 1;
    m.clock.mono_ms = t0 + 10_000;
    let reprobe = answer(
        &mut m,
        &mut mock,
        first_probe,
        Ok(json!({"thread": {"id": C, "status": {"type": "notLoaded"}}})),
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, initial);
    let second_probe = request(&reprobe, "thread/read", None);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        second_probe,
        Ok(json!({"thread": {"id": C, "status": {"type": "notLoaded"}}})),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms, initial,
        "新连接确认的屏障放行也不能给旧连接的发现续期"
    );
}

/// 收敛令牌失效后，屏障超时不能续期。
#[test]
fn 收敛令牌失效后屏障超时不续期() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    released_child(&mut m, C);
    let (op, actions) = begin_converge(&mut m);
    assert!(
        m.relations
            .aux
            .child_barriers
            .contains_key(&crate::relations::ChildWaiter::Discovery(op)),
        "发现先过屏障"
    );
    let initial = m.relations.discoveries[&op].deadline_ms;
    // 同连接、同发现代际，只有收敛管理代际推进，令牌失效。
    m.relations.contexts.get_mut(R).unwrap().gen += 1;
    m.clock.mono_ms = t0 + 15_000;
    let out = barrier_timer(&mut m, &mut mock, op);
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms, initial,
        "令牌失效后的屏障超时不能续期"
    );
    let _ = (actions, out);
}

// 版本变化重跑不续期，硬上限不变。
#[test]
fn 版本重跑不续期且硬上限不变() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    let old_generation = m.relations.discoveries[&op].generation;
    let hard = m.relations.discoveries[&op].hard_deadline_ms;
    m.relations.aux.version += 1;
    m.clock.mono_ms = t0 + 5_000;
    let mut queue: VecDeque<Action> = actions.into_iter().collect();
    while m.relations.discoveries[&op].generation == old_generation {
        let action = queue.pop_front().expect("应走到重查");
        let Action::Request(context) = action else {
            continue;
        };
        let result = match context.method.as_str() {
            "thread/list" | "thread/loaded/list" => {
                json!({"data": [], "nextCursor": null})
            }
            _ => continue,
        };
        queue.extend(answer(&mut m, &mut mock, context, Ok(result)));
    }
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 5_000 + DISCOVERY_MS,
        "重跑那一刻期限不变：回包本身才续期"
    );
    assert_eq!(m.relations.discoveries[&op].hard_deadline_ms, hard);
}

#[test]
fn 错误回包算进展且错误原因照样记录() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        Err(json!({"code": -32000, "message": "读取失败"})),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 15_000 + DISCOVERY_MS
    );
    m.clock.mono_ms = t0 + 15_000 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    let reasons = &m.discovery_outcome(op).unwrap().state.incomplete_reasons;
    assert!(reasons.contains(&"pageError:unarchived".to_owned()));
    assert!(reasons.contains(&"timeout".to_owned()));
}

// 回包分类，三类调用方各跑一遍：上游回包（成功或错误）算进展；本地超时、连接失败、迟到回包不算。
#[test]
fn 三类调用方_回包分类() {
    for kind in ["tree", "lifecycle", "converge"] {
        let (mut m, mut mock) = if kind == "converge" {
            machine()
        } else {
            setup(false)
        };
        let t0 = m.clock.mono_ms;
        let (op, actions) = match kind {
            "tree" => begin_tree(&mut m),
            "lifecycle" => begin_lifecycle(&mut m, None),
            _ => begin_converge(&mut m),
        };
        let list = request(&actions, "thread/list", Some(false));
        let loaded = request(&actions, "thread/loaded/list", None);
        // 上游错误回包算进展。
        m.clock.mono_ms = t0 + 10_000;
        answer(
            &mut m,
            &mut mock,
            list.clone(),
            Err(json!({"code": -32000})),
        );
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + 10_000 + DISCOVERY_MS,
            "{kind} 错误回包算进展"
        );
        // 本地超时不算。
        m.clock.mono_ms = t0 + 15_000;
        mock.inject(
            &mut m,
            Event::TimedOut {
                tag: 1,
                deadline: std::time::Instant::now(),
                context: loaded.clone(),
                error: json!({"code": -32603}),
            },
        );
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + 10_000 + DISCOVERY_MS,
            "{kind} 本地超时不算"
        );
        // 连接失败不算。
        mock.inject(
            &mut m,
            Event::TransportFailed {
                context: loaded.clone(),
                error: json!({"code": -32603}),
            },
        );
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + 10_000 + DISCOVERY_MS,
            "{kind} 连接失败不算"
        );
        // 迟到回包不算。
        mock.inject(
            &mut m,
            Event::LateReply {
                context: loaded,
                result: empty_page(),
            },
        );
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + 10_000 + DISCOVERY_MS,
            "{kind} 迟到回包不算"
        );
    }
}

// 回包身份校验。
#[test]
fn 三类调用方_旧连接回包不算进展() {
    for kind in ["tree", "lifecycle", "converge"] {
        let (mut m, mut mock) = if kind == "converge" {
            machine()
        } else {
            setup(false)
        };
        let t0 = m.clock.mono_ms;
        let (op, actions) = match kind {
            "tree" => begin_tree(&mut m),
            "lifecycle" => begin_lifecycle(&mut m, None),
            _ => begin_converge(&mut m),
        };
        m.relations.conn_epoch += 1;
        m.clock.mono_ms = t0 + 15_000;
        answer(
            &mut m,
            &mut mock,
            request(&actions, "thread/list", Some(false)),
            empty_page(),
        );
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + DISCOVERY_MS,
            "{kind} 旧连接不算"
        );
    }
}

#[test]
fn 三类调用方_旧代际回包不算进展() {
    for kind in ["tree", "lifecycle", "converge"] {
        let (mut m, mut mock) = if kind == "converge" {
            machine()
        } else {
            setup(false)
        };
        let t0 = m.clock.mono_ms;
        let (op, actions) = match kind {
            "tree" => begin_tree(&mut m),
            "lifecycle" => begin_lifecycle(&mut m, None),
            _ => begin_converge(&mut m),
        };
        let generation = m.relations.discoveries[&op].generation;
        let mut late = request(&actions, "thread/list", Some(false));
        late.operation = Operation::Discovery {
            op_id: op,
            generation: generation + 1000,
        };
        m.clock.mono_ms = t0 + 15_000;
        answer(&mut m, &mut mock, late, empty_page());
        assert_eq!(
            m.relations.discoveries[&op].deadline_ms,
            t0 + DISCOVERY_MS,
            "{kind} 旧代际不算"
        );
    }
}

#[test]
fn 收敛_仅令牌失效的回包不算进展() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_converge(&mut m);
    // 同连接、同发现代际，只有收敛令牌失效（管理代际推进）。
    m.relations.contexts.get_mut(R).unwrap().gen += 1;
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
}

#[test]
fn 生命周期_换代后旧操作回包不续期且请求只答复一次() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_lifecycle(&mut m, None);
    m.trees.aux.lifecycle.insert(
        op,
        LifecycleCheck {
            request: archive_request(),
            thread: P.into(),
            attempt: 1,
            first_started_at_ms: t0,
        },
    );
    m.clock.mono_ms = t0 + 10_000;
    let mut regen = Vec::new();
    m.lifecycle_lineage_changed(P, &mut regen);
    let new_op = *m.trees.aux.lifecycle.keys().next().unwrap();
    let new_deadline = m.relations.discoveries[&new_op].deadline_ms;
    // 旧操作的迟到回包不能给新操作续期。
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(m.relations.discoveries[&new_op].deadline_ms, new_deadline);
    // 旧操作随后完成：poll 时已被移出检查表，不会答复第二次。
    m.clock.mono_ms = new_deadline;
    fire(&mut m, &mut mock, op);
    let mut poll = Vec::new();
    m.subagent_lifecycle_poll(&mut poll);
    let replies = regen
        .iter()
        .chain(&poll)
        .filter(|a| matches!(a, Action::Send { .. }))
        .count();
    assert_eq!(replies, 0, "旧操作完成不再答复原请求");
}

#[test]
fn 整树停止_旧发现结束后的迟到回包不给新发现续期() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    let old = request(&actions, "thread/list", Some(false));
    m.clock.mono_ms = t0 + DISCOVERY_MS;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));
    // 新一轮发现登记，旧发现的迟到回包不算新发现的进展。
    let (op2, _) = begin_tree(&mut m);
    assert_eq!(
        m.relations.discoveries[&op2].deadline_ms,
        t0 + 2 * DISCOVERY_MS
    );
    answer(&mut m, &mut mock, old, empty_page());
    assert_eq!(
        m.relations.discoveries[&op2].deadline_ms,
        t0 + 2 * DISCOVERY_MS
    );
}

// 空闲期限取该操作的值——收敛配 400 毫秒的对照。
#[test]
fn 空闲期限取该操作自己的值() {
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.runs.runs.get_mut(R).unwrap().convergence_config =
        Some(crate::subagent_join::ConvergenceConfig {
            discovery_timeout_ms: 400,
            ..Default::default()
        });
    m.convergences.runs.get_mut(R).unwrap().deadline_mono_ms = t0 + 20_000;
    let (op, actions) = begin_converge(&mut m);
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 400,
        "初始期限 = 配置的 400 毫秒"
    );
    m.clock.mono_ms = t0 + 300;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 700,
        "续期也用 400 毫秒"
    );
    m.clock.mono_ms = t0 + 700;
    fire(&mut m, &mut mock, op);
    assert!(timed_out(&m, op));

    // 夹到硬期限：总期限只剩 250 毫秒。
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.convergences.runs.get_mut(R).unwrap().deadline_mono_ms = t0 + 250;
    let (op, actions) = begin_converge(&mut m);
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + 250);
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 250,
        "回包不能推过总期限"
    );

    // 同一台状态机上的整树停止发现不受收敛配置影响。
    let (mut m, mut mock) = machine();
    let t0 = m.clock.mono_ms;
    m.runs.runs.get_mut(R).unwrap().convergence_config =
        Some(crate::subagent_join::ConvergenceConfig {
            discovery_timeout_ms: 400,
            ..Default::default()
        });
    let (op, actions) = begin_tree(&mut m);
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + DISCOVERY_MS);
    m.clock.mono_ms = t0 + 15_000;
    answer(
        &mut m,
        &mut mock,
        request(&actions, "thread/list", Some(false)),
        empty_page(),
    );
    assert_eq!(m.relations.discoveries[&op].deadline_ms, t0 + 35_000);
}

#[test]
fn 本地失败触发的版本重跑不续期() {
    let (mut m, mut mock) = setup(false);
    let t0 = m.clock.mono_ms;
    let (op, actions) = begin_tree(&mut m);
    let old_generation = m.relations.discoveries[&op].generation;
    m.relations.aux.version += 1;
    m.clock.mono_ms = t0 + 5_000;
    for archived in [false, true] {
        let context = request(&actions, "thread/list", Some(archived));
        answer(&mut m, &mut mock, context, empty_page());
    }
    assert_eq!(m.relations.discoveries[&op].generation, old_generation);
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 5_000 + DISCOVERY_MS
    );
    m.clock.mono_ms = t0 + 10_000;
    let context = request(&actions, "thread/loaded/list", None);
    mock.inject(
        &mut m,
        Event::TransportFailed {
            context,
            error: json!({"code": -32603, "message": "本地失败"}),
        },
    );
    assert_ne!(
        m.relations.discoveries[&op].generation, old_generation,
        "本地失败结束最后一个来源后应走到版本重跑"
    );
    assert_eq!(
        m.relations.discoveries[&op].deadline_ms,
        t0 + 5_000 + DISCOVERY_MS,
        "本地失败触发的重跑不能续期"
    );
}
