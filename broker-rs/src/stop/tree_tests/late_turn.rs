//! 整树停止确认之后，成员线程上同根的自动开轮仍须补停。
use super::*;
use crate::runs::LateTurnOutcome;
use crate::stop::late_turn::STOP_GUARD_HOLD_MS;
use crate::stop::tree::TREE_VERIFY_MS;
use crate::store::StoreOp;

const C: &str = "乙";
const WAKE: &str = "兄弟唤醒轮";
const LATE: &str = "停后自动轮";

fn sibling(shared: bool) -> Sim {
    let mut s = Sim::with_server(shared);
    s.spawn(C, "派乙", "乙首轮", "v2");
    s.turn_completed(C, "乙首轮", "completed");
    s.spawn("甲", "派甲", "甲首轮", "v2");
    let (a, b) = SubagentMock::v2_activity("interacted", "甲", "甲首轮", "派活", C);
    s.apply(a);
    s.apply(b);
    s.turn_roots.insert(WAKE.into(), json!(T));
    s.turn_started(C, WAKE);
    s
}

fn confirmed_stop(shared: bool) -> Sim {
    let mut s = sibling(shared);
    let id = s
        .call(OWNER, "broker/threads/stop", json!({"threadId": P}))
        .0;
    s.advance(TREE_VERIFY_MS);
    let r = s.response(&s.log, id).expect("停止应有回包")["result"].clone();
    assert_eq!(r["stopOutcome"], "confirmed", "{r}");
    assert!(s.m.trees.operations.is_empty());
    s
}

/// 上游自动开轮：turn/started 的 turn 带 rootTurnId（沿用邮箱消息里的根轮）。
fn auto_turn(s: &mut Sim, thread: &str, turn: &str, root: Option<Value>) -> Vec<Action> {
    s.turns
        .entry(thread.into())
        .or_default()
        .push((turn.into(), "inProgress".into()));
    let mut event = s.mock.turn_started(thread, turn);
    if let (
        Event::Notification {
            params: Some(p), ..
        },
        Some(root),
    ) = (&mut event, root)
    {
        p["turn"]["rootTurnId"] = root;
    }
    s.apply(event)
}

fn interrupted(actions: &[Action], thread: &str, turn: &str) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Request(c) if c.method == "turn/interrupt"
            && c.params.as_ref().is_some_and(|p| p["threadId"] == thread && p["turnId"] == turn))
    })
}

fn logged(actions: &[Action], turn: &str) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Store(StoreOp::AppendLog { lines, .. })
            if lines.iter().any(|l| l.contains("补停") && l.contains(turn)))
    })
}

fn log_lines(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Store(StoreOp::AppendLog { lines, .. }) => Some(lines.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn late_entry(s: &Sim, thread: &str, turn: &str) -> Option<crate::runs::LateTurnStop> {
    s.record()
        .stop_diagnostics
        .as_ref()?
        .late_turns
        .iter()
        .find(|entry| entry.thread_id == thread && entry.turn_id == turn)
        .cloned()
}

fn late_write_outcomes(actions: &[Action], thread: &str, turn: &str) -> Vec<LateTurnOutcome> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Store(StoreOp::PutRun(record)) => Some((**record).clone()),
            _ => None,
        })
        .filter_map(|record| {
            record.stop_diagnostics.and_then(|diagnostics| {
                diagnostics
                    .late_turns
                    .iter()
                    .find(|entry| entry.thread_id == thread && entry.turn_id == turn)
                    .map(|entry| entry.outcome)
            })
        })
        .collect()
}

fn guard_thread_held(s: &Sim, thread: &str) -> bool {
    s.m.trees
        .aux
        .guards
        .values()
        .any(|guard| guard.threads.contains(thread))
}

fn release_held_interrupt(s: &mut Sim, thread: &str, result: Result<Value, Value>) -> Vec<Action> {
    let index = s
        .held
        .iter()
        .position(|context| {
            context.method == "turn/interrupt"
                && matches!(context.operation, Operation::StopGuard { .. })
                && context.params.as_ref().and_then(|p| p["threadId"].as_str()) == Some(thread)
        })
        .expect("停后看守中断已扣住");
    let context = s.held.remove(index);
    s.apply(Event::Reply { context, result })
}

#[test]
fn 整树停止确认后成员线程同根自动开轮被补停并记录() {
    let mut misses = Vec::new();
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        assert_eq!(
            s.m.trees.aux.guards.len(),
            1,
            "共享={shared}：确认后应留下看守"
        );
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        if !interrupted(&actions, C, LATE) {
            misses.push(format!("共享={shared}：确认停止后同根自动开轮未被打断"));
        }
        if !logged(&actions, LATE) {
            misses.push(format!("共享={shared}：补停未写入运行事件日志"));
        }
        let lines = log_lines(&actions);
        if !lines.iter().any(|line| {
            line.contains("已发出补停")
                && line.contains(LATE)
                && line.contains(&format!("根轮 {T}"))
        }) {
            misses.push(format!("共享={shared}：事件日志缺少发出补停"));
        }
        if !lines
            .iter()
            .any(|line| line.contains("已补停") && line.contains(LATE))
        {
            misses.push(format!("共享={shared}：事件日志缺少补停成立"));
        }
        let outcomes = late_write_outcomes(&actions, C, LATE);
        if outcomes.first() != Some(&LateTurnOutcome::Stopping)
            || outcomes.last() != Some(&LateTurnOutcome::Stopped)
        {
            misses.push(format!(
                "共享={shared}：补停诊断未从 stopping 落到 stopped（{outcomes:?}）"
            ));
        }
        match late_entry(&s, C, LATE) {
            Some(entry)
                if entry.outcome == LateTurnOutcome::Stopped
                    && entry.root_turn_id == T
                    && entry.settled_at.is_some() => {}
            other => misses.push(format!("共享={shared}：最终补停诊断不符：{other:?}")),
        }
    }
    assert!(misses.is_empty(), "{misses:#?}");
}

/// 私有服务器上退订后，上游不再推送该线程的 turn/started，看守就看不到自动开轮。
#[test]
fn 整树停止确认后看守期间根线程和成员线程保持订阅() {
    let mut misses = Vec::new();
    for shared in [false, true] {
        let mut s = sibling(shared);
        let before = [P, C].map(|t| s.requests(&s.log, "thread/unsubscribe", t).len());
        let id = s
            .call(OWNER, "broker/threads/stop", json!({"threadId": P}))
            .0;
        s.advance(TREE_VERIFY_MS);
        let r = s.response(&s.log, id).expect("停止应有回包")["result"].clone();
        assert_eq!(r["stopOutcome"], "confirmed", "{r}");
        s.advance(60_000);
        for (thread, before) in [P, C].into_iter().zip(before) {
            let after = s.requests(&s.log, "thread/unsubscribe", thread).len();
            if after != before {
                misses.push(format!(
                    "共享={shared}：确认停止后退订了 {thread}（thread/unsubscribe {before} -> {after}）"
                ));
            }
        }
    }
    assert!(misses.is_empty(), "{misses:#?}");
}

#[test]
fn 停后看守只认集合内非空字符串根轮() {
    for shared in [false, true] {
        for (name, root) in [
            ("缺失", None),
            ("空值", Some(json!(""))),
            ("空白", Some(json!("  "))),
            ("非字符串", Some(json!(42))),
            ("集合外", Some(json!("别的根轮"))),
        ] {
            let mut s = confirmed_stop(shared);
            let actions = auto_turn(&mut s, C, LATE, root);
            assert!(
                !interrupted(&actions, C, LATE),
                "共享={shared} {name}不应补停"
            );
            assert!(!logged(&actions, LATE), "共享={shared} {name}不应记录");
            assert!(
                late_entry(&s, C, LATE).is_none(),
                "共享={shared} {name}不应写诊断"
            );
        }
    }
}

#[test]
fn 根线程开始新运行后看守解除且旧成员随新运行保持订阅() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        s.advance(60_000);
        let before = s.requests(&s.log, "thread/unsubscribe", C).len();
        s.client(
            OWNER,
            "turn/start",
            json!({"threadId": P, "input": []}),
            Some("新运行"),
        );
        assert!(
            s.m.trees.aux.guards.is_empty(),
            "共享={shared}：新运行应解除看守"
        );
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, LATE),
            "共享={shared}：看守解除后不应补停"
        );
        s.advance(60_000);
        let after = s.requests(&s.log, "thread/unsubscribe", C).len();
        assert_eq!(
            after, before,
            "共享={shared}：根线程新运行期间旧成员应按普通规则保持订阅"
        );
        assert!(
            s.m.relations.attachments.get(C).is_some_and(|a| a.valid),
            "共享={shared}：新运行期间旧成员应保持挂接"
        );
    }
}

#[test]
fn 看守到期后解除并恢复普通退订() {
    let Some(hold) = STOP_GUARD_HOLD_MS else {
        return;
    };
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        let before = s.requests(&s.log, "thread/unsubscribe", C).len();
        // 确认发生在停止请求之后的核实窗口内，到期时刻不早于 now - TREE_VERIFY_MS + hold。
        s.advance(hold - TREE_VERIFY_MS - 1);
        assert!(
            !s.m.trees.aux.guards.is_empty(),
            "共享={shared}：到期前看守应保留"
        );
        assert_eq!(
            s.requests(&s.log, "thread/unsubscribe", C).len(),
            before,
            "共享={shared}：到期前不应退订成员"
        );
        s.advance(TREE_VERIFY_MS + 1);
        assert!(
            s.m.trees.aux.guards.is_empty(),
            "共享={shared}：到期应解除看守"
        );
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, LATE),
            "共享={shared}：到期解除后不应补停"
        );
        s.advance(60_000);
        let after = s.requests(&s.log, "thread/unsubscribe", C).len();
        assert!(
            after > before,
            "共享={shared}：到期解除后应恢复普通退订（{before} -> {after}）"
        );
    }
}

fn confirmed_with_templates(
    shared: bool,
) -> (Sim, crate::claim::Claim, crate::relations::ActivityBinding) {
    let mut s = sibling(shared);
    let claim = s.m.claims[P].clone();
    let binding = s.m.binding(C, "乙首轮").expect("乙首轮绑定存在");
    let id = s
        .call(OWNER, "broker/threads/stop", json!({"threadId": P}))
        .0;
    s.advance(TREE_VERIFY_MS);
    let r = s.response(&s.log, id).expect("停止应有回包")["result"].clone();
    assert_eq!(r["stopOutcome"], "confirmed", "{r}");
    (s, claim, binding)
}

#[test]
fn 共享看守不能越过独立认领外部绑定或冲突() {
    for case in ["独立认领", "外部绑定", "显式冲突"] {
        let (mut s, claim_template, binding_template) = confirmed_with_templates(true);
        match case {
            "独立认领" => {
                let mut claim = claim_template;
                claim.run_id = Some("外部运行".into());
                claim.claim_id = 99;
                s.m.claims.insert(C.into(), claim);
            }
            "外部绑定" => {
                let mut binding = binding_template;
                binding.turn_id = LATE.into();
                binding.run_id = "外部运行".into();
                binding.status = BindingStatus::Bound;
                s.m.relations
                    .bindings
                    .insert((C.into(), LATE.into()), binding);
            }
            "显式冲突" => {
                let mut binding = binding_template;
                binding.turn_id = LATE.into();
                binding.status = BindingStatus::Conflict("冲突".into());
                s.m.relations
                    .bindings
                    .insert((C.into(), LATE.into()), binding);
            }
            _ => unreachable!("未知排除用例"),
        }
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(!interrupted(&actions, C, LATE), "{case}不应补停");
        assert!(!logged(&actions, LATE), "{case}不应记录补停");
        assert!(late_entry(&s, C, LATE).is_none(), "{case}不应写补停诊断");
    }
}

#[test]
fn 补停中断失败记为未确认且轮结束后改为已补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        s.hold.push(("turn/interrupt".into(), C.into()));
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(interrupted(&actions, C, LATE));
        assert_eq!(
            late_entry(&s, C, LATE).map(|entry| entry.outcome),
            Some(LateTurnOutcome::Stopping)
        );
        let settle = release_held_interrupt(
            &mut s,
            C,
            Err(json!({"code": -32000, "message": "服务器拒绝"})),
        );
        let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
        assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed, "共享={shared}");
        assert!(
            entry
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("中断失败：服务器拒绝")),
            "共享={shared}：原因不符 {:?}",
            entry.reason
        );
        assert!(
            log_lines(&settle)
                .iter()
                .any(|line| line.contains("补停未确认（中断失败：服务器拒绝）")),
            "共享={shared}：未确认日志缺失"
        );
        assert!(
            !s.timers
                .iter()
                .any(|(_, _, _, kind)| matches!(kind, TimerKind::StopGuardVerify { .. })),
            "共享={shared}：失败后不应留下核实计时"
        );
        s.turn_completed(C, LATE, "interrupted");
        assert_eq!(
            late_entry(&s, C, LATE).map(|entry| entry.outcome),
            Some(LateTurnOutcome::Stopped),
            "共享={shared}：轮结束应改为已补停"
        );
    }
}

#[test]
fn 确认后发现的新后代线程也纳入看守并保持订阅() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        let descendant = "丙";
        s.mock.register(descendant, Some(C), "v2", false, true);
        s.children
            .entry(C.into())
            .or_default()
            .push(descendant.into());
        let (started, completed) =
            SubagentMock::v2_activity("started", C, WAKE, "派丙", descendant);
        s.apply(started);
        s.apply(completed);
        assert!(
            s.m.thread_relation(descendant).is_some(),
            "共享={shared}：新后代血缘应先被发现"
        );
        let before = s.requests(&s.log, "thread/unsubscribe", descendant).len();
        let actions = auto_turn(&mut s, descendant, LATE, Some(json!(T)));
        assert!(
            interrupted(&actions, descendant, LATE),
            "共享={shared}：新后代同根轮应补停"
        );
        assert!(
            guard_thread_held(&s, descendant),
            "共享={shared}：新后代应纳入看守成员"
        );
        s.advance(60_000);
        let after = s.requests(&s.log, "thread/unsubscribe", descendant).len();
        assert_eq!(before, after, "共享={shared}：看守期间不应退订新后代");
    }
}

#[test]
fn 同一轮重复开始只补停一次() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        let first = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert_eq!(
            s.requests(&first, "turn/interrupt", C)
                .iter()
                .filter(|context| context.params.as_ref().unwrap()["turnId"] == LATE)
                .count(),
            1,
            "共享={shared}：首次应补停一次"
        );
        let second = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(
            !interrupted(&second, C, LATE),
            "共享={shared}：重复开始不应再次补停"
        );
    }
}

#[test]
fn 十五秒后本轮仍活动则补停未确认() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        s.never.insert(C.into());
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(interrupted(&actions, C, LATE));
        let verify = s.advance(TREE_VERIFY_MS);
        let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
        assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed, "共享={shared}");
        assert_eq!(
            entry.reason.as_deref(),
            Some("15 秒后本轮仍在进行"),
            "共享={shared}"
        );
        assert!(
            log_lines(&verify)
                .iter()
                .any(|line| line.contains("补停未确认（15 秒后本轮仍在进行）")),
            "共享={shared}：核实日志缺失"
        );
        assert!(
            s.m.trees
                .aux
                .guards
                .values()
                .all(|guard| guard.pending.is_empty()),
            "共享={shared}：核实后不应留下待结算项"
        );
    }
}

#[test]
fn 线程删除通知解除根看守() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        s.notify(json!({"method": "thread/deleted", "params": {"threadId": P}}));
        assert!(
            s.m.trees.aux.guards.is_empty(),
            "共享={shared}：删除根线程应解除看守"
        );
        let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, LATE),
            "共享={shared}：解除后不应补停"
        );
    }
}

#[test]
fn 关闭清空停后看守() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        assert!(!s.m.trees.aux.guards.is_empty());
        s.apply(Event::Shutdown);
        assert!(
            s.m.trees.aux.guards.is_empty(),
            "共享={shared}：关闭应清空看守"
        );
    }
}

#[test]
fn 看守解除时待核实补停按未确认记录() {
    let mut s = confirmed_stop(false);
    s.hold.push(("turn/interrupt".into(), C.into()));
    auto_turn(&mut s, C, LATE, Some(json!(T)));
    s.client(
        OWNER,
        "turn/start",
        json!({"threadId": P, "input": []}),
        Some("新运行"),
    );
    let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
    assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed);
    assert_eq!(entry.reason.as_deref(), Some("看守已解除"));
    let stale = release_held_interrupt(&mut s, C, Ok(json!({})));
    assert!(
        stale.is_empty() || !interrupted(&stale, C, LATE),
        "解除后的迟到回包不应产生新的补停"
    );
    assert_eq!(
        late_entry(&s, C, LATE).map(|entry| entry.outcome),
        Some(LateTurnOutcome::Unconfirmed)
    );
}
