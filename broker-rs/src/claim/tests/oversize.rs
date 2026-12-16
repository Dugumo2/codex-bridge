//! 上游回包超限时 broker 自身状态。
use super::*;
use crate::relations::rollout_pairing::{ReadTicket, ReadTicketState};

const BYTES: u64 = 11 * 1024 * 1024;
const LIMIT: u64 = 10 * 1024 * 1024;

pub(super) fn oversize_result(method: &str, attach_to_source: bool) -> Value {
    proto::oversize_reply_error(
        proto::UpstreamReply::Result,
        None,
        BYTES,
        LIMIT,
        method,
        attach_to_source,
    )
}

fn oversize_error(method: &str) -> Value {
    proto::oversize_reply_error(
        proto::UpstreamReply::Error,
        Some(-32602),
        BYTES,
        LIMIT,
        method,
        false,
    )
}

/// 登记一个在途的会话文件补读票据；观察缺口在同一 step 里把它退休成 Retired。
fn ticket(machine: &mut Machine, id: u64, thread: &str) {
    machine.relations.aux.rollout.rollout_reads.insert(
        id,
        ReadTicket {
            id,
            thread: thread.into(),
            conn_epoch: machine.relations.conn_epoch,
            deadline: u64::MAX,
            state: ReadTicketState::Active,
        },
    );
}

fn ticket_state(machine: &Machine, id: u64) -> ReadTicketState {
    machine.relations.aux.rollout.rollout_reads[&id].state
}

fn oversized_send(actions: &[Action]) -> bool {
    sends(actions)
        .iter()
        .any(|(_, message)| message["error"]["data"]["reason"] == "upstreamMessageTooLarge")
}

#[test]
fn 裸恢复成功超限清除关闭证据并作废在途状态读() {
    use super::super::status_read::{StatusCaller, StatusQuery};
    let mut m = Machine::new(false);
    apply(&mut m, notify("thread/closed", json!({"threadId":"线程"})));
    assert!(m.closed_runtime("线程").is_some());
    let mut reads = Vec::new();
    m.begin_status_read(
        "线程",
        None,
        StatusQuery::Busy,
        StatusCaller::ContinueCheck { round: 1 },
        &mut reads,
    );
    let resume = first_request(&apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId":"线程"}))),
    ));
    reply_typed(
        &mut m,
        &resume,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.closed_runtime("线程").is_none());
    let retry = reply(
        &mut m,
        &first_request(&reads),
        Ok(json!({"thread":{"id":"线程","status":{"type":"notLoaded"}}})),
    );
    assert_eq!(first_request(&retry).method, "thread/read");
    assert!(m.records["线程"].subscribed);
}

#[test]
fn 内部恢复成功缺少线程号仍清除关闭证据并作废旧读取() {
    use super::super::status_read::{StatusCaller, StatusQuery};
    for shared in [false, true] {
        let mut m = Machine::new(shared);
        apply(&mut m, notify("thread/closed", json!({"threadId":"线程"})));
        let mut reads = Vec::new();
        m.begin_status_read(
            "线程",
            None,
            StatusQuery::Busy,
            StatusCaller::ContinueCheck { round: 1 },
            &mut reads,
        );
        let resume = first_request(&apply(
            &mut m,
            client(request(1, 7, "turn/start", json!({"threadId":"线程"}))),
        ));
        assert_eq!(resume.operation, Operation::ResumeBarrier);
        reply(&mut m, &resume, Ok(json!({})));
        assert!(m.closed_runtime("线程").is_none());
        let retry = reply(
            &mut m,
            &first_request(&reads),
            Ok(json!({"thread":{"id":"线程","status":{"type":"notLoaded"}}})),
        );
        assert_eq!(first_request(&retry).method, "thread/read");
        assert!(m.records["线程"].subscribed);
    }
}

#[test]
fn 开工屏障恢复成功超限仍记订阅并继续开工() {
    for shared in [false, true] {
        let mut m = Machine::new(shared);
        let resume = first_request(&apply(
            &mut m,
            client(request(
                1,
                7,
                "turn/start",
                json!({"threadId":"线程","input":[]}),
            )),
        ));
        assert_eq!(resume.operation, Operation::ResumeBarrier);
        let actions = reply_typed(
            &mut m,
            &resume,
            Err(oversize_result("thread/resume", false)),
            Some(proto::UpstreamReply::Result),
        );
        assert_eq!(first_request(&actions).method, "turn/start");
        assert!(m.records["线程"].subscribed);
    }
}

/// 裸线程号的转发恢复、结果回包超限——订阅事实照记，索引字段不学，记该线程缺口。
#[test]
fn 裸恢复回包超限仍记订阅且记本线程缺口() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    assert_eq!(context.method, "thread/resume");
    assert_eq!(context.operation, Operation::Forward);
    let actions = reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed);
    // 索引字段不学：线程索引里没有新条目。
    assert!(!m.runs.index.threads.contains_key("线程"));
    // 记该线程一次观察缺口；别的线程不受影响。
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Active);
    // 客户端收到的是 6 的超限错误，不是可重试的本地超时。
    assert!(oversized_send(&actions));
}

#[test]
fn 伪造超限字段的普通恢复错误不记订阅() {
    let mut m = Machine::new(false);
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    // 传输层没有给出超限身份时，即使错误对象字段形状完全相同，也不能按超限结果学习。
    reply(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
    );
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
}

/// 转发的 thread/fork 结果回包超限——什么都不学、记全局缺口；随后的
/// thread/started 通知照常认出新线程（不主动补发现，已定事项 5）。
#[test]
fn fork结果回包超限不学且记全局缺口() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 8, "thread/fork", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    let actions = reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/fork", false)),
        Some(proto::UpstreamReply::Result),
    );
    // broker 没学到新线程、也没把源线程记成已订阅。
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
    assert!(!m.runs.index.threads.contains_key("线程"));
    // 全局观察缺口；告警带源线程号。
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Retired);
    assert!(actions
        .iter()
        .any(|a| matches!(a, Action::Warn(w) if w.contains("线程"))));
    // 客户端收到的不是「可重试」的本地超时。
    assert!(oversized_send(&actions));
    // 随后的 thread/started 通知照常让 broker 认出新线程。
    apply(
        &mut m,
        notify("thread/started", json!({"thread": {"id": "新线程"}})),
    );
    assert!(m.relations.attachments.contains_key("新线程"));
}

/// broker 自己发的线程状态读取、子结果读取回包超限——走各自现有的
/// 读取失败分支，不记订阅、不记观察缺口、broker 不退出。
#[test]
fn 自有读取回包超限走既有失败分支() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    for operation in [
        Operation::StatusRead {
            read_id: 1,
            generation: 0,
        },
        Operation::ChildResultRead {
            token: crate::subagent_join::ConvergeToken {
                run_id: "run-1".into(),
                claim: ClaimToken {
                    thread_id: "线程".into(),
                    claim_id: 0,
                },
                manage_gen: 0,
                conn_epoch: 0,
                generation: 0,
            },
            read_id: crate::subagent_join::BatchReadId(1),
            key: crate::subagent_join::ActivityKey {
                thread_id: "线程".into(),
                activity_seq: 1,
                turn_id: None,
            },
            page_generation: 0,
        },
    ] {
        let context = RequestContext {
            resume_retried: false,
            stream_id: None,
            review_id: None,
            oversize: None,
            sent_conn_epoch: None,
            client: None,
            token: None,
            operation,
            method: "thread/read".into(),
            params: Some(json!({"threadId": "线程"})),
        };
        reply_typed(
            &mut m,
            &context,
            Err(oversize_result("thread/read", false)),
            Some(proto::UpstreamReply::Result),
        );
        assert!(!m.closing);
        assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
    }
    // broker 自有请求不记观察缺口。
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Active);
}

/// 恢复目标对照。裸线程号（含 path 空串）→ 记订阅；带 history 或
/// 非空 path → 不记订阅、不学索引、记全局缺口并告警；连接换代或关闭中 → 不记订阅。
#[test]
fn 恢复目标对照() {
    for params in [
        json!({"threadId": "线程"}),
        json!({"threadId": "线程", "path": ""}),
    ] {
        let mut m = Machine::new(false);
        let actions = apply(
            &mut m,
            client(request(1, 7, "thread/resume", params.clone())),
        );
        let context = first_request(&actions);
        reply_typed(
            &mut m,
            &context,
            Err(oversize_result("thread/resume", false)),
            Some(proto::UpstreamReply::Result),
        );
        assert!(m.records["线程"].subscribed, "裸线程号 params={params}");
    }
    for params in [
        json!({"threadId": "线程", "history": [1]}),
        json!({"threadId": "线程", "path": "/tmp/会话.jsonl"}),
    ] {
        let mut m = Machine::new(false);
        ticket(&mut m, 1, "线程");
        ticket(&mut m, 2, "别的线程");
        let actions = apply(
            &mut m,
            client(request(1, 7, "thread/resume", params.clone())),
        );
        let context = first_request(&actions);
        let actions = reply_typed(
            &mut m,
            &context,
            Err(oversize_result("thread/resume", false)),
            Some(proto::UpstreamReply::Result),
        );
        assert!(
            !m.records.get("线程").is_some_and(|r| r.subscribed),
            "params={params}"
        );
        assert!(!m.runs.index.threads.contains_key("线程"));
        assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
        // 全局缺口：无关线程的在途读取同样作废。
        assert_eq!(
            ticket_state(&m, 2),
            ReadTicketState::Retired,
            "params={params}"
        );
        assert!(actions
            .iter()
            .any(|a| matches!(a, Action::Warn(w) if w.contains("线程"))));
    }
    // 回包到达时连接已换代：不记订阅，记全局缺口。
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    m.relations.conn_epoch += 1;
    reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Retired);
    // broker 在关闭中：不记订阅。
    let mut m = Machine::new(false);
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    m.closing = true;
    reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
}

/// broker 侧：thread/fork 错误回包超限——什么都不学、记全局缺口。
#[test]
fn fork错误回包超限记全局缺口() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 8, "thread/fork", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    let actions = reply_typed(
        &mut m,
        &context,
        Err(oversize_error("thread/fork")),
        Some(proto::UpstreamReply::Error),
    );
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
    assert!(!m.runs.index.threads.contains_key("线程"));
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Retired);
    // 客户端收到 upstreamReply=error 的错误。
    assert!(sends(&actions).iter().any(|(_, message)| {
        message["error"]["data"]["upstreamReply"] == "error"
            && message["error"]["data"].get("effect").is_none()
    }));
}

/// 超限回包也计入发现进展（发现期限照常续期）。
#[test]
fn 超限回包计入发现进展() {
    let mut m = Machine::new(false);
    let mut sink = Vec::new();
    let op_id = m.begin_discovery(
        "线程",
        crate::relations::DiscoveryScope::Subtree,
        crate::relations::DiscoveryCaller::TreeStop {
            tree_op: 1,
            round: 1,
        },
        &mut sink,
    );
    let generation = m.relations.discoveries[&op_id].generation;
    let before = m.relations.discoveries[&op_id].deadline_ms;
    m.clock.mono_ms += 1;
    let context = RequestContext {
        resume_retried: false,
        stream_id: None,
        review_id: None,
        oversize: None,
        sent_conn_epoch: None,
        client: None,
        token: None,
        operation: Operation::Discovery { op_id, generation },
        method: "thread/list".into(),
        params: None,
    };
    reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/list", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.relations.discoveries[&op_id].deadline_ms > before);
}

/// 迟到的超限回包——状态学习按恢复目标对照的规则，但在途发现期限不后移，
/// 客户端没有第二次答复。
#[test]
fn 迟到超限回包不续期且按恢复目标对照学习() {
    let mut m = Machine::new(false);
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let mut context = first_request(&actions);
    context.oversize = Some(proto::UpstreamReply::Result);
    let mut sink = Vec::new();
    let op_id = m.begin_discovery(
        "线程",
        crate::relations::DiscoveryScope::Subtree,
        crate::relations::DiscoveryCaller::TreeStop {
            tree_op: 1,
            round: 1,
        },
        &mut sink,
    );
    let before = m.relations.discoveries[&op_id].deadline_ms;
    m.clock.mono_ms += 1;
    let actions = apply(
        &mut m,
        Event::LateReply {
            context,
            result: Err(oversize_result("thread/resume", false)),
        },
    );
    // 状态学习按恢复目标对照：订阅事实照记。
    assert!(m.records["线程"].subscribed);
    // 发现期限没有后移。
    assert_eq!(m.relations.discoveries[&op_id].deadline_ms, before);
    // 客户端没有第二次答复。
    assert!(!oversized_send(&actions));
    assert!(sends(&actions).is_empty());
    // 迟到的超限回包落在发现操作自己的上下文上时，同样不给发现续期。
    let generation = m.relations.discoveries[&op_id].generation;
    let context = RequestContext {
        resume_retried: false,
        stream_id: None,
        review_id: None,
        oversize: Some(proto::UpstreamReply::Result),
        sent_conn_epoch: None,
        client: None,
        token: None,
        operation: Operation::Discovery { op_id, generation },
        method: "thread/list".into(),
        params: None,
    };
    apply(
        &mut m,
        Event::LateReply {
            context,
            result: Err(oversize_result("thread/list", false)),
        },
    );
    assert_eq!(m.relations.discoveries[&op_id].deadline_ms, before);
}

/// 转发的 thread/fork 带 attachToSource:true、结果回包超限——与转发 thread/fork 相同：
/// 什么都不学、记一次全局观察缺口、不发起发现。
#[test]
fn fork挂源参数按fork结果超限处理() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(
            1,
            8,
            "thread/fork",
            json!({"threadId": "线程", "attachToSource": true}),
        )),
    );
    let context = first_request(&actions);
    let actions = reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/fork", true)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(!m.records.get("线程").is_some_and(|r| r.subscribed));
    assert!(!m.runs.index.threads.contains_key("线程"));
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Retired);
    // 不发起发现：没有 Discovery 操作请求。
    assert!(!actions.iter().any(|a| matches!(
        a,
        Action::Request(c) if matches!(c.operation, Operation::Discovery { .. })
    )));
    assert!(oversized_send(&actions));
}

/// 超限通知带来的观察缺口，线程号是 broker 没认领、没订阅的——记全局
/// 观察缺口，不为这个线程号建任何状态；线程号已知的对照仍记该线程的缺口。
#[test]
fn 未知线程号的缺口按全局处理() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    apply(
        &mut m,
        Event::ObservationGap {
            thread: Some("陌生线程".into()),
        },
    );
    // 按全局缺口处理：该线程号没有建起状态，且别的线程的在途读取被记缺口。
    assert!(!m.records.contains_key("陌生线程"));
    assert!(!m.claims.contains_key("陌生线程"));
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    // 已知线程的对照：仍记该线程的缺口，别的线程不受影响。
    m.record("已知").subscribed = true;
    ticket(&mut m, 2, "已知");
    ticket(&mut m, 3, "其他");
    apply(
        &mut m,
        Event::ObservationGap {
            thread: Some("已知".into()),
        },
    );
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 3), ReadTicketState::Active);
}

/// 补充：与成功路径一致，静默期或认领已换代时裸恢复的超限回包仍记订阅
/// （上游已订阅，broker 要记下才会在之后退订）。
#[test]
fn 静默期与认领换代仍记订阅() {
    let mut m = Machine::new(false);
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    m.quiescing = true;
    reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed);

    let mut m = Machine::new(false);
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let mut context = first_request(&actions);
    context.token = Some(ClaimToken {
        thread_id: "线程".into(),
        claim_id: 999,
    });
    assert!(!m.current(context.token.as_ref().unwrap()));
    reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed);
}

/// 补充：broker 自己发的同线程 thread/resume 回包先到，不取走转发请求登记的连接代次。
#[test]
fn 自有恢复回包不取走转发登记() {
    let mut m = Machine::new(false);
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let context = first_request(&actions);
    let barrier = RequestContext {
        resume_retried: false,
        stream_id: None,
        review_id: None,
        oversize: None,
        sent_conn_epoch: None,
        client: None,
        token: None,
        operation: Operation::ResumeBarrier,
        method: "thread/resume".into(),
        params: Some(json!({"threadId": "线程"})),
    };
    reply_typed(
        &mut m,
        &barrier,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    let actions = reply_typed(
        &mut m,
        &context,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed);
    // 只记本线程缺口，没有退化成全局缺口加告警。
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Active);
    assert!(!actions
        .iter()
        .any(|a| matches!(a, Action::Warn(w) if w.contains("全局观察缺口"))));
}

/// 同一线程两个并发转发的裸恢复，连接代次必须按请求绑定；
/// 第一个回包不能取走第二个请求的代次。
#[test]
fn 同线程并发裸恢复都按各自请求记订阅且只记本线程缺口() {
    let mut m = Machine::new(false);
    ticket(&mut m, 1, "线程");
    ticket(&mut m, 2, "别的线程");
    let actions = apply(
        &mut m,
        client(request(1, 7, "thread/resume", json!({"threadId": "线程"}))),
    );
    let first = first_request(&actions);
    let actions = apply(
        &mut m,
        client(request(1, 8, "thread/resume", json!({"threadId": "线程"}))),
    );
    let second = first_request(&actions);

    let first_actions = reply_typed(
        &mut m,
        &first,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed);
    assert_eq!(ticket_state(&m, 1), ReadTicketState::Retired);
    assert_eq!(ticket_state(&m, 2), ReadTicketState::Active);
    // 撤掉订阅事实后再答第二个请求：它必须凭自己的上下文重新记上。
    m.record("线程").subscribed = false;
    let second_actions = reply_typed(
        &mut m,
        &second,
        Err(oversize_result("thread/resume", false)),
        Some(proto::UpstreamReply::Result),
    );
    assert!(m.records["线程"].subscribed, "第二个并发回包也要记订阅");
    assert_eq!(
        ticket_state(&m, 2),
        ReadTicketState::Active,
        "第二个并发回包不能退化成全局缺口"
    );
    for actions in [first_actions, second_actions] {
        assert!(!actions
            .iter()
            .any(|a| matches!(a, Action::Warn(w) if w.contains("全局观察缺口"))));
    }
}
