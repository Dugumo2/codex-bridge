//! 本连接对线程的普通订阅。每步检查一次：没人用的线程过一会儿退订，没退成就稍后再退。
//! 对没有订阅的线程退订，上游只回 notSubscribed 或 notLoaded，所以拿不准时也退一次。
use super::*;
use crate::i18n::tr;

/// 空闲多久才退订，紧接着的下一次开工不必退订后再恢复。
const RELEASE_DELAY_MS: u64 = 2_000;
/// 一次释放最多发几次退订；仍不成就等 broker 退出时随连接清掉。
const MAX_UNSUBSCRIBES: u32 = 4;

/// 线程欠一次退订，直到退订成功、线程关闭或重新恢复成功。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Release {
    failures: u32,
    stage: ReleaseStage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ReleaseStage {
    /// 有人在用，或还没排唤醒。
    #[default]
    Idle,
    /// 已排唤醒；编号不符的旧唤醒无效。
    Waiting(u64),
    /// 已发出，按发送顺序号认回包。
    Sent(u64),
}

impl RequestContext {
    /// 恢复或退订的发送顺序号；上游对同一线程按此顺序执行。
    pub(crate) fn subscription_order(&self) -> u64 {
        match self.sent_conn_epoch {
            Some(ForwardEpoch::Subscription { order, .. }) => order,
            _ => u64::MAX,
        }
    }
}

impl Machine {
    /// 线程已卸载，订阅随之消失。之前发出、之后才成功的恢复会重新记上。
    pub(crate) fn revoke_subscription(&mut self, thread: &str) {
        if let Some(record) = self.records.get_mut(thread) {
            record.subscribed = false;
            record.release = None;
            record.read_activity = None;
        }
    }

    /// 下一个发送顺序号，关系层与普通订阅共用。
    pub(crate) fn next_subscription(&mut self) -> ForwardEpoch {
        self.subscription_order += 1;
        ForwardEpoch::Subscription {
            connection: self.relations.conn_epoch,
            order: self.subscription_order,
        }
    }

    /// 给本步发出的恢复和退订编号，发出时就更新使用者和订阅状态。关系层自己的操作构造时已编号。
    pub(crate) fn note_subscription_requests(&mut self, actions: &mut [Action]) {
        for action in actions {
            let Action::Request(context) = action else {
                continue;
            };
            let resume = context.method == "thread/resume";
            if !(resume || context.method == "thread/unsubscribe")
                || matches!(context.operation, Operation::ChildSubscription { .. })
            {
                continue;
            }
            context.sent_conn_epoch = Some(self.next_subscription());
            let order = context.subscription_order();
            let Some(thread) = thread_id(&context.params).filter(|id| !id.is_empty()) else {
                continue;
            };
            let conn = context.client.as_ref().map(|client| client.conn);
            if resume {
                // 先有记录，之后的退订才有处记下顺序。
                let record = self.record(thread);
                // 从发出起就算在用，恢复失败也不移出：多个恢复可能同时在途，按成败增减会错算。
                if let Some(conn) = conn {
                    record.clients.insert(conn);
                }
            } else if let Some(record) = self.records.get_mut(thread) {
                if let Some(conn) = conn {
                    record.clients.remove(&conn);
                }
                record.subscribed = false;
                record.last_unsubscribe = order;
                record.release.get_or_insert_with(Release::default).stage =
                    ReleaseStage::Sent(order);
            }
        }
    }

    /// 每个恢复或退订请求的结果在这里记一次账，业务处理之前执行。
    pub(crate) fn subscription_event(&mut self, event: &Event) {
        let (context, result) = match event {
            Event::Reply { context, result } | Event::LateReply { context, result } => {
                (context, result.as_ref().ok())
            }
            Event::TimedOut { context, .. } | Event::TransportFailed { context, .. } => {
                (context, None)
            }
            _ => return,
        };
        if self.closing || matches!(context.operation, Operation::ChildSubscription { .. }) {
            return;
        }
        let order = context.subscription_order();
        let requested = thread_id(&context.params).unwrap_or_default();
        if context.method == "thread/resume" {
            let resumed = match result {
                Some(value) => value["thread"]["id"].as_str().or(Some(requested)),
                None => self.oversize_resume_thread(context),
            };
            let conn = context.client.as_ref().map(|client| client.conn);
            let conn = conn.filter(|conn| self.live_conns.contains(conn));
            let record = match resumed {
                Some(thread) => self.record(thread),
                None => match self.records.get_mut(requested) {
                    Some(record) => record,
                    None => return,
                },
            };
            // 排在后面的退订已撤销这次恢复。
            if order < record.last_unsubscribe {
                return;
            }
            if let Some(thread) = resumed {
                record.subscribed = true;
                record.release = None;
                // 按路径恢复的到这时才知道线程号。
                if let Some(conn) = conn.filter(|_| thread != requested) {
                    record.clients.insert(conn);
                }
            } else {
                // 报错或没等到结果时，上游仍可能已经订阅。
                record.release.get_or_insert_with(Release::default);
            }
        } else if context.method == "thread/unsubscribe" {
            if let Some(record) = self.records.get_mut(requested) {
                let release = record.release.as_mut();
                if let Some(release) = release.filter(|r| r.stage == ReleaseStage::Sent(order)) {
                    release.failures += 1;
                    release.stage = ReleaseStage::Idle;
                    if result.is_some() || release.failures >= MAX_UNSUBSCRIBES {
                        record.release = None;
                    }
                }
            }
        }
    }

    /// 恢复虽然成功，但之后又发出了退订，不能凭它开工。
    pub(super) fn resume_revoked(&self, context: &RequestContext) -> bool {
        thread_id(&context.params)
            .and_then(|thread| self.records.get(thread))
            .is_some_and(|record| context.subscription_order() < record.last_unsubscribe)
    }

    /// 开工前订阅没了（被别人退订或线程已卸载）：补恢复一次，再没了就不开工，免得一直占着名额。
    pub(crate) fn restore_subscription(&mut self, thread: &str, actions: &mut Vec<Action>) {
        let waiting = |claim: &&mut Claim| claim.pending_start.is_some() && !claim.owner_gone;
        let Some(claim) = self.claims.get_mut(thread).filter(waiting) else {
            // 不再需要订阅，由提交入口收尾。
            return self.submit_stream(thread, actions);
        };
        if !std::mem::replace(&mut claim.resume_restored, true) {
            return self.send_resume_barrier(thread, actions);
        }
        if let Some(request) = &claim.pending_start {
            let message = tr("线程的订阅在开工前反复被退掉，请稍后重试", "The thread's subscription kept being dropped before work could start; try again later");
            send_error(request, code::GENERAL_ERROR, message, actions);
        }
        self.release_with_kind(thread, ReleaseKind::StartFailed, actions);
    }

    fn subscription_in_use(&mut self, thread: &str, actions: &mut Vec<Action>) -> bool {
        self.claims.contains_key(thread)
            || self
                .records
                .get(thread)
                .is_some_and(|record| record.goal_active || !record.clients.is_empty())
            || self.tree_busy(Some(thread))
            || self.stop_guard_holds(thread)
            || self.relation_needs_subscription(thread)
            || (self.child_tracks_subscription(thread)
                && (self.child_activity_protected(thread)
                    || !self.child_release_capacity(thread, actions)))
    }

    /// 普通退订唯一的判断入口：有人用就取消，没人用就排唤醒。
    pub(crate) fn schedule_unsubscribes(&mut self, actions: &mut Vec<Action>) {
        if self.closing {
            return;
        }
        let threads: Vec<_> = self
            .records
            .iter()
            .filter(|(_, record)| record.subscribed || record.release.is_some())
            .map(|(thread, _)| thread.clone())
            .collect();
        for thread_id in threads {
            let in_use = self.subscription_in_use(&thread_id, actions);
            let record = self.records.get_mut(&thread_id).expect("刚列出的线程");
            let release = record.release.get_or_insert_with(Release::default);
            match release.stage {
                ReleaseStage::Sent(_) => {}
                _ if in_use => release.stage = ReleaseStage::Idle,
                ReleaseStage::Waiting(_) => {}
                ReleaseStage::Idle => {
                    self.subscription_order += 1;
                    let claim_id = self.subscription_order;
                    release.stage = ReleaseStage::Waiting(claim_id);
                    actions.push(Action::Schedule {
                        kind: TimerKind::Unsubscribe,
                        delay_ms: match release.failures {
                            0 => RELEASE_DELAY_MS,
                            failures => 5_000 << (failures - 1),
                        },
                        token: ClaimToken {
                            thread_id,
                            claim_id,
                        },
                    });
                }
            }
        }
    }

    /// 唤醒到点。编号、使用者和订阅状态在步末随请求统一登记。
    pub(super) fn unsubscribe_due(&mut self, token: ClaimToken, actions: &mut Vec<Action>) {
        let waiting = Some(ReleaseStage::Waiting(token.claim_id));
        let record = self.records.get(&token.thread_id);
        if record.and_then(|r| r.release.as_ref()).map(|r| r.stage) != waiting
            || self.subscription_in_use(&token.thread_id, actions)
        {
            return;
        }
        self.detach_evidence(&token.thread_id);
        actions.push(Action::Request(RequestContext {
            resume_retried: false,
            stream_id: None,
            review_id: None,
            oversize: None,
            sent_conn_epoch: None,
            client: None,
            params: Some(json!({"threadId": token.thread_id})),
            token: None,
            operation: Operation::Unsubscribe,
            method: "thread/unsubscribe".into(),
        }));
    }
}
