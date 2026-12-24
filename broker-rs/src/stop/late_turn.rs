//! 整树停止确认后的停后看守：只保留内存快照，补停同根自动开轮。
//!
//! 看守不授予新的清理权：每次补停仍按派生停止共用的越权排除核对独立认领、外部绑定与冲突；
//! 根线程开始新运行、线程被遗忘、看守到期或 broker 关闭时解除。
use super::tree::TREE_VERIFY_MS;
use crate::claim::status_read::{StatusCaller, StatusDone, StatusQuery, StatusResult};
use crate::claim::{Action, ClaimToken, Machine, Operation, RequestContext, TimerKey, TimerKind};
use crate::i18n::{tr, trf};
use crate::relations::{RelationKind, MAX_DEPTH};
use crate::runs::{LateTurnOutcome, LateTurnStop};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// 看守保留时长：确认后到期即解除看守、恢复普通退订；`None` 表示不设时限。调整时只改这一处。
pub const STOP_GUARD_HOLD_MS: Option<u64> = Some(600_000);
const MAX_STOP_GUARDS: usize = 64;
const MAX_GUARD_VERIFY_RETRIES: u8 = 2;
const MAX_INTERRUPT_ERROR_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopGuard {
    pub run: String,
    pub root_thread: String,
    pub runs: BTreeSet<String>,
    pub roots: BTreeSet<String>,
    pub threads: BTreeSet<String>,
    pub forgotten: BTreeSet<String>,
    /// 随看守存续、随看守释放；看守有时长上限且总数受 `MAX_STOP_GUARDS` 限制，不另设容量。
    pub handled: BTreeSet<(String, String)>,
    pub pending: BTreeMap<(String, String), u64>,
    pub verify_retries: BTreeMap<(String, String), u8>,
    pub reads: BTreeMap<(String, String), u64>,
    pub round: u64,
}

impl StopGuard {
    fn mark_handled(&mut self, thread: &str, turn: &str) {
        self.handled.insert((thread.to_owned(), turn.to_owned()));
    }
}

impl Machine {
    /// 确认整树停止后接管这份快照；同一根线程的新看守替换旧看守。
    pub(crate) fn stop_guard_arm(&mut self, tree_op: u64, actions: &mut Vec<Action>) {
        let Some(work) = self.trees.aux.work.get(&tree_op) else {
            return;
        };
        let roots: BTreeSet<String> = work
            .root_turns
            .values()
            .flat_map(|roots| roots.iter().cloned())
            .collect();
        if roots.is_empty() {
            return;
        }
        let root_thread = work.root_thread.clone();
        let mut threads = BTreeSet::from([root_thread.clone()]);
        threads.extend(self.tree_scope_members(tree_op).keys().cloned());
        let mut guard = StopGuard {
            run: self.trees.operations[&tree_op]
                .request
                .snapshot
                .identity
                .run_id
                .clone(),
            root_thread: root_thread.clone(),
            runs: work.runs.clone(),
            roots,
            threads,
            forgotten: BTreeSet::new(),
            handled: BTreeSet::new(),
            pending: BTreeMap::new(),
            verify_retries: BTreeMap::new(),
            reads: BTreeMap::new(),
            round: 0,
        };
        for thread in guard.threads.clone() {
            if let Some(record) = self.records.get(&thread) {
                for turn in &record.ended_turns {
                    guard.mark_handled(&thread, turn);
                }
            }
        }
        self.trees.aux.guards.insert(tree_op, guard);
        let replaced: Vec<u64> = self
            .trees
            .aux
            .guards
            .iter()
            .filter(|(id, guard)| **id != tree_op && guard.root_thread == root_thread)
            .map(|(id, _)| *id)
            .collect();
        for id in replaced {
            self.stop_guard_release(id, actions);
        }
        while self.trees.aux.guards.len() > MAX_STOP_GUARDS {
            let Some(oldest) = self.trees.aux.guards.keys().next().copied() else {
                break;
            };
            if oldest == tree_op {
                break;
            }
            self.stop_guard_release(oldest, actions);
        }
        if self.trees.aux.guards.contains_key(&tree_op) {
            if let Some(delay_ms) = STOP_GUARD_HOLD_MS {
                actions.push(Action::Schedule {
                    token: ClaimToken {
                        thread_id: root_thread,
                        claim_id: 0,
                    },
                    kind: TimerKind::StopGuardExpire { guard: tree_op },
                    delay_ms,
                });
            }
        }
    }

    pub(crate) fn stop_guard_holds(&self, thread: &str) -> bool {
        self.trees
            .aux
            .guards
            .values()
            .any(|guard| guard.threads.contains(thread) && self.stop_guard_thread_in(guard, thread))
    }

    fn stop_guard_member_has_forgotten_ancestor(&self, guard: &StopGuard, thread: &str) -> bool {
        let mut current = thread.to_owned();
        for _ in 0..=MAX_DEPTH {
            if current == guard.root_thread {
                return false;
            }
            let Some(edge) = self.thread_relation(&current) else {
                return false;
            };
            let parent = edge.parent_thread_id;
            if guard.forgotten.contains(&parent) {
                return true;
            }
            current = parent;
        }
        false
    }

    fn stop_guard_thread_in(&self, guard: &StopGuard, thread: &str) -> bool {
        if guard.forgotten.contains(thread) {
            return false;
        }
        if guard.threads.contains(thread) {
            return !self.stop_guard_member_has_forgotten_ancestor(guard, thread);
        }
        let mut current = thread.to_owned();
        for _ in 0..=MAX_DEPTH {
            if guard.forgotten.contains(&current) {
                return false;
            }
            let Some(edge) = self.thread_relation(&current) else {
                return false;
            };
            if edge.kind != RelationKind::Subagent {
                return false;
            }
            let parent = edge.parent_thread_id;
            if guard.forgotten.contains(&parent) {
                return false;
            }
            if guard.threads.contains(&parent) {
                return !self.stop_guard_member_has_forgotten_ancestor(guard, &parent);
            }
            current = parent;
        }
        false
    }

    /// 成员线程上的新轮只做补停判断；正常转发与运行观察不受影响。
    pub(crate) fn stop_guard_started(
        &mut self,
        thread: &str,
        params: &Option<Value>,
        actions: &mut Vec<Action>,
    ) {
        let Some(params) = params.as_ref() else {
            return;
        };
        let Some(turn) = params
            .get("turn")
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            return;
        };
        let Some(root) = params
            .get("turn")
            .and_then(|turn| turn.get("rootTurnId"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            return;
        };
        let Some(guard_id) = self.trees.aux.guards.iter().find_map(|(id, guard)| {
            (guard.roots.contains(root) && self.stop_guard_thread_in(guard, thread)).then_some(*id)
        }) else {
            return;
        };
        let key = (thread.to_owned(), turn.to_owned());
        if let Some(guard) = self.trees.aux.guards.get_mut(&guard_id) {
            let inserted = guard.threads.insert(thread.to_owned());
            if inserted {
                if let Some(record) = self.records.get(thread) {
                    for ended in &record.ended_turns {
                        guard.mark_handled(thread, ended);
                    }
                }
            }
            if guard.pending.contains_key(&key) || guard.handled.contains(&key) {
                return;
            }
        }
        if self
            .records
            .get(thread)
            .is_some_and(|record| record.ended_turns.iter().any(|ended| ended == turn))
        {
            if let Some(guard) = self.trees.aux.guards.get_mut(&guard_id) {
                guard.mark_handled(thread, turn);
            }
            return;
        }
        if self.tree_covers(thread) {
            return;
        }
        let runs = self.trees.aux.guards[&guard_id].runs.clone();
        if self.root_turn_blocked(thread, &runs) {
            if let Some(guard) = self.trees.aux.guards.get_mut(&guard_id) {
                guard.mark_handled(thread, turn);
            }
            actions.push(Action::Debug(format!(
                "停后看守跳过线程 {thread} 的轮 {turn}：存在独立认领、外部绑定或冲突"
            )));
            return;
        }
        let now = self.clock.now_ms;
        let (run, round) = {
            let guard = self
                .trees
                .aux
                .guards
                .get_mut(&guard_id)
                .expect("停后看守存在");
            guard.mark_handled(thread, turn);
            guard.round += 1;
            let round = guard.round;
            guard
                .pending
                .insert((thread.to_owned(), turn.to_owned()), round);
            (guard.run.clone(), round)
        };
        actions.push(Action::Request(RequestContext {
            resume_retried: false,
            stream_id: None,
            review_id: None,
            oversize: None,
            sent_conn_epoch: None,
            client: None,
            token: None,
            operation: Operation::StopGuard {
                guard: guard_id,
                thread: thread.to_owned(),
                turn: turn.to_owned(),
                round,
            },
            method: "turn/interrupt".into(),
            params: Some(json!({"threadId": thread, "turnId": turn})),
        }));
        actions.push(Action::Schedule {
            token: ClaimToken {
                thread_id: thread.to_owned(),
                claim_id: 0,
            },
            kind: TimerKind::StopGuardVerify {
                guard: guard_id,
                thread: thread.to_owned(),
                turn: turn.to_owned(),
                round,
            },
            delay_ms: TREE_VERIFY_MS,
        });
        let entry = LateTurnStop {
            thread_id: thread.to_owned(),
            turn_id: turn.to_owned(),
            root_turn_id: root.to_owned(),
            started_at: now,
            outcome: LateTurnOutcome::Stopping,
            reason: None,
            settled_at: None,
        };
        self.stop_diag_late_turn(&run, entry);
        self.stop_guard_log(
            &run,
            thread,
            turn,
            trf!("确认停止后线程 {thread} 又自动开了一轮 {turn}（根轮 {root}），已发出补停", "after the stop was confirmed, thread {thread} started another turn {turn} by itself (root turn {root}); a stop was sent"),
            actions,
        );
    }

    /// 轮结束是补停成立的唯一权威证据；已标未确认的也按结束改为已补停。
    pub(crate) fn stop_guard_completed(
        &mut self,
        thread: &str,
        turn: &str,
        actions: &mut Vec<Action>,
    ) {
        let key = (thread.to_owned(), turn.to_owned());
        let target = self.trees.aux.guards.iter().find_map(|(id, guard)| {
            if guard.pending.contains_key(&key) {
                return Some(*id);
            }
            if guard.handled.contains(&key)
                && self
                    .stop_guard_late_entry(guard, thread, turn)
                    .is_some_and(|entry| entry.outcome == LateTurnOutcome::Unconfirmed)
            {
                return Some(*id);
            }
            None
        });
        if let Some(guard) = target {
            self.stop_guard_settle(guard, thread, turn, LateTurnOutcome::Stopped, None, actions);
        }
        let member_guards: Vec<u64> = self
            .trees
            .aux
            .guards
            .iter()
            .filter_map(|(id, guard)| self.stop_guard_thread_in(guard, thread).then_some(*id))
            .collect();
        for guard_id in member_guards {
            if let Some(guard) = self.trees.aux.guards.get_mut(&guard_id) {
                guard.mark_handled(thread, turn);
            }
        }
    }

    fn stop_guard_late_entry(
        &self,
        guard: &StopGuard,
        thread: &str,
        turn: &str,
    ) -> Option<LateTurnStop> {
        self.runs
            .runs
            .get(&guard.run)?
            .stop_diagnostics
            .as_ref()?
            .late_turns
            .iter()
            .find(|entry| entry.thread_id == thread && entry.turn_id == turn)
            .cloned()
    }

    pub(crate) fn stop_guard_valid_pending(
        &self,
        guard: u64,
        thread: &str,
        turn: &str,
        round: u64,
    ) -> bool {
        self.trees.aux.guards.get(&guard).is_some_and(|guard| {
            guard.pending.get(&(thread.to_owned(), turn.to_owned())) == Some(&round)
        })
    }

    pub(crate) fn stop_guard_reply(
        &mut self,
        context: &RequestContext,
        result: Result<Value, Value>,
        actions: &mut Vec<Action>,
    ) {
        let Operation::StopGuard {
            guard,
            thread,
            turn,
            round,
        } = &context.operation
        else {
            return;
        };
        if !self.stop_guard_valid_pending(*guard, thread, turn, *round) {
            actions.push(Action::Debug("丢弃过期停后看守中断回包".into()));
            return;
        }
        if let Err(error) = result {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(tr("未知错误", "unknown error"));
            let message = super::diagnostics::issue_message(message)
                .chars()
                .take(MAX_INTERRUPT_ERROR_CHARS)
                .collect::<String>();
            self.stop_guard_settle(
                *guard,
                thread,
                turn,
                LateTurnOutcome::Unconfirmed,
                Some(trf!(
                    "中断失败：{message}",
                    "interrupting failed: {message}"
                )),
                actions,
            );
        }
    }

    pub(crate) fn stop_guard_verify_timer(
        &mut self,
        guard: u64,
        thread: String,
        turn: String,
        round: u64,
        actions: &mut Vec<Action>,
    ) {
        if !self.stop_guard_valid_pending(guard, &thread, &turn, round) {
            return;
        }
        let read_id = self.begin_status_read(
            &thread,
            None,
            StatusQuery::Activity,
            StatusCaller::StopGuardVerify {
                guard,
                thread: thread.clone(),
                turn: turn.clone(),
                round,
            },
            actions,
        );
        if let Some(state) = self.trees.aux.guards.get_mut(&guard) {
            if state.pending.get(&(thread.clone(), turn.clone())) == Some(&round) {
                state.reads.insert((thread, turn), read_id);
            }
        }
    }

    pub(crate) fn stop_guard_verify_done(&mut self, done: StatusDone, actions: &mut Vec<Action>) {
        let StatusCaller::StopGuardVerify {
            guard,
            thread,
            turn,
            round,
        } = done.caller
        else {
            return;
        };
        let key = (thread.clone(), turn.clone());
        if let Some(state) = self.trees.aux.guards.get_mut(&guard) {
            if state.reads.get(&key) == Some(&done.read_id) {
                state.reads.remove(&key);
            }
        }
        if !self.stop_guard_valid_pending(guard, &thread, &turn, round) {
            return;
        }
        match done.result {
            StatusResult::Idle => {
                let incomplete = self
                    .relations
                    .aux
                    .observed
                    .get(&thread)
                    .is_some_and(|turns| {
                        turns.iter().any(|observed| {
                            observed.turn == turn && observed.started && !observed.completed
                        })
                    });
                if incomplete {
                    self.observe_turn(&thread, &turn, false, true, actions);
                }
                self.stop_guard_settle(
                    guard,
                    &thread,
                    &turn,
                    LateTurnOutcome::Stopped,
                    None,
                    actions,
                );
            }
            StatusResult::Active(active) if active.iter().any(|id| id == &turn) => self
                .stop_guard_settle(
                    guard,
                    &thread,
                    &turn,
                    LateTurnOutcome::Unconfirmed,
                    Some(
                        tr(
                            "15 秒后本轮仍在进行",
                            "the turn was still in progress after 15 seconds",
                        )
                        .into(),
                    ),
                    actions,
                ),
            StatusResult::Active(_) => {
                let retries = self
                    .trees
                    .aux
                    .guards
                    .get(&guard)
                    .and_then(|state| state.verify_retries.get(&key).copied())
                    .unwrap_or(0);
                if retries >= MAX_GUARD_VERIFY_RETRIES {
                    self.stop_guard_settle(
                        guard,
                        &thread,
                        &turn,
                        LateTurnOutcome::Unconfirmed,
                        Some(tr("线程仍在活动，未能核实本轮已结束", "the thread is still active; the end of this turn could not be verified").into()),
                        actions,
                    );
                } else {
                    if let Some(state) = self.trees.aux.guards.get_mut(&guard) {
                        state.verify_retries.insert(key, retries + 1);
                    }
                    actions.push(Action::Schedule {
                        token: ClaimToken {
                            thread_id: thread.clone(),
                            claim_id: 0,
                        },
                        kind: TimerKind::StopGuardVerify {
                            guard,
                            thread,
                            turn,
                            round,
                        },
                        delay_ms: TREE_VERIFY_MS,
                    });
                }
            }
            StatusResult::Unknown(reason) => self.stop_guard_settle(
                guard,
                &thread,
                &turn,
                LateTurnOutcome::Unconfirmed,
                Some(trf!(
                    "核实失败：{reason:?}",
                    "verification failed: {reason:?}"
                )),
                actions,
            ),
            _ => self.stop_guard_settle(
                guard,
                &thread,
                &turn,
                LateTurnOutcome::Unconfirmed,
                Some(
                    tr(
                        "核实失败：结果不适用",
                        "verification failed: the result does not apply",
                    )
                    .into(),
                ),
                actions,
            ),
        }
    }

    fn stop_guard_settle(
        &mut self,
        guard: u64,
        thread: &str,
        turn: &str,
        outcome: LateTurnOutcome,
        reason: Option<String>,
        actions: &mut Vec<Action>,
    ) {
        actions.push(Action::Unschedule {
            key: TimerKey::StopGuardVerify {
                guard,
                thread: thread.to_owned(),
                turn: turn.to_owned(),
            },
        });
        let key = (thread.to_owned(), turn.to_owned());
        let Some((run, read_id)) = self.trees.aux.guards.get_mut(&guard).map(|guard| {
            guard.pending.remove(&key);
            guard.verify_retries.remove(&key);
            let read_id = guard.reads.remove(&key);
            (guard.run.clone(), read_id)
        }) else {
            return;
        };
        if let Some(read_id) = read_id {
            self.cancel_status_read(read_id, actions);
        }
        let now = self.clock.now_ms;
        if let Some(mut entry) = self
            .runs
            .runs
            .get(&run)
            .and_then(|record| record.stop_diagnostics.as_ref())
            .and_then(|diagnostics| {
                diagnostics
                    .late_turns
                    .iter()
                    .find(|entry| entry.thread_id == thread && entry.turn_id == turn)
                    .cloned()
            })
        {
            entry.outcome = outcome;
            entry.reason = reason.clone();
            entry.settled_at = Some(now);
            self.stop_diag_late_turn(&run, entry);
        }
        let text = match outcome {
            LateTurnOutcome::Stopped => {
                trf!("确认停止后线程 {thread} 又自动开了一轮 {turn}，已补停", "after the stop was confirmed, thread {thread} started another turn {turn} by itself; it was stopped as well")
            }
            LateTurnOutcome::Unconfirmed => trf!(
                "确认停止后线程 {thread} 又自动开了一轮 {turn}，补停未确认（{}）", "after the stop was confirmed, thread {thread} started another turn {turn} by itself; it is not confirmed as stopped ({})",
                reason.as_deref().unwrap_or(tr("原因未知", "reason unknown"))
            ),
            LateTurnOutcome::Stopping => return,
        };
        self.stop_guard_log(&run, thread, turn, text, actions);
    }

    fn stop_guard_log(
        &mut self,
        run: &str,
        thread: &str,
        turn: &str,
        text: String,
        actions: &mut Vec<Action>,
    ) {
        self.runs.log_owned(
            run,
            thread,
            Some(turn),
            None,
            self.clock.now_ms,
            "lateTurnStop",
            &text,
            false,
            actions,
        );
    }

    /// 解除看守：待核实的补停按未确认收尾，随后恢复普通空闲退订判断。
    pub(crate) fn stop_guard_release(&mut self, guard: u64, actions: &mut Vec<Action>) {
        let pending: Vec<(String, String)> = self
            .trees
            .aux
            .guards
            .get(&guard)
            .map(|guard| guard.pending.keys().cloned().collect())
            .unwrap_or_default();
        for (thread, turn) in pending {
            self.stop_guard_settle(
                guard,
                &thread,
                &turn,
                LateTurnOutcome::Unconfirmed,
                Some(tr("看守已解除", "the watch was lifted").into()),
                actions,
            );
        }
        if self.trees.aux.guards.remove(&guard).is_none() {
            return;
        }
        actions.push(Action::Unschedule {
            key: TimerKey::StopGuardExpire(guard),
        });
        self.release_idle_children(None, actions);
    }

    pub(crate) fn stop_guard_run_opened(&mut self, thread: &str, actions: &mut Vec<Action>) {
        let guards: Vec<u64> = self
            .trees
            .aux
            .guards
            .iter()
            .filter(|(_, guard)| guard.root_thread == thread)
            .map(|(id, _)| *id)
            .collect();
        for guard in guards {
            self.stop_guard_release(guard, actions);
        }
    }

    pub(crate) fn stop_guard_shutdown(&mut self, actions: &mut Vec<Action>) {
        let guards: Vec<u64> = self.trees.aux.guards.keys().copied().collect();
        for guard in guards {
            let pending: Vec<(String, String)> = self
                .trees
                .aux
                .guards
                .get(&guard)
                .map(|state| state.pending.keys().cloned().collect())
                .unwrap_or_default();
            for (thread, turn) in pending {
                self.stop_guard_settle(
                    guard,
                    &thread,
                    &turn,
                    LateTurnOutcome::Unconfirmed,
                    Some(tr("broker 关闭", "the broker shut down").into()),
                    actions,
                );
            }
        }
        self.trees.aux.guards.clear();
    }

    pub(crate) fn stop_guard_forget_thread(&mut self, thread: &str, actions: &mut Vec<Action>) {
        let release: Vec<u64> = self
            .trees
            .aux
            .guards
            .iter()
            .filter(|(_, guard)| guard.root_thread == thread)
            .map(|(id, _)| *id)
            .collect();
        for guard in release {
            self.stop_guard_release(guard, actions);
        }
        let guards: Vec<u64> = self.trees.aux.guards.keys().copied().collect();
        for guard_id in guards {
            let pending: Vec<(String, String)> = self
                .trees
                .aux
                .guards
                .get(&guard_id)
                .map(|guard| {
                    guard
                        .pending
                        .keys()
                        .filter(|(pending_thread, _)| pending_thread == thread)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for (_, turn) in pending {
                self.stop_guard_settle(
                    guard_id,
                    thread,
                    &turn,
                    LateTurnOutcome::Unconfirmed,
                    Some(tr("线程已遗忘", "the thread was forgotten").into()),
                    actions,
                );
            }
            if let Some(guard) = self.trees.aux.guards.get_mut(&guard_id) {
                guard.threads.remove(thread);
                guard.forgotten.insert(thread.to_owned());
            }
        }
    }
}
