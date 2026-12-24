//! 推送正文与终态分类。
//!
//! 这里只接受枚举、计数和线程短 ID：上游输出原文没有进入正文的通道。

use crate::i18n::{tr, trf};
use crate::runs::types::{InterruptReason, RunStatus, StopOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedKind {
    Completed,
    Failed,
    GoalBlocked,
    /// 要求过停止，并且确认已经停下。
    Stopped,
    /// 要求过停止，但没有停下的证据。
    StopRequested,
    Braked,
    Interrupted,
}

pub fn ended_kind(
    status: RunStatus,
    reason: Option<InterruptReason>,
    stop: Option<StopOutcome>,
) -> EndedKind {
    match status {
        RunStatus::Completed => EndedKind::Completed,
        RunStatus::Failed => EndedKind::Failed,
        RunStatus::GoalBlocked => EndedKind::GoalBlocked,
        RunStatus::Interrupted => match reason {
            Some(InterruptReason::Stop) if stop == Some(StopOutcome::Confirmed) => {
                EndedKind::Stopped
            }
            Some(InterruptReason::Stop) => EndedKind::StopRequested,
            Some(
                InterruptReason::BudgetExhausted
                | InterruptReason::BudgetIncomplete
                | InterruptReason::WakeLimit
                | InterruptReason::AutoTurnLimit
                | InterruptReason::GoalLoop,
            ) => EndedKind::Braked,
            _ => EndedKind::Interrupted,
        },
    }
}

/// `unconfirmed`：到期限仍没确认停下，不论因为什么停的，都不能说已经结束。
pub fn render_ended(short_id: &str, kind: EndedKind, unconfirmed: bool) -> String {
    let result = match kind {
        EndedKind::Completed => tr("完成", "completed"),
        EndedKind::Failed => tr("失败", "failed"),
        EndedKind::GoalBlocked => tr("目标受阻", "goal blocked"),
        EndedKind::Stopped => tr("已停止", "stopped"),
        EndedKind::StopRequested => tr("已要求停止", "stop requested"),
        EndedKind::Braked => tr("刹车", "brake applied"),
        EndedKind::Interrupted => tr("中断", "interrupted"),
    };
    if unconfirmed {
        return trf!(
            "[cxb] 线程 {short_id} 还没确认停下，可能还在跑（{result}）。查看情况：cxb show {short_id}",
            "[cxb] Thread {short_id} is not confirmed as stopped; work may still be running ({result}). Check it: cxb show {short_id}"
        );
    }
    trf!("[cxb] 线程 {short_id} 运行已结束：{result}。查看结果：cxb show {short_id}", "[cxb] The run on thread {short_id} has ended: {result}. See the result: cxb show {short_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCounts {
    pub approval: u32,
    pub question: u32,
    pub mcp: u32,
    pub guardian: u32,
}

pub fn render_pending(short_id: &str, counts: &PendingCounts) -> String {
    let total = u64::from(counts.approval)
        + u64::from(counts.question)
        + u64::from(counts.mcp)
        + u64::from(counts.guardian);
    let mut parts = Vec::new();
    if counts.approval != 0 {
        parts.push(trf!("审批 {}", "approval {}", counts.approval));
    }
    if counts.question != 0 {
        parts.push(trf!("提问 {}", "question {}", counts.question));
    }
    if counts.mcp != 0 {
        parts.push(format!("MCP {}", counts.mcp));
    }
    if counts.guardian != 0 {
        parts.push(format!("Guardian {}", counts.guardian));
    }
    trf!(
        "[cxb] 线程 {short_id} 有 {total} 个待答事项（{}）。查看：cxb inbox", "[cxb] Thread {short_id} has {total} item(s) waiting for an answer ({}). See them: cxb inbox",
        parts.join(tr("、", ", "))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 终态分类覆盖全部状态与原因映射() {
        assert_eq!(
            ended_kind(RunStatus::Completed, None, None),
            EndedKind::Completed
        );
        assert_eq!(ended_kind(RunStatus::Failed, None, None), EndedKind::Failed);
        assert_eq!(
            ended_kind(RunStatus::GoalBlocked, None, None),
            EndedKind::GoalBlocked
        );
        assert_eq!(
            ended_kind(RunStatus::Interrupted, Some(InterruptReason::Stop), None),
            EndedKind::StopRequested
        );
        for reason in [
            InterruptReason::BudgetExhausted,
            InterruptReason::BudgetIncomplete,
            InterruptReason::WakeLimit,
            InterruptReason::AutoTurnLimit,
            InterruptReason::GoalLoop,
        ] {
            assert_eq!(
                ended_kind(RunStatus::Interrupted, Some(reason), None),
                EndedKind::Braked,
                "{reason:?} 应归为刹车"
            );
        }
        for reason in [
            InterruptReason::ConvergeDeadline,
            InterruptReason::DiscoveryIncomplete,
            InterruptReason::OwnershipConflict,
            InterruptReason::WakeUnknown,
            InterruptReason::WakeFailed,
            InterruptReason::GoalInactive,
            InterruptReason::RootNoDirectInput,
            InterruptReason::Abandoned,
            InterruptReason::SubagentsUnfinished,
            InterruptReason::ClientDisconnected,
            InterruptReason::BrokerLost,
            InterruptReason::StallTimeout,
            InterruptReason::UpstreamAccessError,
        ] {
            assert_eq!(
                ended_kind(RunStatus::Interrupted, Some(reason), None),
                EndedKind::Interrupted,
                "{reason:?} 应归为中断"
            );
        }
        assert_eq!(
            ended_kind(RunStatus::Interrupted, None, None),
            EndedKind::Interrupted
        );
        assert_eq!(
            ended_kind(RunStatus::Completed, Some(InterruptReason::Stop), None),
            EndedKind::Completed
        );
    }

    #[test]
    fn 停止没确认时不论原因都不说已停止或已结束() {
        use InterruptReason as R;
        for (status, reason, result) in [
            (RunStatus::Interrupted, Some(R::Stop), "已要求停止"),
            (RunStatus::Interrupted, Some(R::BudgetExhausted), "刹车"),
            (RunStatus::Interrupted, Some(R::GoalLoop), "刹车"),
            (RunStatus::Interrupted, Some(R::StallTimeout), "中断"),
            (RunStatus::Interrupted, Some(R::Abandoned), "中断"),
            (RunStatus::Failed, None, "失败"),
            (RunStatus::GoalBlocked, None, "目标受阻"),
        ] {
            let kind = ended_kind(status, reason, Some(StopOutcome::Unconfirmed));
            assert_eq!(
                render_ended("abc123", kind, true),
                format!("[cxb] 线程 abc123 还没确认停下，可能还在跑（{result}）。查看情况：cxb show abc123")
            );
        }
        let kind = |stop| ended_kind(RunStatus::Interrupted, Some(R::Stop), stop);
        assert_eq!(kind(Some(StopOutcome::Confirmed)), EndedKind::Stopped);
        assert_eq!(kind(None), EndedKind::StopRequested);
    }

    #[test]
    fn 终态正文逐类使用固定中文模板() {
        let cases = [
            (EndedKind::Completed, "完成"),
            (EndedKind::Failed, "失败"),
            (EndedKind::GoalBlocked, "目标受阻"),
            (EndedKind::Stopped, "已停止"),
            (EndedKind::StopRequested, "已要求停止"),
            (EndedKind::Braked, "刹车"),
            (EndedKind::Interrupted, "中断"),
        ];
        for (kind, result) in cases {
            assert_eq!(
                render_ended("abc123", kind, false),
                format!("[cxb] 线程 abc123 运行已结束：{result}。查看结果：cxb show abc123")
            );
        }
    }

    #[test]
    fn 待答正文合并计数且只列非零项() {
        assert_eq!(
            render_pending(
                "abc123",
                &PendingCounts {
                    approval: 1,
                    question: 1,
                    mcp: 0,
                    guardian: 0,
                },
            ),
            "[cxb] 线程 abc123 有 2 个待答事项（审批 1、提问 1）。查看：cxb inbox"
        );
        assert_eq!(
            render_pending(
                "z9",
                &PendingCounts {
                    approval: 0,
                    question: 0,
                    mcp: 2,
                    guardian: 3,
                },
            ),
            "[cxb] 线程 z9 有 5 个待答事项（MCP 2、Guardian 3）。查看：cxb inbox"
        );
        assert_eq!(
            render_pending(
                "q",
                &PendingCounts {
                    approval: 4,
                    question: 0,
                    mcp: 0,
                    guardian: 0,
                },
            ),
            "[cxb] 线程 q 有 4 个待答事项（审批 4）。查看：cxb inbox"
        );
        assert_eq!(
            render_pending(
                "q",
                &PendingCounts {
                    approval: 0,
                    question: 2,
                    mcp: 0,
                    guardian: 0,
                },
            ),
            "[cxb] 线程 q 有 2 个待答事项（提问 2）。查看：cxb inbox"
        );
        assert_eq!(
            render_pending(
                "q",
                &PendingCounts {
                    approval: 0,
                    question: 0,
                    mcp: 1,
                    guardian: 0,
                },
            ),
            "[cxb] 线程 q 有 1 个待答事项（MCP 1）。查看：cxb inbox"
        );
        assert_eq!(
            render_pending(
                "q",
                &PendingCounts {
                    approval: 0,
                    question: 0,
                    mcp: 0,
                    guardian: 1,
                },
            ),
            "[cxb] 线程 q 有 1 个待答事项（Guardian 1）。查看：cxb inbox"
        );
    }

    #[test]
    fn 待答正文保留空计数形状且总数不溢出() {
        assert_eq!(
            render_pending(
                "zero",
                &PendingCounts {
                    approval: 0,
                    question: 0,
                    mcp: 0,
                    guardian: 0,
                },
            ),
            "[cxb] 线程 zero 有 0 个待答事项（）。查看：cxb inbox"
        );
        let full = render_pending(
            "max",
            &PendingCounts {
                approval: u32::MAX,
                question: u32::MAX,
                mcp: u32::MAX,
                guardian: u32::MAX,
            },
        );
        assert!(full.contains("有 17179869180 个待答事项"));
    }
}
