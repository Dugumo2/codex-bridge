//! 收敛活动账本与保守事实快照。授权过期不等于派生工作已结束。
use super::*;
use crate::i18n::{tr, trf};
use crate::subagent_join::*;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

/// 一条提示最多记住 8 个来源；槽满后整条记录只再给一次溢出序号。
pub(crate) const SNAPSHOT_HINT_SOURCE_SLOTS: usize = 8;
pub(crate) const UNCONFIRMED_LIMIT: usize = 1024;
pub(crate) const UNCONFIRMED_LOG_LIMIT: usize = 32;
/// 每个运行最多记的疑似缺口轮数；满了直接置不完整。
pub(crate) const SUSPECT_GAP_LIMIT: usize = 1024;

/// 父快照要求回读核实的提示。序号只表示核实先后顺序，不代表这一轮已结束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotHint {
    pub conn_epoch: u64,
    pub verify_seq: u64,
    pub terminal_seq: u64,
    pub answer_seq: u64,
    pub sources: Vec<u64>,
    pub overflow_used: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConvergenceLedger {
    pub work_epoch: u64,
    pub covered_epoch: Option<u64>,
    pub activities: Vec<ActivityFact>,
    pub results: Vec<ResultRef>,
    pub pending: BTreeSet<EvidenceKey>,
    /// 占位的操作原因独立于可回收的操作缓存；缓存缺失不构成完成证据。
    pub placeholder_operations: BTreeMap<String, BTreeSet<EvidenceKey>>,
    pub seen_operations: BTreeSet<EvidenceKey>,
    pub next_seq: BTreeMap<String, u64>,
    pub result_versions: BTreeMap<(String, u64), u64>,
    pub overflow: bool,
    /// 「身份失记」操作的结算期限（登记时的证据期限）：期限内仍计入 pending，
    /// 到期移出并清占位，不等收敛总期限。覆盖登记时已未证明的失记跟进，
    /// 以及预读缓存丢下调用、等到期判未证明的跟进；其他来源的 Unproven
    /// （证据到期、定案不是自己的）不进这张表。
    pub unproven_deadlines: BTreeMap<EvidenceKey, u64>,
    /// (子线程, 轮号) → 待回读核实的父快照提示；每个成员线程至多一条。
    pub snapshot_hints: BTreeMap<(String, String), SnapshotHint>,
    pub snapshot_hint_seq: u64,
    /// 入册后实时开始、已结束且尚无归属的轮；只统计和披露，不进入活动账本。
    pub unconfirmed: BTreeMap<UnconfirmedKey, UnconfirmedTurn>,
    /// 表满、疑似缺口表满或回收定稿时仍有未着落的疑似缺口后只增不减；不估算漏掉的条数。
    pub unconfirmed_incomplete: bool,
    /// 仅由容量拒收置上：本运行之后不再登记新行，腾位也不补录；证据丢失不使用它。
    pub unconfirmed_rejected: bool,
    /// 本运行已承诺单独写出的覆盖日志行数；即使原轮后来升级也不回收名额。
    pub unconfirmed_log_lines: usize,
    /// 超出单独日志上限后只累计、回收时汇总结算的条数。
    pub unconfirmed_unlogged: u64,
    /// 开轮证据可能丢失的 (线程, 轮)；之后绑定到本运行或登记进覆盖表即撤销，定稿时仍未着落才算不完整。
    pub suspect_gaps: BTreeSet<UnconfirmedKey>,
    /// 首次确定不完整的原因，随 `unconfirmed_incomplete` 一起只增不减。
    pub incomplete_reason: Option<crate::subagent_join::IncompleteReason>,
}

impl ConvergenceLedger {
    pub(crate) fn mark_incomplete(&mut self, reason: crate::subagent_join::IncompleteReason) {
        self.unconfirmed_incomplete = true;
        self.incomplete_reason.get_or_insert(reason);
    }

    pub(crate) fn unconfirmed_snapshot(
        &self,
        run: &str,
        bindings: &BTreeMap<(String, String), ActivityBinding>,
    ) -> UnconfirmedCoverage {
        UnconfirmedCoverage {
            rows: self
                .unconfirmed
                .iter()
                .map(|(key, row)| (key.clone(), row.factual()))
                .collect(),
            incomplete: self.unconfirmed_incomplete || self.has_open_gap(run, bindings),
        }
    }

    /// 疑似缺口已有着落：绑定到本运行，或已登记进覆盖表。
    pub(crate) fn gap_resolved(
        &self,
        run: &str,
        bindings: &BTreeMap<(String, String), ActivityBinding>,
        key: &UnconfirmedKey,
    ) -> bool {
        self.unconfirmed.contains_key(key)
            || bindings
                .get(key)
                .is_some_and(|b| b.run_id == run && b.status == BindingStatus::Bound)
    }

    fn has_open_gap(
        &self,
        run: &str,
        bindings: &BTreeMap<(String, String), ActivityBinding>,
    ) -> bool {
        self.suspect_gaps
            .iter()
            .any(|key| !self.gap_resolved(run, bindings, key))
    }

    fn note_suspect_gap(&mut self, key: UnconfirmedKey) {
        if self.suspect_gaps.contains(&key) {
            return;
        }
        if self.suspect_gaps.len() >= SUSPECT_GAP_LIMIT {
            self.mark_incomplete(crate::subagent_join::IncompleteReason::SuspectGapsFull);
            return;
        }
        self.suspect_gaps.insert(key);
    }

    /// 运行回收时定稿：仍未着落的疑似缺口置不完整，表随之清空。
    pub(crate) fn finalize_suspect_gaps(
        &mut self,
        run: &str,
        bindings: &BTreeMap<(String, String), ActivityBinding>,
    ) {
        if self.has_open_gap(run, bindings) {
            self.mark_incomplete(crate::subagent_join::IncompleteReason::UnresolvedGaps);
        }
        self.suspect_gaps.clear();
    }

    pub(crate) fn queue_unconfirmed_log(&mut self, key: &UnconfirmedKey) {
        let Some(row) = self.unconfirmed.get_mut(key) else {
            return;
        };
        if row.logged || row.log_pending {
            return;
        }
        if self.unconfirmed_log_lines < UNCONFIRMED_LOG_LIMIT {
            self.unconfirmed_log_lines += 1;
            row.log_pending = true;
        } else {
            self.unconfirmed_unlogged = self.unconfirmed_unlogged.saturating_add(1);
            row.logged = true;
        }
    }

    fn register_unconfirmed(
        &mut self,
        key: UnconfirmedKey,
        parent: String,
        status: ActivityResultStatus,
        log_now: bool,
    ) -> bool {
        if self.unconfirmed.contains_key(&key) || self.unconfirmed_rejected {
            return false;
        }
        if self.unconfirmed.len() >= UNCONFIRMED_LIMIT {
            self.mark_incomplete(crate::subagent_join::IncompleteReason::CoverageFull);
            self.unconfirmed_rejected = true;
            return false;
        }
        self.unconfirmed
            .insert(key.clone(), UnconfirmedTurn::new(parent, status));
        if log_now {
            self.queue_unconfirmed_log(&key);
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityObservation {
    pub activity: MemberActivity,
    pub result: Option<ActivityResultStatus>,
    pub conn_epoch: u64,
}

pub(crate) fn normalize_activity(
    status: &str,
    closed_verified: bool,
) -> (MemberActivity, Option<ActivityResultStatus>) {
    use ActivityResultStatus as R;
    use MemberActivity as A;
    match status {
        "completed" => (A::Settled, Some(R::Completed)),
        "failed" | "errored" => (A::Settled, Some(R::Failed)),
        "interrupted" => (A::Settled, Some(R::Interrupted)),
        "shutdown" if closed_verified => (A::Settled, Some(R::Shutdown)),
        "pendingInit" => (A::Starting, None),
        "running" | "inProgress" => (A::Running, None),
        _ => (A::Unknown, None),
    }
}

impl Machine {
    pub(crate) fn convergence_observe_goal(
        &mut self,
        thread: &str,
        active: bool,
        actions: &mut Vec<Action>,
    ) {
        self.convergences
            .goals
            .insert(thread.into(), (self.relations.conn_epoch, active));
        if !self.convergence_enabled() {
            return;
        }
        let runs: Vec<_> = self
            .relations
            .contexts
            .iter()
            .filter(|(run, _)| self.run_tracks_thread(run, thread))
            .map(|(run, _)| run.clone())
            .collect();
        for run in runs {
            self.refresh_member(&run, thread, MemberChange::Goal, actions);
            self.convergence_sync_facts(&run);
            self.convergence_drive(&run, actions);
        }
    }

    pub(crate) fn convergence_observation_gap(&mut self, thread: &str, actions: &mut Vec<Action>) {
        if !self.convergence_enabled() {
            return;
        }
        self.convergences
            .observations
            .retain(|(t, _), _| t != thread);
        self.convergences.goals.remove(thread);
        self.relations.aux.candidate_observations.remove(thread);
        self.convergences.capabilities.remove(thread);
        let runs: Vec<_> = self
            .relations
            .contexts
            .iter()
            .filter(|(run, c)| {
                self.run_tracks_thread(run, thread) || c.identity.execution_thread_id == thread
            })
            .map(|(r, _)| r.clone())
            .collect();
        for run in runs {
            if let Some(ledger) = self.convergences.ledgers.get_mut(&run) {
                ledger.covered_epoch = None;
            }
            if self.run_tracks_thread(&run, thread) {
                self.refresh_member(&run, thread, MemberChange::Activity, actions);
            }
            self.convergence_sync_facts(&run);
            self.touch_context(&run, MemberChange::Activity, actions);
        }
    }

    pub(crate) fn convergence_agent_states(
        &mut self,
        parent: &str,
        parent_turn: &str,
        item: &serde_json::Value,
        item_completed: bool,
        actions: &mut Vec<Action>,
    ) {
        if !self.convergence_enabled() {
            return;
        }
        let super::facts::ParentRun::Own { run, .. } = self.parent_run(parent, parent_turn) else {
            return;
        };
        // v2 没有 agentsStates；subAgentActivity 的 completed 只表示父快照看到子代理完成，
        // 与 v1 一样只登记核实提示，不直接结束子轮。
        let mut fallback_states = serde_json::Map::new();
        let states = if let Some(states) = item
            .get("agentsStates")
            .and_then(serde_json::Value::as_object)
        {
            states
        } else {
            let Some(agent_thread) = item
                .get("agentThreadId")
                .and_then(serde_json::Value::as_str)
                .filter(|thread| !thread.is_empty())
            else {
                return;
            };
            if item.get("type").and_then(serde_json::Value::as_str) != Some("subAgentActivity")
                || item.get("kind").and_then(serde_json::Value::as_str) != Some("completed")
                || !item_completed
            {
                return;
            }
            fallback_states.insert(
                agent_thread.into(),
                serde_json::json!({"status":"completed"}),
            );
            &fallback_states
        };
        for (thread, state) in states {
            if !self
                .manage_context(&run)
                .is_some_and(|c| c.members.contains_key(thread))
            {
                continue;
            }
            let Some(status) = state.get("status").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let closed = status == "shutdown"
                && item.get("tool").and_then(serde_json::Value::as_str) == Some("closeAgent")
                && item.get("status").and_then(serde_json::Value::as_str) == Some("completed");
            let active_turn = self.unique_active_bound_turn(thread);
            let closed_turn = closed
                .then(|| {
                    self.relations
                        .aux
                        .observed
                        .get(thread)?
                        .back()
                        .map(|o| o.turn.clone())
                })
                .flatten()
                .filter(|turn| {
                    self.relations
                        .bindings
                        .get(&(thread.clone(), turn.clone()))
                        .is_some_and(|b| b.run_id == run && b.status == BindingStatus::Bound)
                });
            if closed {
                if let Some(turn) = active_turn.or(closed_turn) {
                    self.convergence_observe_activity(thread, &turn, status, true);
                    self.observe_turn(thread, &turn, true, true, actions);
                    self.convergences.closed_threads.insert(thread.clone());
                    self.convergence_observe_goal(thread, false, actions);
                } else if matches!(status, "notFound" | "notLoaded" | "shutdown") {
                    self.convergence_observation_gap(thread, actions);
                }
            } else if let Some(turn) = active_turn {
                let registered = self.register_snapshot_hint(
                    &run,
                    thread,
                    &turn,
                    status,
                    parent,
                    parent_turn,
                    item,
                    item_completed,
                );
                if registered {
                    if let Some(progress) = self.convergences.progress.get_mut(&run) {
                        progress.retry_at = None;
                    }
                    self.convergence_drive(&run, actions);
                }
                if !registered {
                    if status == "notLoaded" {
                        self.invalidate_rollout_reads(Some(thread));
                    }
                    continue;
                }
            } else if status == "pendingInit" {
                self.convergence_observe_activity(thread, "", status, false);
            } else if matches!(status, "notFound" | "notLoaded" | "shutdown") {
                self.convergence_observation_gap(thread, actions);
            }
            if status == "notLoaded" || closed {
                self.invalidate_rollout_reads(Some(thread));
            }
            self.convergence_sync_facts(&run);
            self.touch_context(&run, MemberChange::Activity, actions);
        }
    }

    /// 登记父快照的核实提示；只有新来源分配序号，重放与槽满后的噪声都不推进。
    #[allow(clippy::too_many_arguments)]
    fn register_snapshot_hint(
        &mut self,
        run: &str,
        thread: &str,
        turn: &str,
        status: &str,
        parent: &str,
        parent_turn: &str,
        item: &serde_json::Value,
        item_completed: bool,
    ) -> bool {
        let terminal = matches!(status, "completed" | "failed" | "errored" | "interrupted");
        let needs_verify = terminal
            || matches!(
                status,
                "pendingInit" | "shutdown" | "notFound" | "notLoaded"
            );
        if !needs_verify {
            return false;
        }
        let item_id = item
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (parent, parent_turn, item_id, item_completed).hash(&mut hash);
        let source = hash.finish();
        let ledger = self.convergences.ledgers.entry(run.into()).or_default();
        let stale_keys: Vec<_> = ledger
            .snapshot_hints
            .keys()
            .filter(|(hint_thread, hint_turn)| hint_thread == thread && hint_turn != turn)
            .cloned()
            .collect();
        for key in stale_keys {
            ledger.snapshot_hints.remove(&key);
        }
        let key = (thread.into(), turn.into());
        if !ledger.snapshot_hints.contains_key(&key) {
            ledger.snapshot_hints.insert(
                key.clone(),
                SnapshotHint {
                    conn_epoch: self.relations.conn_epoch,
                    verify_seq: 0,
                    terminal_seq: 0,
                    answer_seq: 0,
                    sources: vec![],
                    overflow_used: false,
                },
            );
        }
        let epoch = self.relations.conn_epoch;
        let record = ledger.snapshot_hints.get_mut(&key).expect("提示记录存在");
        if record.conn_epoch != epoch {
            *record = SnapshotHint {
                conn_epoch: epoch,
                verify_seq: 0,
                terminal_seq: 0,
                answer_seq: 0,
                sources: vec![],
                overflow_used: false,
            };
        }
        if record.sources.contains(&source) {
            return false;
        }
        if record.sources.len() < SNAPSHOT_HINT_SOURCE_SLOTS {
            record.sources.push(source);
        } else if !record.overflow_used {
            // 槽满后来源身份不可分辨；整条记录存续期间只补记一次，之后不再推进。
            record.overflow_used = true;
        } else {
            return false;
        }
        ledger.snapshot_hint_seq = ledger
            .snapshot_hint_seq
            .checked_add(1)
            .expect("快照提示序号耗尽");
        let seq = ledger.snapshot_hint_seq;
        let record = ledger.snapshot_hints.get_mut(&key).expect("提示记录存在");
        record.verify_seq = seq;
        if terminal {
            record.terminal_seq = seq;
        }
        true
    }

    /// 提示只在它指向的唯一活动绑定轮存续期间有效。
    fn prune_snapshot_hints(&mut self) {
        let conn_epoch = self.relations.conn_epoch;
        let stale: Vec<(String, String, String)> = self
            .convergences
            .ledgers
            .iter()
            .flat_map(|(run, ledger)| {
                ledger
                    .snapshot_hints
                    .iter()
                    .map(move |((thread, turn), hint)| {
                        (run.clone(), thread.clone(), turn.clone(), hint.conn_epoch)
                    })
            })
            .filter(|(run, thread, turn, hint_epoch)| {
                *hint_epoch != conn_epoch
                    || self.unique_active_bound_turn(thread).as_deref() != Some(turn.as_str())
                    || !self
                        .relations
                        .bindings
                        .get(&(thread.clone(), turn.clone()))
                        .is_some_and(|b| b.run_id == *run && b.status == BindingStatus::Bound)
            })
            .map(|(run, thread, turn, _)| (run, thread, turn))
            .collect();
        for (run, thread, turn) in stale {
            if let Some(ledger) = self.convergences.ledgers.get_mut(&run) {
                ledger.snapshot_hints.remove(&(thread, turn));
            }
        }
    }

    /// 「要不要再读一次」与门槛查询共用序号比较；终态提示只看 terminal。
    pub(crate) fn snapshot_hint_needs_verify(&self, run: &str) -> bool {
        self.convergences.ledgers.get(run).is_some_and(|ledger| {
            ledger
                .snapshot_hints
                .values()
                .any(|hint| hint.verify_seq > hint.answer_seq)
        })
    }

    #[allow(dead_code)] // 供 sendInput 门槛使用，这里先固定查询语义。
    pub(crate) fn snapshot_terminal_hint_open(&self, run: &str, thread: &str, turn: &str) -> bool {
        self.convergences
            .ledgers
            .get(run)
            .and_then(|ledger| ledger.snapshot_hints.get(&(thread.into(), turn.into())))
            .is_some_and(|hint| {
                hint.conn_epoch == self.relations.conn_epoch && hint.terminal_seq > hint.answer_seq
            })
    }

    /// 用完整发现批次答复提示。返回（有批后新提示，有批内提示未核实）。
    pub(crate) fn convergence_answer_snapshot_hints(
        &mut self,
        run: &str,
        verified_threads: &BTreeMap<String, Vec<(String, String)>>,
        batch_upper: u64,
    ) -> (bool, bool) {
        self.prune_snapshot_hints();
        let Some(ledger) = self.convergences.ledgers.get_mut(run) else {
            return (false, false);
        };
        let keys: Vec<_> = ledger.snapshot_hints.keys().cloned().collect();
        for key in keys {
            let (thread, turn) = key.clone();
            let Some(status) = verified_threads
                .get(&thread)
                .and_then(|turns| turns.iter().find(|(id, _)| id == &turn))
                .map(|(_, status)| status)
            else {
                continue;
            };
            if matches!(
                status.as_str(),
                "completed" | "failed" | "interrupted" | "errored"
            ) {
                ledger.snapshot_hints.remove(&key);
                continue;
            }
            if status != "inProgress" {
                continue;
            }
            if let Some(hint) = ledger.snapshot_hints.get_mut(&key) {
                if hint.verify_seq <= batch_upper {
                    hint.answer_seq = hint.answer_seq.max(batch_upper);
                }
            }
        }
        let mut newer = false;
        let mut unverified = false;
        for hint in ledger.snapshot_hints.values() {
            if hint.verify_seq > hint.answer_seq {
                if hint.verify_seq > batch_upper {
                    newer = true;
                } else {
                    unverified = true;
                }
            }
        }
        (newer, unverified)
    }

    /// 仅保存观察；归属仍由 binding 与管理上下文独立证明。
    pub(crate) fn convergence_observe_activity(
        &mut self,
        thread: &str,
        turn: &str,
        status: &str,
        closed_verified: bool,
    ) {
        let key = (thread.to_owned(), turn.to_owned());
        if self.convergences.observations.len() >= 4096
            && !self.convergences.observations.contains_key(&key)
        {
            for ledger in self.convergences.ledgers.values_mut() {
                ledger.overflow = true;
            }
            return;
        }
        let (activity, result) = normalize_activity(status, closed_verified);
        if activity == MemberActivity::Running {
            self.convergences.closed_threads.remove(thread);
        }
        if result.is_some()
            && self
                .convergences
                .observations
                .get(&key)
                .is_some_and(|o| o.result == Some(ActivityResultStatus::Shutdown))
        {
            return;
        }
        // 同一轮已结束后迟到 started 不允许回退；复用线程使用新的 turnId。
        if result.is_none()
            && activity == MemberActivity::Running
            && self
                .convergences
                .observations
                .get(&key)
                .is_some_and(|o| o.result.is_some())
        {
            return;
        }
        self.convergences.observations.insert(
            key,
            ActivityObservation {
                activity,
                result,
                conn_epoch: self.relations.conn_epoch,
            },
        );
    }

    /// 成员线程某一轮的开轮证据可能丢失：只记疑似缺口，已有着落的轮不记，不估算漏数。
    /// 给出实时开轮序号时只算成员入册之后开始的轮，和登记条件一致。
    pub(crate) fn convergence_evidence_lost(
        &mut self,
        thread: &str,
        turn: &str,
        started_seq: Option<u64>,
    ) {
        if !self.convergence_enabled() {
            return;
        }
        let runs: Vec<String> = self
            .relations
            .contexts
            .iter()
            .filter(|(_, context)| {
                context.members.get(thread).is_some_and(|member| {
                    member.kind == crate::relations::RelationKind::Subagent
                        && started_seq.is_none_or(|seq| seq > member.joined_seq)
                })
            })
            .map(|(run, _)| run.clone())
            .collect();
        let key = (thread.to_owned(), turn.to_owned());
        for run in runs {
            let ledger = self.convergences.ledgers.entry(run.clone()).or_default();
            if !ledger.gap_resolved(&run, &self.relations.bindings, &key) {
                ledger.note_suspect_gap(key.clone());
            }
        }
    }

    /// 连接换代后，旧代实时开轮仍未结束的成员线程存在已知证据缺口。
    /// 换代本身在 core 外层发生，这里按账本观察结果集中识别，不依赖私有调用点。
    pub(crate) fn convergence_detect_epoch_evidence_loss(&mut self) {
        if !self.convergence_enabled() {
            return;
        }
        let current = self.relations.conn_epoch;
        let lost: Vec<(String, String, u64)> = self
            .relations
            .aux
            .live_turn_starts
            .iter()
            .filter(|((thread, turn), (epoch, _))| {
                *epoch != current
                    && self
                        .relations
                        .aux
                        .observed
                        .get(thread)
                        .and_then(|turns| turns.iter().find(|o| &o.turn == turn))
                        .is_some_and(|o| !o.completed)
            })
            .map(|((thread, turn), (_, seq))| (thread.clone(), turn.clone(), *seq))
            .collect();
        for (thread, turn, seq) in lost {
            self.convergence_evidence_lost(&thread, &turn, Some(seq));
        }
    }

    /// 投递后新登记的覆盖行在 step 内落日志；`logged` 与限额在登记或投递差集时已经结算。
    pub(crate) fn flush_unconfirmed_logs(&mut self, run: &str, actions: &mut Vec<Action>) {
        let keys: Vec<UnconfirmedKey> = self
            .convergences
            .ledgers
            .get(run)
            .map(|ledger| {
                ledger
                    .unconfirmed
                    .iter()
                    .filter(|(_, row)| row.log_pending)
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .unwrap_or_default();
        for key in keys {
            let Some((parent, status)) = self
                .convergences
                .ledgers
                .get_mut(run)
                .and_then(|ledger| ledger.unconfirmed.get_mut(&key))
                .map(|row| {
                    row.log_pending = false;
                    row.logged = true;
                    (row.parent.clone(), row.result_status)
                })
            else {
                continue;
            };
            let _ = status;
            self.runs.log_source(
                run,
                &key.0,
                Some(&parent),
                "subagent",
                Some(&key.1),
                None,
                self.clock.now_ms,
                "attributionUnconfirmed",
                tr(
                    "汇总后出现、未计入",
                    "appeared after the summary, not counted",
                ),
                false,
                false,
                Some(crate::runs::event_log::LogNote::Unconfirmed),
                None,
                actions,
            );
        }
    }

    /// 不完整一经确定即写进运行记录：运行级原因，已有批次时同置覆盖位；每运行至多一条带来源日志。
    /// 以运行记录为去重依据，取不到记录时不算已发布。
    /// 对外运行载荷统一带的当前覆盖结论（运行级原因 ∨ 批次位，两者都只增不减）；完整时不加字段。
    pub(crate) fn coverage_fields(&self, run: &str) -> serde_json::Map<String, serde_json::Value> {
        let mut fields = serde_json::Map::new();
        let Some(record) = self.runs.runs.get(run) else {
            return fields;
        };
        if !record.coverage_incomplete() {
            return fields;
        }
        fields.insert("coverageIncomplete".into(), serde_json::json!(true));
        if let Some(reason) = record.unconfirmed_incomplete {
            fields.insert("unconfirmedIncomplete".into(), serde_json::json!(reason));
        }
        fields
    }

    pub(crate) fn publish_unconfirmed_incomplete(&mut self, run: &str, actions: &mut Vec<Action>) {
        let Some(ledger) = self.convergences.ledgers.get(run) else {
            return;
        };
        let Some(reason) = ledger.incomplete_reason else {
            return;
        };
        let count = ledger.unconfirmed.len();
        let Some(record) = self.runs.runs.get_mut(run) else {
            return;
        };
        if record.unconfirmed_incomplete.is_some() {
            return;
        }
        record.unconfirmed_incomplete = Some(reason);
        let root = record.thread_id.clone();
        let coverage = record
            .subagent_join
            .as_mut()
            .and_then(|j| j.result_coverage.as_mut());
        let before_summary = coverage.is_none();
        let reported =
            coverage.is_some_and(|c| std::mem::replace(&mut c.unconfirmed_incomplete, true));
        self.runs.put(run, actions);
        self.mark_run_diagnostic(
            run,
            crate::runs::DiagnosticField::UnconfirmedIncomplete,
            None,
        );
        if reported {
            return;
        }
        self.runs.log_source(
            run,
            &root,
            None,
            "run",
            None,
            None,
            self.clock.now_ms,
            "attributionUnconfirmed",
            &trf!(
                "统计不完整{}：{}；已登记归属未确认 {count} 条", "counts are incomplete{}: {}; {count} entries with unconfirmed attribution recorded",
                if before_summary {
                    tr("（首次汇总前）", " (before the first summary)")
                } else {
                    ""
                },
                reason.text()
            ),
            false,
            false,
            Some(crate::runs::event_log::LogNote::Unconfirmed),
            None,
            actions,
        );
    }

    /// 在绑定清除前定稿账本的疑似缺口；删账本的各条路径都先经过这里。
    pub(crate) fn finalize_unconfirmed_ledger(&mut self, run: &str) {
        if let Some(ledger) = self.convergences.ledgers.get_mut(run) {
            ledger.finalize_suspect_gaps(run, &self.relations.bindings);
        }
    }

    /// 步末统一落盘：运行中已确定的不完整（两表满）与上下文回收前定稿的留存账本。
    pub(crate) fn flush_unconfirmed_incomplete(&mut self, actions: &mut Vec<Action>) {
        let runs: Vec<String> = self
            .convergences
            .ledgers
            .iter()
            .filter(|(_, ledger)| ledger.incomplete_reason.is_some())
            .map(|(run, _)| run.clone())
            .collect();
        for run in runs {
            self.publish_unconfirmed_incomplete(&run, actions);
        }
    }

    /// 运行回收前结算超出单独日志上限的条数；清零保证同一账本只结算一次。
    pub(crate) fn settle_unconfirmed_logs(&mut self, run: &str, actions: &mut Vec<Action>) {
        let count = self
            .convergences
            .ledgers
            .get_mut(run)
            .map(|ledger| std::mem::take(&mut ledger.unconfirmed_unlogged))
            .unwrap_or(0);
        if count == 0 {
            return;
        }
        let Some(root) = self
            .runs
            .runs
            .get(run)
            .map(|record| record.thread_id.clone())
        else {
            return;
        };
        self.runs.log_source(
            run,
            &root,
            None,
            "run",
            None,
            None,
            self.clock.now_ms,
            "attributionUnconfirmed",
            &trf!(
                "另有 {count} 条归属未确认的轮未单独记录",
                "{count} more turns with unconfirmed attribution were not recorded one by one"
            ),
            false,
            false,
            Some(crate::runs::event_log::LogNote::Unconfirmed),
            None,
            actions,
        );
    }

    pub(crate) fn convergence_sync_facts(&mut self, run: &str) {
        self.prune_snapshot_hints();
        let Some(context) = self.relations.contexts.get(run).cloned() else {
            return;
        };
        let valid_threads: BTreeSet<String> = context
            .members
            .keys()
            .filter(|t| self.current_management_evidence(run, t))
            .cloned()
            .collect();
        let delivered = self
            .runs
            .runs
            .get(run)
            .and_then(|record| record.subagent_join.as_ref())
            .is_some_and(|join| join.delivered_epoch != 0);
        let mut upgrades = Vec::new();
        let mut candidates = Vec::new();
        for (thread, member) in &context.members {
            if member.kind != RelationKind::Subagent {
                continue;
            }
            for turn in &member.bindings {
                upgrades.push((thread.clone(), turn.clone()));
            }
            let Some(observed) = self.relations.aux.observed.get(thread) else {
                continue;
            };
            for observation in observed.iter().filter(|o| o.completed) {
                let key = (thread.clone(), observation.turn.clone());
                if member.bindings.contains(&observation.turn) {
                    continue;
                }
                let Some((epoch, seq)) = self.relations.aux.live_turn_starts.get(&key) else {
                    continue;
                };
                if *epoch != self.relations.conn_epoch || *seq <= member.joined_seq {
                    continue;
                }
                let Some(status) = self
                    .convergences
                    .observations
                    .get(&key)
                    .and_then(|fact| fact.result)
                else {
                    continue;
                };
                candidates.push((key, member.parent.clone(), status));
            }
        }
        let ledger = self.convergences.ledgers.entry(run.into()).or_default();
        for key in upgrades {
            ledger.unconfirmed.remove(&key);
        }
        for (key, parent, status) in candidates {
            ledger.register_unconfirmed(key, parent, status, delivered);
        }
        let resolved: Vec<UnconfirmedKey> = ledger
            .suspect_gaps
            .iter()
            .filter(|key| ledger.gap_resolved(run, &self.relations.bindings, key))
            .cloned()
            .collect();
        for key in resolved {
            ledger.suspect_gaps.remove(&key);
        }
        let before = ledger.work_epoch;
        let previous = ledger.activities.len();
        ledger.activities.retain(|a| {
            valid_threads.contains(&a.key.thread_id)
                || a.key.turn_id.as_ref().is_some_and(|t| {
                    self.relations
                        .bindings
                        .get(&(a.key.thread_id.clone(), t.clone()))
                        .is_some_and(|b| b.run_id == run && b.status == BindingStatus::Bound)
                })
        });
        ledger
            .results
            .retain(|r| ledger.activities.iter().any(|a| a.key == r.key));
        if previous != ledger.activities.len() {
            ledger.work_epoch = ledger.work_epoch.saturating_add(1);
            ledger.covered_epoch = None;
        }
        // 等会话文件定模式的操作不进账本（它可能是只入队的消息），由 `pending_starts` 另行计入。
        for op in self.relations.operations.values().filter(|o| {
            o.run_id == run
                && !o.v2_queue_only
                && !self.relations.aux.rollout.waits.contains_key(&o.key)
                && matches!(
                    o.kind,
                    EvidenceKind::V1Spawn
                        | EvidenceKind::V2Started
                        | EvidenceKind::V1SendInput
                        | EvidenceKind::V1ResumeAgent
                        | EvidenceKind::V2Interacted
                )
        }) {
            if ledger.seen_operations.len() >= 4096 && !ledger.seen_operations.contains(&op.key) {
                ledger.overflow = true;
                continue;
            }
            if ledger.seen_operations.insert(op.key.clone()) {
                ledger.work_epoch = ledger.work_epoch.saturating_add(1);
                ledger.pending.insert(op.key.clone());
            }
            let bound = !op.receivers.is_empty()
                && op.receivers.iter().all(|thread| {
                    op.rejected_receivers.contains_key(thread)
                        || self.relations.bindings.values().any(|b| {
                            b.run_id == run
                                && b.thread_id == *thread
                                // 跟进可并入同一运行已绑定的活动轮；不改写原绑定的派生来源。
                                && (b.operation == op.key
                                    || op.proven_turns.get(thread).is_some_and(|turns| turns.contains(&b.turn_id)))
                                && b.status == BindingStatus::Bound
                        })
                });
            let gate_unproven = op.outcome == EvidenceOutcome::Unproven
                && op
                    .send_input_gate
                    .as_ref()
                    .is_some_and(|gate| gate.resolved);
            if op.outcome == EvidenceOutcome::Failed || bound || gate_unproven {
                ledger.pending.remove(&op.key);
            }
            for thread in &op.receivers {
                let resolved = op.outcome == EvidenceOutcome::Failed
                    || gate_unproven
                    || op.rejected_receivers.contains_key(thread)
                    || self.relations.bindings.values().any(|binding| {
                        binding.run_id == run
                            && binding.thread_id == *thread
                            && binding.status == BindingStatus::Bound
                            && (binding.operation == op.key
                                || op
                                    .proven_turns
                                    .get(thread)
                                    .is_some_and(|turns| turns.contains(&binding.turn_id)))
                    });
                if resolved {
                    ledger
                        .placeholder_operations
                        .entry(thread.clone())
                        .or_default()
                        .remove(&op.key);
                } else if ledger.pending.contains(&op.key) {
                    ledger
                        .placeholder_operations
                        .entry(thread.clone())
                        .or_default()
                        .insert(op.key.clone());
                }
            }
        }
        // 身份失记的跟进按登记时的证据期限结算：到期移出 pending 并清掉它留下的占位。
        // 放在操作循环之后，晚到首同步的失记操作也不会空挂。
        let expired: Vec<EvidenceKey> = ledger
            .unproven_deadlines
            .iter()
            .filter(|(_, at)| self.clock.mono_ms >= **at)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            ledger.unproven_deadlines.remove(&key);
            if ledger.pending.remove(&key) {
                for reasons in ledger.placeholder_operations.values_mut() {
                    reasons.remove(&key);
                }
                ledger.work_epoch = ledger.work_epoch.saturating_add(1);
            }
        }
        for (thread, member) in &context.members {
            if member.kind != RelationKind::Subagent {
                continue;
            }
            let mut turns = member.bindings.clone();
            // 发现的未归属活动仍阻塞，但不能由此授予停止权。
            if let Some(observed) = self.relations.aux.observed.get(thread) {
                for o in observed.iter().filter(|o| !o.completed) {
                    if !turns.contains(&o.turn) {
                        turns.push(o.turn.clone());
                    }
                }
            }
            let clear_placeholder = ledger
                .placeholder_operations
                .get(thread)
                .is_some_and(BTreeSet::is_empty)
                && !self
                    .relations
                    .aux
                    .observed
                    .get(thread)
                    .is_some_and(|observed| {
                        observed.iter().any(|observation| {
                            if !member.bindings.contains(&observation.turn) {
                                // 未归属轮只在没结束时阻塞（与下面 ended_unbound 的口径一致）；
                                // 已结束的未归属轮不能让无轮号占位一直清不掉。
                                return !observation.completed
                                    && !self
                                        .convergences
                                        .observations
                                        .get(&(thread.clone(), observation.turn.clone()))
                                        .is_some_and(|ended| ended.result.is_some());
                            }
                            !self
                                .convergences
                                .observations
                                .get(&(thread.clone(), observation.turn.clone()))
                                .is_some_and(|fact| {
                                    fact.conn_epoch == self.relations.conn_epoch
                                        && fact.activity != MemberActivity::Unknown
                                })
                        })
                    });
            let mut keys: Vec<Option<String>> = if turns.is_empty() && clear_placeholder {
                vec![]
            } else if turns.is_empty() {
                vec![None]
            } else {
                turns.into_iter().map(Some).collect()
            };
            if ledger
                .placeholder_operations
                .get(thread)
                .is_some_and(|reasons| !reasons.is_empty())
                && !keys.contains(&None)
                && !self
                    .relations
                    .aux
                    .observed
                    .get(thread)
                    .is_some_and(|turns| {
                        turns
                            .iter()
                            .any(|o| !o.completed && !member.bindings.contains(&o.turn))
                    })
            {
                keys.push(None);
            }
            for turn in keys {
                let existing = ledger
                    .activities
                    .iter()
                    .position(|a| a.key.thread_id == *thread && a.key.turn_id == turn)
                    .or_else(|| {
                        turn.as_ref().and_then(|_| {
                            ledger
                                .activities
                                .iter()
                                .position(|a| a.key.thread_id == *thread && a.key.turn_id.is_none())
                        })
                    });
                let index = if let Some(index) = existing {
                    index
                } else {
                    if ledger.activities.len() >= 4096 {
                        ledger.overflow = true;
                        continue;
                    }
                    let seq = ledger.next_seq.entry(thread.clone()).or_default();
                    *seq += 1;
                    ledger.activities.push(ActivityFact {
                        key: ActivityKey {
                            thread_id: thread.clone(),
                            activity_seq: *seq,
                            turn_id: None,
                        },
                        parent_thread_id: member.parent.clone(),
                        activity: MemberActivity::Unknown,
                        result_status: None,
                        verified: false,
                        active_goal: None,
                        pending_requests: 0,
                    });
                    ledger.work_epoch = ledger.work_epoch.saturating_add(1);
                    ledger.activities.len() - 1
                };
                let fact = &mut ledger.activities[index];
                fact.key.turn_id = turn.clone();
                fact.parent_thread_id = member.parent.clone();
                fact.pending_requests = member.pending_requests;
                fact.active_goal = self
                    .convergences
                    .goals
                    .get(thread)
                    .filter(|(epoch, _)| *epoch == self.relations.conn_epoch)
                    .map(|(_, active)| *active);
                let bound = turn.as_ref().is_some_and(|t| {
                    self.relations
                        .bindings
                        .get(&(thread.clone(), t.clone()))
                        .is_some_and(|b| b.run_id == run && b.status == BindingStatus::Bound)
                });
                let observation = self
                    .convergences
                    .observations
                    .get(&(thread.clone(), turn.clone().unwrap_or_default()))
                    .filter(|o| o.conn_epoch == self.relations.conn_epoch);
                let (activity, status) = observation.map(|o| (o.activity, o.result)).unwrap_or((
                    if turn.is_none() && member.activity == MemberActivity::Starting {
                        MemberActivity::Starting
                    } else {
                        MemberActivity::Unknown
                    },
                    None,
                ));
                if status.is_some() && fact.result_status != status {
                    ledger.work_epoch = ledger.work_epoch.saturating_add(1);
                    let version = ledger
                        .result_versions
                        .entry((thread.clone(), fact.key.activity_seq))
                        .or_default();
                    *version += 1;
                    ledger.results.retain(|r| {
                        !(r.key.thread_id == *thread && r.key.activity_seq == fact.key.activity_seq)
                    });
                    ledger.results.push(ResultRef {
                        key: fact.key.clone(),
                        locator: ResultLocator {
                            thread_id: thread.clone(),
                            turn_id: turn.clone(),
                            result_version: *version,
                        },
                        available: turn.is_some(),
                    });
                }
                fact.activity = activity;
                if status.is_some() {
                    fact.result_status = status;
                }
                fact.verified = bound && observation.is_some() && member.conflict.is_none();
            }
            // 未归属轮只在运行中阻塞，不授予停止权与汇总权：观察到它已结束（结束通知或发现回读）
            // 就移出账本。结束是不可逆事实，不限连接代际；它只在未结束时进入 keys，不会留下结果引用。
            // 之后若补上归属，按归属轮重建。
            let ended_unbound: Vec<ActivityKey> = ledger
                .activities
                .iter()
                .filter(|fact| fact.key.thread_id == *thread)
                .filter(|fact| {
                    fact.key.turn_id.as_ref().is_some_and(|turn| {
                        !member.bindings.contains(turn)
                            && self
                                .convergences
                                .observations
                                .get(&(thread.clone(), turn.clone()))
                                .is_some_and(|ended| ended.result.is_some())
                    })
                })
                .map(|fact| fact.key.clone())
                .collect();
            if !ended_unbound.is_empty() {
                // 入口 (a)：活动行移出账本时先按实时开轮证据登记；入口 (b) 的同步扫描按同一键去重。
                for fact_key in &ended_unbound {
                    let Some(turn) = fact_key.turn_id.clone() else {
                        continue;
                    };
                    let key = (thread.clone(), turn);
                    let Some((epoch, seq)) = self.relations.aux.live_turn_starts.get(&key) else {
                        continue;
                    };
                    if *epoch != self.relations.conn_epoch || *seq <= member.joined_seq {
                        continue;
                    }
                    let Some(status) = self
                        .convergences
                        .observations
                        .get(&key)
                        .and_then(|fact| fact.result)
                    else {
                        continue;
                    };
                    ledger.register_unconfirmed(key, member.parent.clone(), status, delivered);
                }
                ledger
                    .activities
                    .retain(|fact| !ended_unbound.contains(&fact.key));
                ledger.work_epoch = ledger.work_epoch.saturating_add(1);
            }
            // 只撤销已有操作原因且全部得到反证的占位；真实轮与未知观察保持原身份。
            if clear_placeholder {
                let previous = ledger.activities.len();
                ledger
                    .activities
                    .retain(|fact| fact.key.thread_id != *thread || fact.key.turn_id.is_some());
                if previous != ledger.activities.len() {
                    ledger.work_epoch = ledger.work_epoch.saturating_add(1);
                }
            }
        }
        if before != ledger.work_epoch {
            ledger.covered_epoch = None;
        }
    }

    pub fn convergence_facts(&self, run_id: &str) -> Option<ConvergenceFacts> {
        let context = self.manage_context(run_id)?;
        let runtime = self.convergences.runs.get(run_id)?;
        if !self.convergence_token_current(&runtime.token) {
            return None;
        }
        let ledger = self.convergences.ledgers.get(run_id)?;
        let mut conflicts: Vec<String> = context
            .members
            .iter()
            .filter_map(|(t, m)| m.conflict.as_ref().map(|c| format!("{t}: {c}")))
            .take(32)
            .collect();
        for ((run, thread), classification) in &self.relations.aux.classifications {
            if run == run_id && conflicts.len() < 32 {
                if let Membership::Pending(reason) = &classification.membership {
                    if matches!(
                        reason.as_str(),
                        "independentClaim" | "otherRunBinding" | "rejectedFollowup"
                    ) {
                        conflicts.push(format!("{thread}: {reason}"));
                    }
                }
            }
        }
        if ledger.overflow {
            conflicts.push(
                tr(
                    "活动事实超出有界容量",
                    "activity facts exceeded their bounded capacity",
                )
                .into(),
            );
        }
        // Guardian 是已拒绝动作的可选事后复核，不是仍悬挂的上游审批/提问请求。
        let inbox: Vec<_> = self
            .inbox_pending_run_items(run_id)
            .into_iter()
            .filter(|i| i.kind != crate::inbox::InboxKind::Guardian)
            .collect();
        let inbox_ids: BTreeSet<_> = inbox.iter().map(|item| item.id.as_str()).collect();
        // 同一子请求转入收件箱后仍有路由记录，按实际事项去重。
        let pending_requests = self
            .relations
            .requests
            .iter()
            .filter(|(key, r)| {
                (r.run_id.as_deref() == Some(run_id)
                    || (r.run_id.is_none()
                        && r.stage == ChildRequestStage::Lookup
                        && self.lookup_may_belong(run_id, &r.source_thread_id)))
                    && routing::live_stage(&r.stage)
                    && !self
                        .relations
                        .aux
                        .request_meta
                        .get(*key)
                        .and_then(|meta| meta.inbox_item.as_deref())
                        .is_some_and(|id| inbox_ids.contains(id))
            })
            .count()
            + self
                .requests
                .pending
                .values()
                .filter(|r| r.thread_id == context.identity.execution_thread_id)
                .count()
            + inbox.len();
        let unresolved_lookups = self
            .relations
            .aux
            .lookups
            .keys()
            .filter(|t| self.lookup_may_belong(run_id, t))
            .count();
        Some(ConvergenceFacts {
            token: runtime.token.clone(),
            work_epoch: ledger.work_epoch,
            revision: context.revision,
            discovery: context.discovery.clone(),
            discovery_covered_epoch: ledger.covered_epoch,
            activities: ledger.activities.clone(),
            pending_starts: ledger.pending.union(&context.in_flight_spawns).count()
                + self.rollout_awaiting_for_run(run_id),
            pending_requests,
            unresolved_lookups,
            unresolved_candidates: self
                .relations
                .aux
                .classifications
                .iter()
                .filter(|((r, _), c)| r == run_id && matches!(c.membership, Membership::Pending(_)))
                .count(),
            conflicts,
            result_refs: ledger.results.clone(),
            unconfirmed: ledger.unconfirmed_snapshot(run_id, &self.relations.bindings),
        })
    }
}

pub(crate) fn settled(facts: &ConvergenceFacts) -> bool {
    facts.pending_starts == 0
        && facts.pending_requests == 0
        && facts.unresolved_lookups == 0
        && facts.unresolved_candidates == 0
        && facts.conflicts.is_empty()
        && facts.activities.iter().all(|a| {
            a.verified
                && a.activity == MemberActivity::Settled
                && a.result_status.is_some()
                && a.active_goal == Some(false)
                && a.pending_requests == 0
        })
}
