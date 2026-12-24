//! 主动推送的内存登记表、触发与状态记账。
//!
//! 登记表只在内存中保存地址与令牌；落盘记录只写状态、固定原因和时间。

use crate::claim::{Action, ClaimToken, ConnId, Machine, TimerKind};
use crate::i18n::{tr, trf};
use crate::inbox::InboxKind;
use crate::notify::{
    ended_kind, render_ended, render_pending, DeliverFailure, NotifyInput, NotifyTarget,
    PendingCounts, SkipState,
};
use crate::runs::types::{NotifyEvent, NotifyRecord, NotifyState, NotifyVia};
use std::collections::{HashMap, HashSet};

const NOTIFY_BATCH_MS: u64 = 500;

/// 状态机与动作要求 Clone/Eq；投递器刻意不实现 Clone，这里的复制只走 crate 内的
/// `Secret::duplicate`，不放宽 `notify` 模块自身的接口。
#[derive(Debug)]
pub struct NotifyTargetValue(pub(crate) NotifyTarget);

fn duplicate_target(target: &NotifyTarget) -> NotifyTarget {
    NotifyTarget {
        endpoint: target.endpoint.clone(),
        token: target.token.duplicate(),
    }
}

impl Clone for NotifyTargetValue {
    fn clone(&self) -> Self {
        Self(duplicate_target(&self.0))
    }
}

impl PartialEq for NotifyTargetValue {
    fn eq(&self, other: &Self) -> bool {
        self.0.endpoint == other.0.endpoint && self.0.token.expose() == other.0.token.expose()
    }
}

impl Eq for NotifyTargetValue {}

/// `Event` / `PendingDetach` 携带的推送输入；保密语义同上。
#[derive(Debug)]
pub struct NotifyInputValue(pub(crate) NotifyInput);

impl Clone for NotifyInputValue {
    fn clone(&self) -> Self {
        match &self.0 {
            NotifyInput::Register(target) => Self(NotifyInput::Register(duplicate_target(target))),
            NotifyInput::Status { state, reason } => Self(NotifyInput::Status {
                state: *state,
                reason: reason.clone(),
            }),
        }
    }
}

impl PartialEq for NotifyInputValue {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (NotifyInput::Register(a), NotifyInput::Register(b)) => {
                a.endpoint == b.endpoint && a.token.expose() == b.token.expose()
            }
            (
                NotifyInput::Status {
                    state: sa,
                    reason: ra,
                },
                NotifyInput::Status {
                    state: sb,
                    reason: rb,
                },
            ) => sa == sb && ra == rb,
            _ => false,
        }
    }
}

impl Eq for NotifyInputValue {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    target: NotifyTargetValue,
    thread_id: String,
    short_id: String,
    guard: Option<ConnId>,
    generation: u64,
    via: NotifyVia,
    notified_items: HashSet<String>,
    batch_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NotifyInflight {
    event: NotifyEvent,
    generation: u64,
    via: NotifyVia,
}

/// 按运行登记的推送目标。`inflight` 只记录序号与事件类别，目标是随动作移交给执行器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyRegistry {
    registrations: HashMap<String, Registration>,
    inflight: HashMap<u64, (String, NotifyInflight)>,
    next_seq: u64,
    next_registration_generation: u64,
    next_batch_generation: u64,
}

impl NotifyRegistry {
    fn seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.checked_add(1).expect("推送序号已耗尽");
        self.next_seq
    }

    fn registration_generation(&mut self) -> u64 {
        self.next_registration_generation = self
            .next_registration_generation
            .checked_add(1)
            .expect("推送登记代号已耗尽");
        self.next_registration_generation
    }

    fn batch_generation(&mut self) -> u64 {
        self.next_batch_generation = self
            .next_batch_generation
            .checked_add(1)
            .expect("推送批量代号已耗尽");
        self.next_batch_generation
    }

    #[cfg(test)]
    pub(crate) fn registration(&self, run: &str) -> Option<&Registration> {
        self.registrations.get(run)
    }

    #[cfg(test)]
    pub(crate) fn inflight_len(&self) -> usize {
        self.inflight.len()
    }
}

fn notify_state_name(state: SkipState) -> &'static str {
    match state {
        SkipState::Off => "off",
        SkipState::Unavailable => "unavailable",
    }
}

impl Machine {
    #[allow(clippy::too_many_arguments)]
    fn write_notify_record(
        &mut self,
        run: &str,
        state: NotifyState,
        reason: Option<String>,
        via: Option<NotifyVia>,
        armed: Option<bool>,
        last_event: Option<NotifyEvent>,
        actions: &mut Vec<Action>,
    ) {
        let now = self.clock.now_ms;
        let mut changed = false;
        if let Some(record) = self.runs.runs.get_mut(run) {
            let next = NotifyRecord {
                state,
                reason,
                via,
                armed,
                last_event,
                updated_at: Some(now),
            };
            if record.notify.as_ref() != Some(&next) {
                record.notify = Some(next);
                changed = true;
            }
        }
        if changed {
            self.runs.updated.insert(run.into(), now);
            self.runs.put(run, actions);
        }
    }

    /// `NotifyInput::Status` 只写可见状态，不登记任何目标。
    pub(crate) fn notify_record_status(
        &mut self,
        run: &str,
        state: SkipState,
        reason: String,
        via: NotifyVia,
        actions: &mut Vec<Action>,
    ) {
        let state = match state {
            SkipState::Off => NotifyState::Off,
            SkipState::Unavailable => NotifyState::Unavailable,
        };
        self.write_notify_record(
            run,
            state,
            Some(reason),
            Some(via),
            Some(false),
            None,
            actions,
        );
    }

    /// 登记或覆盖一个推送目标。返回 detach 回包里使用的状态名。
    pub(crate) fn notify_apply_input(
        &mut self,
        run: &str,
        input: NotifyInput,
        guard: Option<ConnId>,
        via: NotifyVia,
        pending_shown: bool,
        actions: &mut Vec<Action>,
    ) -> &'static str {
        match input {
            NotifyInput::Register(target) => {
                self.notify_register(run, target, guard, via, pending_shown, actions);
                "registered"
            }
            NotifyInput::Status { state, reason } => {
                let name = notify_state_name(state);
                self.notify_record_status(run, state, reason, via, actions);
                name
            }
        }
    }

    pub(crate) fn notify_register(
        &mut self,
        run: &str,
        target: NotifyTarget,
        guard: Option<ConnId>,
        via: NotifyVia,
        pending_shown: bool,
        actions: &mut Vec<Action>,
    ) {
        let Some(record) = self.runs.runs.get(run) else {
            return;
        };
        let thread_id = record.thread_id.clone();
        let short_id = record.short_id.clone();
        let (mut notified_items, batch_generation) = self
            .notify_registry
            .registrations
            .get(run)
            .map(|old| (old.notified_items.clone(), old.batch_generation))
            .unwrap_or_default();
        // 调用方会自己展示的已有事项不推；没展示的（主动 detach）登记后照新事项推。
        let pending = self.inbox_pending_run_items(run);
        if pending_shown {
            notified_items.extend(pending.iter().map(|item| item.id.clone()));
        }
        let generation = self.notify_registry.registration_generation();
        self.notify_registry.registrations.insert(
            run.into(),
            Registration {
                target: NotifyTargetValue(target),
                thread_id,
                short_id,
                guard,
                generation,
                via,
                notified_items,
                batch_generation,
            },
        );
        self.write_notify_record(
            run,
            NotifyState::Registered,
            None,
            Some(via),
            Some(true),
            None,
            actions,
        );
        self.runs.log(
            run,
            self.clock.now_ms,
            "notifyRegistered",
            tr("推送已登记", "registered"),
            actions,
        );
        if !pending_shown {
            for item in &pending {
                self.notify_item_added(item, actions);
            }
        }
    }

    /// 整次运行收敛结束后触发。在线 guard 消耗本次触发；否则立即投出并解除登记。
    pub(crate) fn notify_run_ended(&mut self, run: &str, actions: &mut Vec<Action>) {
        let Some(registration) = self.notify_registry.registrations.remove(run) else {
            return;
        };
        let guard_online = registration
            .guard
            .is_some_and(|conn| self.live_conns.contains(&conn));
        if guard_online {
            self.write_notify_record(
                run,
                NotifyState::Registered,
                Some(tr("wait 已接收", "a wait already received the result").into()),
                Some(registration.via),
                Some(false),
                None,
                actions,
            );
            self.runs.log(
                run,
                self.clock.now_ms,
                "notifySkipped",
                tr(
                    "推送未发：wait 已接收",
                    "not sent: a wait already received the result",
                ),
                actions,
            );
            return;
        }
        let (status, reason, unproven) = self
            .runs
            .runs
            .get(run)
            .map(|record| {
                (
                    record.status,
                    record.interrupt_reason,
                    record.stop_unproven(),
                )
            })
            .unwrap_or((None, None, false));
        let text = render_ended(
            &registration.short_id,
            ended_kind(
                status.unwrap_or(crate::runs::RunStatus::Interrupted),
                reason,
            ),
            unproven,
        );
        let seq = self.notify_registry.seq();
        self.notify_registry.inflight.insert(
            seq,
            (
                run.into(),
                NotifyInflight {
                    event: NotifyEvent::Ended,
                    generation: registration.generation,
                    via: registration.via,
                },
            ),
        );
        actions.push(Action::Notify {
            run_id: run.into(),
            seq,
            target: registration.target,
            text,
        });
    }

    /// 新增待答事项只排一次 500ms 批量计时；是否推送在到期时按当时仍待答的事项重算。
    pub(crate) fn notify_item_added(
        &mut self,
        item: &crate::inbox::InboxItem,
        actions: &mut Vec<Action>,
    ) {
        let Some(run) = item.run_id.as_deref() else {
            return;
        };
        let Some(registration) = self.notify_registry.registrations.get_mut(run) else {
            return;
        };
        // 在线的 wait 只带走第一条新事项就退出，之后的都要推；它不理会 Guardian，那类照推。
        if item.kind != InboxKind::Guardian
            && registration
                .guard
                .is_some_and(|conn| self.live_conns.contains(&conn))
        {
            registration.guard = None;
            registration.notified_items.insert(item.id.clone());
            return;
        }
        if registration.notified_items.contains(&item.id) || registration.batch_generation != 0 {
            return;
        }
        let generation = self.notify_registry.batch_generation();
        let registration = self
            .notify_registry
            .registrations
            .get_mut(run)
            .expect("推送登记存在");
        registration.batch_generation = generation;
        actions.push(Action::Schedule {
            token: ClaimToken {
                thread_id: registration.thread_id.clone(),
                claim_id: 0,
            },
            kind: TimerKind::NotifyBatch {
                run: run.into(),
                generation,
            },
            delay_ms: NOTIFY_BATCH_MS,
        });
    }

    /// 批量到期：被回答、已由 wait 交付或已推过的事项不再计入。
    pub(crate) fn notify_batch_due(
        &mut self,
        run: &str,
        generation: u64,
        actions: &mut Vec<Action>,
    ) {
        if self
            .notify_registry
            .registrations
            .get(run)
            .is_none_or(|registration| registration.batch_generation != generation)
        {
            return;
        }
        if let Some(registration) = self.notify_registry.registrations.get_mut(run) {
            registration.batch_generation = 0;
        }
        let pending: Vec<_> = self
            .inbox_pending_run_items(run)
            .into_iter()
            .filter(|item| {
                self.notify_registry
                    .registrations
                    .get(run)
                    .is_some_and(|registration| !registration.notified_items.contains(&item.id))
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut counts = PendingCounts {
            approval: 0,
            question: 0,
            mcp: 0,
            guardian: 0,
        };
        for item in &pending {
            match item.kind {
                InboxKind::Approval => counts.approval += 1,
                InboxKind::Question => counts.question += 1,
                InboxKind::Mcp => counts.mcp += 1,
                InboxKind::Guardian => counts.guardian += 1,
            }
        }
        let Some(registration) = self.notify_registry.registrations.get_mut(run) else {
            return;
        };
        for item in &pending {
            registration.notified_items.insert(item.id.clone());
        }
        let target = registration.target.clone();
        let via = registration.via;
        let registration_generation = registration.generation;
        let short_id = registration.short_id.clone();
        let text = render_pending(&short_id, &counts);
        let seq = self.notify_registry.seq();
        self.notify_registry.inflight.insert(
            seq,
            (
                run.into(),
                NotifyInflight {
                    event: NotifyEvent::Pending,
                    generation: registration_generation,
                    via,
                },
            ),
        );
        actions.push(Action::Notify {
            run_id: run.into(),
            seq,
            target,
            text,
        });
    }

    /// 投递结果只记固定分类；失败不重试并解除同代登记。
    pub(crate) fn notify_done(
        &mut self,
        run: &str,
        seq: u64,
        outcome: Result<(), DeliverFailure>,
        actions: &mut Vec<Action>,
    ) {
        let Some((inflight_run, inflight)) = self.notify_registry.inflight.remove(&seq) else {
            return;
        };
        if inflight_run != run {
            return;
        }
        match outcome {
            Ok(()) => {
                let armed = self.notify_registry.registrations.contains_key(run);
                self.write_notify_record(
                    run,
                    NotifyState::Sent,
                    None,
                    Some(inflight.via),
                    Some(armed),
                    Some(inflight.event),
                    actions,
                );
                let kind = match inflight.event {
                    NotifyEvent::Pending => tr("待答", "pending items"),
                    NotifyEvent::Ended => tr("结束", "run ended"),
                };
                self.runs.log(
                    run,
                    self.clock.now_ms,
                    "notifySent",
                    &trf!("推送已投出（{kind}）", "sent ({kind})"),
                    actions,
                );
            }
            Err(failure) => {
                if self
                    .notify_registry
                    .registrations
                    .get(run)
                    .is_some_and(|registration| registration.generation == inflight.generation)
                {
                    self.notify_registry.registrations.remove(run);
                }
                let failed_registration_gone =
                    !self.notify_registry.registrations.contains_key(run);
                if failed_registration_gone {
                    self.write_notify_record(
                        run,
                        NotifyState::Failed,
                        Some(failure.reason().into()),
                        Some(inflight.via),
                        Some(false),
                        Some(inflight.event),
                        actions,
                    );
                }
                self.runs.log(
                    run,
                    self.clock.now_ms,
                    "notifyFailed",
                    &trf!("推送失败：{}", "failed: {}", failure.reason()),
                    actions,
                );
            }
        }
    }

    /// wait 守护连接断开只解除「在线」身份，登记保持待命。
    pub(crate) fn notify_disconnect(&mut self, conn: ConnId) {
        for registration in self.notify_registry.registrations.values_mut() {
            if registration.guard == Some(conn) {
                registration.guard = None;
            }
        }
    }

    /// 删除线程本地记录时解除该线程名下全部推送登记；目标和令牌随登记一起丢弃。
    pub(crate) fn notify_purge_thread(&mut self, thread: &str) {
        let runs: Vec<_> = self
            .notify_registry
            .registrations
            .iter()
            .filter(|(run, registration)| {
                registration.thread_id == thread
                    || self.runs.runs.get(*run).is_some_and(|record| {
                        record.thread_id == thread
                            || record.review_thread_id.as_deref() == Some(thread)
                    })
            })
            .map(|(run, _)| run.clone())
            .collect();
        for run in runs {
            self.notify_registry.registrations.remove(&run);
        }
    }

    /// 恢复时不存在内存登记；凡是落盘时仍 armed 的记录都标记为重启丢弃。
    pub(crate) fn notify_mark_dropped_on_restore(
        record: &mut crate::runs::RunRecord,
        now: u64,
    ) -> bool {
        let Some(notify) = record.notify.as_mut() else {
            return false;
        };
        if notify.armed != Some(true) {
            return false;
        }
        notify.state = NotifyState::Dropped;
        notify.armed = Some(false);
        notify.reason = None;
        notify.updated_at = Some(now);
        true
    }
}
