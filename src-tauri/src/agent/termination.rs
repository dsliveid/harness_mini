//! 运行终止语义归一（Termination Semantics）
//!
//! ## 为什么需要这一层
//! 历史上 `RunOutcome` 只有 `Done | Failed` 两态，于是「模型说了一句过程性叙述」与
//! 「真的交付了」在类型上不可区分，「30 秒退避重试能救的瞬态故障」与「配置错误必须立刻停下」
//! 也无法区分。结果是 15+ 处散落的 `return (RunOutcome::Failed, ...)`，每新增一种结束情形
//! 就得再抄一遍分支。
//!
//! 本模块把「run 为什么结束」收敛为**单一领域模型**：
//! - [`TerminationReason`]：结束的**业务原因**（可持久化、可展示、可归因）
//! - [`RunTermination`]：原因 + 可恢复性 + 映射后的 [`RunOutcome`]
//! - [`RunTermination::into_cause_str`]：与既有 `session_kv.termination_cause` 存储通道
//!   **完全兼容**（`user_stop` / `step_limit` / `parent_stopped` 字符串值保持不变），
//!   因此不需要迁移任何历史数据。
//!
//! 配套策略表在 [`super::recovery`]，交付判定在 [`super::delivery`]。

use super::RunOutcome;

/// session_kv 中的终止原因键；键不存在 = 非终止性结束（completed / failed / interrupted 等原有语义）
pub const TERMINATION_CAUSE_KEY: &str = "termination_cause";
/// 达到运行步数预算且未追加步数（唯一出口：run_loop 循环末尾的 max_steps 收尾分支）
pub const TERMINATION_CAUSE_STEP_LIMIT: &str = "step_limit";
/// 用户直接停止该会话（唯一出口：commands::stop_run）
pub const TERMINATION_CAUSE_USER_STOP: &str = "user_stop";
/// 随父会话级联停止所致（唯一出口：stop_session_ext 的 cascade 子会话分支）
pub const TERMINATION_CAUSE_PARENT_STOPPED: &str = "parent_stopped";

/// 「run 为什么结束」的唯一领域模型。
///
/// 注意与 `RunOutcome` 的分工：
/// - `RunOutcome` 是**存储层状态**（写入 `runs.status`，值域必须是 `done` / `failed`，不可扩张）；
/// - `TerminationReason` 是**业务语义**（比 `RunOutcome` 更细，供告警、未读标记、前端提示、归因展示）。
///
/// 二者的映射规则见 [`RunTermination::outcome`]。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TerminationReason {
    /// 真正交付：有交付物（写入文件 / 更新计划 / 子任务报告 / 待办全部收敛）
    Delivered,
    /// 模型返回空 completion（content / reasoning / tool_calls 全空）
    EmptyResponse,
    /// 纯文本但未交付（模型说了句过程性叙述就停手；历史表现为「假交付」）
    StalledTextReply,
    /// 步数预算耗尽且未追加步数
    StepBudgetExhausted,
    /// 用户主动停止
    UserStopped,
    /// 随父会话级联停止
    ParentStopped,
    /// 工具执行被中止（含用户手动关闭控制台进程）
    ToolAborted,
    /// LLM 传输层故障（网络中断、5xx、解码失败、超时）
    LlmTransport,
    /// 不可恢复的致命错误（配置缺失、数据库故障、工作区不存在等）
    Fatal,
}

impl TerminationReason {
    /// 持久化字符串；与历史值域严格兼容，新增变体只增不改。
    pub fn as_str(self) -> &'static str {
        match self {
            TerminationReason::Delivered => "delivered",
            TerminationReason::EmptyResponse => "empty_response",
            TerminationReason::StalledTextReply => "stalled_text_reply",
            TerminationReason::StepBudgetExhausted => TERMINATION_CAUSE_STEP_LIMIT,
            TerminationReason::UserStopped => TERMINATION_CAUSE_USER_STOP,
            TerminationReason::ParentStopped => TERMINATION_CAUSE_PARENT_STOPPED,
            TerminationReason::ToolAborted => "tool_aborted",
            TerminationReason::LlmTransport => "llm_transport",
            TerminationReason::Fatal => "fatal",
        }
    }

    /// 供前端/未读徽标展示的中文短语（单一来源，避免多处硬编码提示语漂移）。
    pub fn label(self) -> &'static str {
        match self {
            TerminationReason::Delivered => "已完成交付",
            TerminationReason::EmptyResponse => "模型返回空回复（已自动重试）",
            TerminationReason::StalledTextReply => "模型中途停手（已提示续跑）",
            TerminationReason::StepBudgetExhausted => "达到步数上限",
            TerminationReason::UserStopped => "已手动停止",
            TerminationReason::ParentStopped => "父会话停止，已级联中止",
            TerminationReason::ToolAborted => "控制台进程已被中止",
            TerminationReason::LlmTransport => "模型连接中断（已自动重试）",
            TerminationReason::Fatal => "运行故障",
        }
    }
}

/// 终止结论：业务原因 + 可恢复性 + 存储层 outcome。
///
/// **唯一构造入口**就是下列三个关联函数——所有原 `return (RunOutcome::Failed, ...)`
/// 都应当经由它们返回，这样「Failed 出现在哪些分支、各自什么原因」永远可枚举、可审计。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RunTermination {
    reason: TerminationReason,
    recoverable: bool,
}

impl RunTermination {
    /// 一次正常交付的结束。
    pub fn delivered() -> Self {
        Self { reason: TerminationReason::Delivered, recoverable: false }
    }

    /// 可恢复性结束：调用方**应先尝试** [`super::recovery::recovery_for`] 给出的动作，
    /// 只有动作表判定为 `StopRun` 时，才真正落库为 failed。
    pub fn recoverable(reason: TerminationReason) -> Self {
        Self { reason, recoverable: true }
    }

    /// 不可恢复结束：直接终止本 run，不做任何重试。
    pub fn fatal(reason: TerminationReason) -> Self {
        Self { reason, recoverable: false }
    }

    pub fn reason(self) -> TerminationReason {
        self.reason
    }

    /// 该结束是否允许尝试恢复动作（重试 / 续跑）。
    pub fn is_recoverable(self) -> bool {
        self.recoverable
    }

    /// 映射到存储层 `runs.status`。
    ///
    /// 关键设计：只有 [`TerminationReason::Fatal`] 与 [`TerminationReason::LlmTransport`]
    /// 落 `failed`（配置/网络真故障，用户需要看到红叉）；
    /// 其余「业务性停止」一律落 `done`，其真实语义通过 `termination_cause` 承载——
    /// 这与既有语义完全一致（`step_limit` 在历史上也是 outcome=Done + cause 标记，
    /// 见 `run_loop` 中子任务护栏那段注释）。
    pub fn outcome(self) -> RunOutcome {
        match self.reason {
            TerminationReason::Fatal | TerminationReason::LlmTransport => RunOutcome::Failed,
            _ => RunOutcome::Done,
        }
    }

    /// 需要写入 `session_kv.termination_cause` 的字符串。
    ///
    /// 返回 `None` 表示「非终止性结束」，**不得**写入 session_kv——否则
    /// `termination_cause` 会被 `Delivered` 这种噪音值污染，破坏
    /// `wait_subagents` 依赖「键不存在 = 非终止性结束」的判定。
    pub fn termination_cause(self) -> Option<&'static str> {
        match self.reason {
            TerminationReason::Delivered => None,
            other => Some(other.as_str()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivered_maps_to_done_and_no_cause() {
        let t = RunTermination::delivered();
        assert_eq!(t.outcome(), RunOutcome::Done);
        assert_eq!(t.termination_cause(), None);
        assert!(!t.is_recoverable());
    }

    #[test]
    fn fatal_and_transport_map_to_failed() {
        assert_eq!(RunTermination::fatal(TerminationReason::Fatal).outcome(), RunOutcome::Failed);
        assert_eq!(
            RunTermination::recoverable(TerminationReason::LlmTransport).outcome(),
            RunOutcome::Failed
        );
    }

    #[test]
    fn business_stops_keep_done_outcome_with_cause() {
        for r in [
            TerminationReason::StepBudgetExhausted,
            TerminationReason::UserStopped,
            TerminationReason::ParentStopped,
            TerminationReason::StalledTextReply,
            TerminationReason::EmptyResponse,
            TerminationReason::ToolAborted,
        ] {
            let t = RunTermination::fatal(r);
            assert_eq!(t.outcome(), RunOutcome::Done, "reason {:?} 不应落 failed", r);
            assert_eq!(t.termination_cause(), Some(r.as_str()));
        }
    }

    #[test]
    fn cause_strings_stay_backward_compatible() {
        // 历史值域被 wait_subagents / tray_badge / 前端未读黄点直接消费，严禁改名
        assert_eq!(TerminationReason::StepBudgetExhausted.as_str(), "step_limit");
        assert_eq!(TerminationReason::UserStopped.as_str(), "user_stop");
        assert_eq!(TerminationReason::ParentStopped.as_str(), "parent_stopped");
        assert_eq!(TERMINATION_CAUSE_KEY, "termination_cause");
    }

    #[test]
    fn every_reason_has_non_empty_label() {
        for r in [
            TerminationReason::Delivered,
            TerminationReason::EmptyResponse,
            TerminationReason::StalledTextReply,
            TerminationReason::StepBudgetExhausted,
            TerminationReason::UserStopped,
            TerminationReason::ParentStopped,
            TerminationReason::ToolAborted,
            TerminationReason::LlmTransport,
            TerminationReason::Fatal,
        ] {
            assert!(!r.label().is_empty(), "reason {:?} 缺中文标签", r);
        }
    }
}
