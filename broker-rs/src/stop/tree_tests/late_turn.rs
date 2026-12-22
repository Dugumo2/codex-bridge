//! 整树停止确认之后，成员线程上同根的自动开轮仍须补停。
use super::*;
use crate::claim::{TimerKey, ENDED_PER_THREAD, MAX_HISTORY};
use crate::relations::RelationKind;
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

fn confirmed_child_stop(shared: bool) -> Sim {
    let mut s = confirmed_stop(shared);
    discover_descendant(&mut s, C, WAKE, "丙");
    let guard_id =
        *s.m.trees
            .aux
            .guards
            .keys()
            .next()
            .expect("确认后应留下看守");
    let mut guard = s.m.trees.aux.guards[&guard_id].clone();
    guard.root_thread = C.into();
    guard.threads = BTreeSet::from([C.into(), "丙".into()]);
    guard.forgotten.clear();
    s.m.trees.aux.guards.insert(guard_id, guard);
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

fn mark_external_turn(s: &mut Sim, thread: &str, turn: &str, status: &str) {
    let turns = s.turns.entry(thread.into()).or_default();
    let (_, current) = turns
        .iter_mut()
        .find(|(id, _)| id == turn)
        .expect("外部轮次存在");
    *current = status.into();
}

fn complete_external_in_progress(s: &mut Sim, thread: &str) {
    if let Some(turns) = s.turns.get_mut(thread) {
        for (_, status) in turns.iter_mut() {
            if status == "inProgress" {
                *status = "interrupted".into();
            }
        }
    }
}

/// 让活动核实先读到 active 元数据，再读到不含目标轮的空存储页。
fn active_missing_verify(s: &mut Sim, other_turn: &str) -> Vec<Action> {
    s.turns
        .entry(C.into())
        .or_default()
        .push((other_turn.into(), "inProgress".into()));
    s.hold.push(("thread/read".into(), C.into()));
    s.hold.push(("thread/turns/list".into(), C.into()));
    let mut all = s.advance(TREE_VERIFY_MS);
    assert!(
        s.m.status_reads.reads.values().any(|read| matches!(
            read.caller,
            crate::claim::status_read::StatusCaller::StopGuardVerify { .. }
        )),
        "核实读取应已开始"
    );
    all.extend(s.release("thread/read", C));
    complete_external_in_progress(s, C);
    all.extend(s.release("thread/turns/list", C));
    all
}

fn discover_descendant(s: &mut Sim, parent: &str, parent_turn: &str, child: &str) {
    s.mock.register(child, Some(parent), "v2", false, true);
    s.children
        .entry(parent.into())
        .or_default()
        .push(child.into());
    let item = format!("派{child}");
    let (started, completed) =
        SubagentMock::v2_activity("started", parent, parent_turn, &item, child);
    s.apply(started);
    s.apply(completed);
    assert!(s.m.thread_relation(child).is_some(), "新后代血缘应先被发现");
}

/// 子线程上的独立认领运行：上游接受开轮，随后开始并正常结束。
fn independent_turn(s: &mut Sim, thread: &str, run: &str, turn: &str) -> Vec<Action> {
    s.m.records.entry(thread.into()).or_default().subscribed = true;
    let mut all = s.client(
        2,
        "turn/start",
        json!({"threadId": thread, "input": [{"type": "text", "text": "直接输入"}]}),
        Some(run),
    );
    let start = all
        .iter()
        .find_map(|a| match a {
            Action::Request(c) if c.method == "turn/start" => Some(c.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("独立认领开轮应转发：{all:?}"));
    if let Some(index) = s.held.iter().position(|c| {
        c.method == "turn/start"
            && c.params.as_ref().and_then(|p| p["threadId"].as_str()) == Some(thread)
    }) {
        s.held.remove(index);
    }
    all.extend(s.apply(Event::Reply {
        context: start,
        result: Ok(json!({"turn": {"id": turn}})),
    }));
    all.extend(s.turn_started(thread, turn));
    all.extend(s.turn_completed(thread, turn, "completed"));
    all
}

fn begin_held_guard_verify_read(s: &mut Sim) -> u64 {
    s.hold.push(("thread/read".into(), C.into()));
    s.advance(TREE_VERIFY_MS);
    s.m.status_reads
        .reads
        .iter()
        .find_map(|(id, read)| {
            matches!(
                read.caller,
                crate::claim::status_read::StatusCaller::StopGuardVerify { .. }
            )
            .then_some(*id)
        })
        .expect("核实读取应已登记")
}

fn status_read_canceled(s: &Sim, actions: &[Action], read_id: u64) -> bool {
    let unscheduled = actions
        .iter()
        .any(|a| matches!(a, Action::Unschedule { key } if key == &TimerKey::StatusRead(read_id)));
    let timer_gone = !s.timers.iter().any(|(_, _, token, kind)| {
        kind.key(token).as_ref() == Some(&TimerKey::StatusRead(read_id))
    });
    !s.m.status_reads.reads.contains_key(&read_id) && unscheduled && timer_gone
}

fn unsubscribe_count(s: &Sim, thread: &str) -> usize {
    s.requests(&s.log, "thread/unsubscribe", thread).len()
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

#[test]
fn 核实读到线程活动但无本轮时不算已补停并再核实() {
    let mut s = confirmed_stop(false);
    s.never.insert(C.into());
    let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
    assert!(interrupted(&actions, C, LATE));
    mark_external_turn(&mut s, C, LATE, "interrupted");

    active_missing_verify(&mut s, "其他活动甲");
    assert_eq!(
        late_entry(&s, C, LATE).map(|entry| entry.outcome),
        Some(LateTurnOutcome::Stopping),
        "首次读到活动但无本轮时仍应待核实"
    );
    assert!(
        s.timers.iter().any(|(_, _, _, kind)| matches!(
            kind,
            TimerKind::StopGuardVerify { turn, .. } if turn == LATE
        )),
        "首次读到活动但无本轮时应重排核实"
    );

    active_missing_verify(&mut s, "其他活动乙");
    assert_eq!(
        late_entry(&s, C, LATE).map(|entry| entry.outcome),
        Some(LateTurnOutcome::Stopping),
        "第一次重读仍应再核实一次"
    );
    active_missing_verify(&mut s, "其他活动丙");
    let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
    assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed);
    assert_eq!(
        entry.reason.as_deref(),
        Some("线程仍在活动，未能核实本轮已结束")
    );

    s.turn_completed(C, LATE, "interrupted");
    assert_eq!(
        late_entry(&s, C, LATE).map(|entry| entry.outcome),
        Some(LateTurnOutcome::Stopped),
        "随后收到完成通知仍应改为已补停"
    );
}

#[test]
fn 看守不纳入以成员为父的非子代理线程() {
    let mut s = confirmed_stop(false);
    let review = "审执";
    let subagent = "丙";
    discover_descendant(&mut s, C, WAKE, review);
    discover_descendant(&mut s, C, WAKE, subagent);
    s.m.relations
        .edges
        .get_mut(review)
        .expect("审执边存在")
        .kind = RelationKind::ReviewExecution;

    let review_actions = auto_turn(&mut s, review, LATE, Some(json!(T)));
    assert!(
        !interrupted(&review_actions, review, LATE),
        "非子代理边挂到成员下不应纳入看守"
    );
    assert!(
        !guard_thread_held(&s, review),
        "非子代理线程不应进入看守成员表"
    );
    assert!(
        late_entry(&s, review, LATE).is_none(),
        "非子代理线程不应写补停诊断"
    );

    let subagent_actions = auto_turn(&mut s, subagent, LATE, Some(json!(T)));
    assert!(
        interrupted(&subagent_actions, subagent, LATE),
        "子代理后代仍应补停"
    );
}

#[test]
fn 看守根为子线程时遗忘其父线程不影响看守范围() {
    for shared in [false, true] {
        let mut s = confirmed_child_stop(shared);
        let guard_id =
            *s.m.trees
                .aux
                .guards
                .keys()
                .next()
                .expect("确认后应留下看守");
        assert_eq!(
            s.m.trees.aux.guards[&guard_id].root_thread, C,
            "共享={shared}：看守根应是被停止的子线程"
        );

        s.notify(json!({"method": "thread/deleted", "params": {"threadId": P}}));
        assert!(
            s.m.trees.aux.guards[&guard_id].forgotten.contains(P),
            "共享={shared}：父线程应记入已遗忘集合"
        );
        assert!(
            s.m.stop_guard_holds(C),
            "共享={shared}：看守根本身仍应在看守内"
        );
        assert!(
            s.m.stop_guard_holds("丙"),
            "共享={shared}：看守根的后代仍应在看守内"
        );

        for (thread, turn) in [(C, "根线程停后轮"), ("丙", "后代停后轮")] {
            let actions = auto_turn(&mut s, thread, turn, Some(json!(T)));
            assert!(
                interrupted(&actions, thread, turn),
                "共享={shared}：{thread}的同根轮应补停"
            );
            assert_eq!(
                late_write_outcomes(&actions, thread, turn).first(),
                Some(&LateTurnOutcome::Stopping),
                "共享={shared}：{thread}应写入补停中诊断"
            );
        }
    }
}

#[test]
fn 遗忘成员线程时结算待核实补停并不再纳入() {
    let mut s = confirmed_stop(false);
    let descendant = "丙";
    discover_descendant(&mut s, C, WAKE, descendant);
    let descendant_first = auto_turn(&mut s, descendant, "后代先看守轮", Some(json!(T)));
    assert!(interrupted(&descendant_first, descendant, "后代先看守轮"));
    assert!(guard_thread_held(&s, descendant));
    s.hold.push(("turn/interrupt".into(), C.into()));
    let actions = auto_turn(&mut s, C, LATE, Some(json!(T)));
    assert!(interrupted(&actions, C, LATE));

    // 归档回包经同一个遗忘入口；直接调用入口可保留血缘边，专门核对遗忘屏障。
    let mut forgotten_actions = Vec::new();
    s.m.run_forget_thread(C, &mut forgotten_actions);
    s.absorb(forgotten_actions);
    let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
    assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed);
    assert_eq!(entry.reason.as_deref(), Some("线程已遗忘"));
    assert!(
        !s.timers.iter().any(|(_, _, _, kind)| matches!(
            kind,
            TimerKind::StopGuardVerify { turn, .. } if turn == LATE
        )),
        "遗忘后不应留下核实计时"
    );
    assert!(
        !s.m.stop_guard_holds(descendant),
        "经过已遗忘祖先的成员不应再被看守持有"
    );

    let again = auto_turn(&mut s, C, "遗忘后开轮", Some(json!(T)));
    assert!(
        !interrupted(&again, C, "遗忘后开轮"),
        "已遗忘成员不应重新纳入看守"
    );
    let descendant_again = auto_turn(&mut s, descendant, "遗忘后代开轮", Some(json!(T)));
    assert!(
        !interrupted(&descendant_again, descendant, "遗忘后代开轮"),
        "经过已遗忘祖先的后代不应纳入看守"
    );
}

#[test]
fn 看守期间子线程独立运行结束后解除看守时退订() {
    let mut s = confirmed_stop(false);
    s.m.relations
        .edges
        .get_mut(C)
        .expect("成员边存在")
        .can_accept_direct_input = Some(true);
    let before = unsubscribe_count(&s, C);
    independent_turn(&mut s, C, "独立运行", "独立轮");
    assert_eq!(
        unsubscribe_count(&s, C),
        before,
        "看守期间不应退订独立运行结束的子线程"
    );

    let hold = STOP_GUARD_HOLD_MS.expect("看守有时限");
    s.advance(hold + TREE_VERIFY_MS);
    assert!(
        unsubscribe_count(&s, C) > before,
        "解除看守后应补排子线程退订"
    );
}

#[test]
fn 成员移出看守后_独立运行留下的订阅仍会退掉() {
    let mut s = confirmed_stop(false);
    s.m.relations
        .edges
        .get_mut(C)
        .expect("成员边存在")
        .can_accept_direct_input = Some(true);
    independent_turn(&mut s, C, "独立运行", "独立轮");
    let before = unsubscribe_count(&s, C);
    s.m.stop_guard_forget_thread(C, &mut Vec::new());
    s.apply(Event::Connected { conn: 7 });
    s.advance(3_000);
    assert!(!s.m.trees.aux.guards.is_empty(), "看守还没到期");
    assert_eq!(unsubscribe_count(&s, C), before + 1);
}

#[test]
fn 看守期内客户端恢复的线程_到期后不误退_断开后才退() {
    let mut s = confirmed_stop(false);
    s.client(2, "thread/resume", json!({"threadId": P}), None);
    let context = s
        .held
        .iter()
        .rev()
        .find(|c| c.method == "thread/resume" && c.client.is_some())
        .cloned()
        .expect("客户端恢复已转发，等待回包");
    s.apply(Event::Reply {
        context,
        result: Ok(json!({"thread": {"id": P}})),
    });
    assert!(s.m.records[P].subscribed);
    let hold = STOP_GUARD_HOLD_MS.expect("看守有时限");
    s.advance(hold + TREE_VERIFY_MS);
    assert!(s.m.trees.aux.guards.is_empty(), "看守已到期");
    s.advance(60_000);
    assert_eq!(unsubscribe_count(&s, P), 0, "客户端仍在用");
    s.apply(Event::Disconnected { conn: 2 });
    s.advance(60_000);
    assert_eq!(unsubscribe_count(&s, P), 1);
}

#[test]
fn 漏收完成通知时空闲核实补记观察完成且到期后可释放() {
    let mut s = confirmed_stop(false);
    s.never.insert(C.into());
    auto_turn(&mut s, C, LATE, Some(json!(T)));
    mark_external_turn(&mut s, C, LATE, "interrupted");
    let before = unsubscribe_count(&s, C);

    s.advance(TREE_VERIFY_MS);
    assert!(
        s.m.relations.aux.observed.get(C).is_some_and(|turns| turns
            .iter()
            .any(|observed| observed.turn == LATE && observed.started && observed.completed)),
        "空闲核实应补记该轮观察完成"
    );

    let hold = STOP_GUARD_HOLD_MS.expect("看守有时限");
    s.advance(hold + TREE_VERIFY_MS);
    assert!(
        unsubscribe_count(&s, C) > before,
        "补记完成后看守到期应能释放子线程"
    );
}

#[test]
fn 关闭时待核实补停按未确认落盘() {
    let mut s = confirmed_stop(false);
    s.hold.push(("turn/interrupt".into(), C.into()));
    auto_turn(&mut s, C, LATE, Some(json!(T)));
    let actions = s.apply(Event::Shutdown);
    let outcomes = late_write_outcomes(&actions, C, LATE);
    assert!(
        outcomes.contains(&LateTurnOutcome::Unconfirmed),
        "关闭落盘应写入未确认：{outcomes:?}"
    );
    let entry = late_entry(&s, C, LATE).expect("补停诊断存在");
    assert_eq!(entry.outcome, LateTurnOutcome::Unconfirmed);
    assert_eq!(entry.reason.as_deref(), Some("broker 关闭"));
    assert!(s.m.trees.aux.guards.is_empty(), "关闭后看守表应为空");
}

#[test]
fn 结算与解除撤销在途核实读取() {
    for path in ["轮结束", "看守解除"] {
        let mut s = confirmed_stop(false);
        s.never.insert(C.into());
        auto_turn(&mut s, C, LATE, Some(json!(T)));
        let read_id = begin_held_guard_verify_read(&mut s);
        let actions = if path == "轮结束" {
            s.turn_completed(C, LATE, "interrupted")
        } else {
            s.client(
                OWNER,
                "turn/start",
                json!({"threadId": P, "input": []}),
                Some("新运行"),
            )
        };
        assert!(
            status_read_canceled(&s, &actions, read_id),
            "{path}后应撤销在途核实读取 {read_id}"
        );
    }
}

#[test]
fn 同线程已结束轮被挤出记录后重放开始不补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        assert!(
            s.m.records
                .get(C)
                .is_some_and(|record| record.ended_turns.iter().any(|turn| turn == WAKE)),
            "共享={shared}：整树停止中被中断的子轮应已登记结束"
        );
        for index in 0..=ENDED_PER_THREAD {
            s.turn_completed(C, &format!("挤出轮{index}"), "completed");
        }
        assert!(
            s.m.records
                .get(C)
                .is_some_and(|record| !record.ended_turns.iter().any(|turn| turn == WAKE)),
            "共享={shared}：同线程容量淘汰应挤出原轮"
        );

        let actions = auto_turn(&mut s, C, WAKE, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, WAKE),
            "共享={shared}：已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, C, WAKE).is_none(),
            "共享={shared}：已结束轮重放不应新增补停诊断"
        );
    }
}

#[test]
fn 全局淘汰清空已结束轮后重放开始不补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        // `mark_ended` 是私有函数；直接清空是在模拟全局历史超限时清空最早线程整个 `ended_turns` 的淘汰路径。
        s.m.records
            .get_mut(C)
            .expect("成员线程记录存在")
            .ended_turns
            .clear();

        let actions = auto_turn(&mut s, C, WAKE, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, WAKE),
            "共享={shared}：已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, C, WAKE).is_none(),
            "共享={shared}：已结束轮重放不应新增补停诊断"
        );
    }
}

#[test]
fn 看守期间结束的轮被挤出后重放开始不补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        let turn = "看守中结束轮";
        s.turn_completed(C, turn, "completed");
        assert!(
            s.m.records
                .get(C)
                .is_some_and(|record| record.ended_turns.iter().any(|ended| ended == turn)),
            "共享={shared}：看守期间结束的轮应先登记"
        );
        s.m.records
            .get_mut(C)
            .expect("成员线程记录存在")
            .ended_turns
            .clear();

        let actions = auto_turn(&mut s, C, turn, Some(json!(T)));
        assert!(
            !interrupted(&actions, C, turn),
            "共享={shared}：看守期间已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, C, turn).is_none(),
            "共享={shared}：看守期间已结束轮重放不应新增补停诊断"
        );
    }
}

#[test]
fn 确认后发现的后代已结束轮被挤出后重放开始不补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        let descendant = "丁";
        let old_turn = "丁旧轮";
        s.turn_completed(descendant, old_turn, "completed");
        assert!(
            s.m.records
                .get(descendant)
                .is_some_and(|record| record.ended_turns.iter().any(|turn| turn == old_turn)),
            "共享={shared}：后代纳入前应已有已结束轮"
        );
        discover_descendant(&mut s, C, WAKE, descendant);

        let new_turn = "丁新轮";
        let first = auto_turn(&mut s, descendant, new_turn, Some(json!(T)));
        assert!(
            interrupted(&first, descendant, new_turn),
            "共享={shared}：新后代同根新轮应照常补停"
        );
        assert!(
            guard_thread_held(&s, descendant),
            "共享={shared}：新后代应纳入看守成员"
        );
        s.m.records
            .get_mut(descendant)
            .expect("后代线程记录存在")
            .ended_turns
            .clear();

        let replay = auto_turn(&mut s, descendant, old_turn, Some(json!(T)));
        assert!(
            !interrupted(&replay, descendant, old_turn),
            "共享={shared}：后代已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, descendant, old_turn).is_none(),
            "共享={shared}：后代已结束轮重放不应新增补停诊断"
        );
    }
}

#[test]
fn 整树停止期间已结束的同根子轮重复开始不再补停() {
    let mut s = confirmed_stop(false);
    assert!(
        s.m.records
            .get(C)
            .is_some_and(|record| record.ended_turns.iter().any(|turn| turn == WAKE)),
        "整树停止中被中断的子轮应已登记结束"
    );
    let actions = auto_turn(&mut s, C, WAKE, Some(json!(T)));
    assert!(
        !interrupted(&actions, C, WAKE),
        "已结束轮次的重复开始不应再次中断"
    );
    assert!(
        late_entry(&s, C, WAKE).is_none(),
        "已结束轮次的重复开始不应新增补停诊断"
    );
}

#[test]
fn 待核实补停在大量后续轮之后重放不重复中断() {
    let mut s = confirmed_stop(false);
    s.hold.push(("turn/interrupt".into(), C.into()));
    auto_turn(&mut s, C, LATE, Some(json!(T)));
    s.hold.clear();
    let key = (C.to_owned(), LATE.to_owned());
    let first_round =
        s.m.trees
            .aux
            .guards
            .values()
            .find_map(|guard| guard.pending.get(&key).copied())
            .expect("第一轮应待核实");

    for index in 0..300 {
        auto_turn(&mut s, C, &format!("后续轮{index}"), Some(json!(T)));
    }
    let replay = auto_turn(&mut s, C, LATE, Some(json!(T)));
    assert!(
        !interrupted(&replay, C, LATE),
        "待核实第一轮重放不应再次中断"
    );
    let current_round =
        s.m.trees
            .aux
            .guards
            .values()
            .find_map(|guard| guard.pending.get(&key).copied());
    assert_eq!(
        current_round,
        Some(first_round),
        "待核实第一轮的轮次号不应被覆盖"
    );

    let released = s.release("turn/interrupt", C);
    assert!(
        !released.iter().any(
            |a| matches!(a, Action::Debug(message) if message.contains("丢弃过期停后看守中断回包"))
        ),
        "原回包不应被当成过期丢弃"
    );
}

#[test]
fn 看守期间成员轮完成超过旧容量后已结束轮重放不补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        assert!(
            s.m.records
                .get(C)
                .is_some_and(|record| record.ended_turns.iter().any(|turn| turn == WAKE)),
            "共享={shared}：整树停止中被中断的子轮应已登记结束"
        );
        for index in 0..300 {
            s.turn_completed(C, &format!("满额轮{index}"), "completed");
        }
        assert!(
            s.m.records.get(C).is_some_and(|record| {
                !record.ended_turns.iter().any(|turn| turn == WAKE)
                    && !record.ended_turns.iter().any(|turn| turn == "满额轮0")
            }),
            "共享={shared}：线程级上限应挤出早期已结束轮"
        );

        let replay = auto_turn(&mut s, C, WAKE, Some(json!(T)));
        assert!(
            !interrupted(&replay, C, WAKE),
            "共享={shared}：确认时已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, C, WAKE).is_none(),
            "共享={shared}：确认时已结束轮重放不应新增补停诊断"
        );

        let first = "满额轮0";
        let replay = auto_turn(&mut s, C, first, Some(json!(T)));
        assert!(
            !interrupted(&replay, C, first),
            "共享={shared}：看守期间已结束轮重放不应再次中断"
        );
        assert!(
            late_entry(&s, C, first).is_none(),
            "共享={shared}：看守期间已结束轮重放不应新增补停诊断"
        );
    }
}

#[test]
fn 中断失败的补停在成员轮完成超过旧容量后仍能在原轮结束时改为已补停() {
    for shared in [false, true] {
        let mut s = confirmed_stop(shared);
        s.hold.push(("turn/interrupt".into(), C.into()));
        auto_turn(&mut s, C, LATE, Some(json!(T)));
        release_held_interrupt(
            &mut s,
            C,
            Err(json!({"code": -32000, "message": "服务器拒绝"})),
        );
        assert_eq!(
            late_entry(&s, C, LATE).map(|entry| entry.outcome),
            Some(LateTurnOutcome::Unconfirmed),
            "共享={shared}：中断失败应先记为未确认"
        );

        for index in 0..300 {
            s.turn_completed(C, &format!("满额轮{index}"), "completed");
        }
        assert_eq!(
            late_entry(&s, C, LATE).map(|entry| entry.outcome),
            Some(LateTurnOutcome::Unconfirmed),
            "共享={shared}：大量其他轮结束本身不应改判未确认补停"
        );

        s.turn_completed(C, LATE, "interrupted");
        assert_eq!(
            late_entry(&s, C, LATE).map(|entry| entry.outcome),
            Some(LateTurnOutcome::Stopped),
            "共享={shared}：原轮结束仍应改为已补停"
        );
    }
}

#[test]
fn 看守期间历史淘汰保留看守线程记录且到期后退订根线程() {
    let mut s = confirmed_stop(false);
    for thread in [P, C, "甲"] {
        if let Some(record) = s.m.records.get_mut(thread) {
            record.watchers.clear();
            record.pending_meta.clear();
            record.result_pending = false;
        }
    }
    for index in 0..MAX_HISTORY + 10 {
        s.m.record(&format!("历史{index}"));
    }
    s.notify(json!({"method": "noop", "params": {}}));
    assert!(s.m.records.contains_key(P), "历史淘汰应保留看守根线程记录");
    assert!(
        s.m.records.contains_key(C),
        "历史淘汰应保留看守成员线程记录"
    );
    // 淘汰压力已经验证过；解除看守后不再制造新一轮淘汰，只核对本次退订收尾。
    for index in 0..MAX_HISTORY + 10 {
        if let Some(record) = s.m.records.get_mut(&format!("历史{index}")) {
            record.watchers.push(u64::MAX);
        }
    }

    let before = unsubscribe_count(&s, P);
    let hold = STOP_GUARD_HOLD_MS.expect("看守有时限");
    let expiry = s.advance(hold + TREE_VERIFY_MS);
    assert!(
        unsubscribe_count(&s, P) > before,
        "看守到期后应能按保留记录退订根线程；记录 {:?}，动作 {expiry:?}",
        s.m.records
            .get(P)
            .map(|record| { (record.subscribed, record.goal_active, record.watchers.len(),) })
    );
}
