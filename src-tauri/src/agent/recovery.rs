//! 运行恢复策略表（Recovery Policy）
//!
//! ## 设计意图：把「出错后怎么办」从分散分支收敛成一张可读的表
//! 历史实现的恢复逻辑散落三处：流式重试环内联的 attempt 判断（原 `agent.rs:2086`）、
//! 空回复分支里就地 `emit_error + return Failed`（原 `agent.rs:2133`）、
//! 以及根本没有的「假交付续跑」。新增一种故障就得再插一个 if。
//!
//! 本模块用**单一纯函数** [`recovery_for`] 把「终止原因 + 已尝试次数」映射为动作：
//! - [`RecoveryAction::RetrySameStep`]：同一步内退避重发（不消耗用户输入）
//! - [`RecoveryAction::ContinueWithNudge`]：注入续跑提示后 `continue`（等价一次自动续跑）
//! - [`RecoveryAction::StopRun`]：真正终止本 run
//!
//! 调用方只需 `match` 三个分支，新增故障类型只需在表格里加一行。

use super::termination::TerminationReason;

/// 恢复动作。由 [`recovery_for`] 唯一产出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// 同一步内重发请求，先退避指定毫秒
    RetrySameStep { backoff_ms: u64 },
    /// 注入续跑提示并继续循环（已把提示落库为一条 user 消息，可被模型看到）
    ContinueWithNudge,
    /// 停止本 run
    StopRun,
}

/// 瞬态故障的最大自动重试次数（不含首次尝试）。
pub const MAX_TRANSIENT_RETRIES: u32 = 2;
/// 中途停手（假交付）的最大自动续跑次数。
pub const MAX_NUDGE_CONTINUATIONS: u32 = 2;

/// 重试退避基数（毫秒）；第 n 次重试等待 `base * 2^(n-1)`。
const BACKOFF_BASE_MS: u64 = 800;

/// 恢复策略表的唯一入口（纯函数）。
///
/// `attempt` 为**已经失败过的次数**（首次失败时传 1）。
pub fn recovery_for(reason: TerminationReason, attempt: u32) -> RecoveryAction {
    match reason {
        // 瞬态 LLM 故障：退避重发，超过上限才停
        TerminationReason::LlmTransport | TerminationReason::EmptyResponse => {
            if attempt <= MAX_TRANSIENT_RETRIES {
                RecoveryAction::RetrySameStep { backoff_ms: backoff_for(attempt) }
            } else {
                RecoveryAction::StopRun
            }
        }
        // 假交付/中途停手：注入续跑提示，超过上限才停
        TerminationReason::StalledTextReply => {
            if attempt <= MAX_NUDGE_CONTINUATIONS {
                RecoveryAction::ContinueWithNudge
            } else {
                RecoveryAction::StopRun
            }
        }
        // 业务性停止与致命错误：一律不恢复
        TerminationReason::Delivered
        | TerminationReason::StepBudgetExhausted
        | TerminationReason::UserStopped
        | TerminationReason::ParentStopped
        | TerminationReason::ToolAborted
        | TerminationReason::Fatal => RecoveryAction::StopRun,
    }
}

/// 指数退避：800ms / 1600ms / 3200ms ...（上限 8 次，避免溢出）
fn backoff_for(attempt: u32) -> u64 {
    let exp = attempt.saturating_sub(1).min(8);
    BACKOFF_BASE_MS * (1u64 << exp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_response_retries_with_backoff_then_stops() {
        assert_eq!(
            recovery_for(TerminationReason::EmptyResponse, 1),
            RecoveryAction::RetrySameStep { backoff_ms: 800 }
        );
        assert_eq!(
            recovery_for(TerminationReason::EmptyResponse, 2),
            RecoveryAction::RetrySameStep { backoff_ms: 1600 }
        );
        assert_eq!(
            recovery_for(TerminationReason::EmptyResponse, 3),
            RecoveryAction::StopRun
        );
    }

    #[test]
    fn transport_failure_shares_the_transient_policy() {
        assert_eq!(
            recovery_for(TerminationReason::LlmTransport, 1),
            RecoveryAction::RetrySameStep { backoff_ms: 800 }
        );
        assert_eq!(recovery_for(TerminationReason::LlmTransport, 5), RecoveryAction::StopRun);
    }

    #[test]
    fn stalled_text_reply_gets_nudge_up_to_limit() {
        assert_eq!(
            recovery_for(TerminationReason::StalledTextReply, 1),
            RecoveryAction::ContinueWithNudge
        );
        assert_eq!(
            recovery_for(TerminationReason::StalledTextReply, 2),
            RecoveryAction::ContinueWithNudge
        );
        assert_eq!(recovery_for(TerminationReason::StalledTextReply, 3), RecoveryAction::StopRun);
    }

    #[test]
    fn business_stops_never_recover() {
        for r in [
            TerminationReason::StepBudgetExhausted,
            TerminationReason::UserStopped,
            TerminationReason::ParentStopped,
            TerminationReason::ToolAborted,
            TerminationReason::Fatal,
            TerminationReason::Delivered,
        ] {
            assert_eq!(
                recovery_for(r, 1),
                RecoveryAction::StopRun,
                "reason {:?} 不应触发恢复",
                r
            );
        }
    }

    #[test]
    fn backoff_grows_monotonically_and_is_capped() {
        let mut prev = 0u64;
        for a in 1..=6u32 {
            let v = backoff_for(a);
            assert!(v > prev, "退避必须单调递增");
            prev = v;
        }
        // 极端输入不 panic、不溢出
        assert_eq!(backoff_for(1000), BACKOFF_BASE_MS * (1u64 << 8));
    }
}
