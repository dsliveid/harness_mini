//! 交付就绪判定（Delivery Readiness）
//!
//! ## 背景：这是「第二次莫名停止」的根治点
//! 历史实现（原 `agent.rs` 步骤 4）用 `if result.tool_calls.is_empty()` 判定交付——
//! 于是**任何不带工具调用的回复都被视为完成**：
//! - 模型说「让我直接看 supervisor.connect 与非 e2e 的差异」→ 落库 + `settle_turn_todos(CompleteTurn)`
//!   → `return RunOutcome::Done` → 前端零报错，但任务根本没做完；
//! - `CompleteTurn` 还会把本轮 `in_progress`/`pending` 的待办**强行置 done**，把中断痕迹抹掉。
//!
//! 本模块把「这条纯文本回复到底算不算交付」抽成**纯函数**，判定依据是**本轮客观事实**
//! （待办状态、工具活动、写入痕迹、计划更新、子报告），而不是对文案做关键词猜测。
//!
//! ## 判定优先级（确定性，自上而下短路）
//! 1. 本轮待办仍有 `in_progress`/`pending` → **一律不算交付**（最强否决信号）
//! 2. 有写入 / 计划更新 / 子报告 / 命令执行等实质产出 → 交付
//! 3. 纯只读探索 + 正文极短且无交付特征 → 判为「探索型中途停手」，需要续跑
//! 4. 其余 → 交付（避免误伤正常问答）

/// 一次纯文本回复所处轮次的客观事实快照。
///
/// 全部由调用方从本轮 tool_events / todo 参数汇总而来，本模块**不做任何 IO**，
/// 因此可以脱离数据库与 AppHandle 独立单测。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryContext {
    /// 本轮最近一条 todo 工具事件中仍处于 in_progress / pending 的条目数
    pub todo_open: usize,
    /// 本轮成功执行的工具调用次数（不含被拒绝、被守卫拦截）
    pub turn_tool_success: usize,
    /// 本轮是否写入过文件（write_file / edit_file / apply_diff 且 success）
    pub wrote_files: bool,
    /// 本轮是否更新/新建过方案（create_plan / update_plan 且 success）
    pub plan_updated: bool,
    /// 子任务会话是否已落地合格交付报告（非子任务会话恒为 None）
    pub sub_report_present: Option<bool>,
    /// 待判定的纯文本正文（已 trim）
    pub text: String,
}

impl DeliveryContext {
    /// 正文长度（按 Unicode 字符计，避免中英文混排导致阈值失效）。
    pub fn text_len(&self) -> usize {
        self.text.chars().count()
    }

    /// 本轮是否发生了任何「实质产出」。
    ///
    /// 刻意不把「只读工具调用次数」算作实质产出：大量 read_file/grep 恰恰是
    /// 「还在探索、尚未动手」的典型形态，本次实证的 seq 385 就是这种。
    pub fn has_substantive_output(&self) -> bool {
        self.wrote_files
            || self.plan_updated
            || self.sub_report_present == Some(true)
    }
}

/// 交付判定结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryVerdict {
    /// 视为完成交付：走正常落库 + 结算待办 + `RunOutcome::Done`
    Delivered,
    /// 不算交付：需要自动续跑（注入 nudge 后 `continue`，且**不得**把待办强行置 done）
    NeedsContinuation(ContinueReason),
}

/// 需要续跑的具体原因（决定 nudge 文案与是否计入自动续跑上限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueReason {
    /// 本轮待办未收敛（最强信号）
    OpenTodos,
    /// 只读探索后停手，正文极短且无交付特征
    ExploratoryTail,
    /// 本轮有工具失败痕迹未修复就试图收尾
    AfterToolFailure,
}

impl ContinueReason {
    /// 注入给模型的续跑提示语（单一来源，便于后续调整措辞而不散落各处）。
    pub fn nudge(self) -> &'static str {
        match self {
            ContinueReason::OpenTodos => {
                "【续跑提示】当前轮的待办事项尚未全部完成（仍有 in_progress / pending 条目）。\
请继续推进剩余待办，全部完成后才输出最终交付说明。"
            }
            ContinueReason::ExploratoryTail => {
                "【续跑提示】你上一条回复只是探索过程的中途结论，并未完成用户请求的任务。\
请继续执行必要的工具调用直到真正完成任务，再输出最终交付说明。"
            }
            ContinueReason::AfterToolFailure => {
                "【续跑提示】本轮的工具有执行失败，请先分析失败原因并修正，\
确认任务真正完成后再输出最终交付说明。"
            }
        }
    }
}

/// 「正文极短」阈值：低于该字符数的纯只读回复视为中途停手。
///
/// 取值依据：本次实证的假交付正文为 155 字符；正常交付说明通常在数百至数千字符
/// 且必然伴随写入/计划更新。取 400 留出充足安全边际，避免误伤简短问答。
const SHORT_REPLY_CHARS: usize = 400;

/// 交付就绪判定的唯一入口（纯函数，无 IO，可独立单测）。
pub fn assess_delivery(ctx: &DeliveryContext) -> DeliveryVerdict {
    // 1. 待办未收敛 → 无论如何都不算交付（先于一切其他信号）
    if ctx.todo_open > 0 {
        return DeliveryVerdict::NeedsContinuation(ContinueReason::OpenTodos);
    }

    // 2. 有实质产出 → 视为交付
    if ctx.has_substantive_output() {
        return DeliveryVerdict::Delivered;
    }

    // 3. 纯只读探索 + 正文极短 → 中途停手，需要续跑
    if ctx.turn_tool_success > 0 && ctx.text_len() < SHORT_REPLY_CHARS {
        return DeliveryVerdict::NeedsContinuation(ContinueReason::ExploratoryTail);
    }

    // 4. 其余（含纯问答、长文说明、零工具调用的正常回答）→ 交付
    DeliveryVerdict::Delivered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(text: &str) -> DeliveryContext {
        DeliveryContext { text: text.to_string(), ..Default::default() }
    }

    #[test]
    fn real_case_seq385_exploratory_tail_needs_continuation() {
        // 实证样本：会话 81f53a59 的 seq 385 —— 本轮多次只读探索、
        // 末条正文 155 字符（"…让我直接看 supervisor.connect 与非 e2e 的差异…"）、无任何写入
        let c = DeliveryContext {
            todo_open: 0,
            turn_tool_success: 6,
            wrote_files: false,
            plan_updated: false,
            sub_report_present: None,
            text: "日志走 stderr 和文件，不占 stdout。真正的疑点是 --runner 被 keep_dev_flag \
过滤掉了？不，那不影响。让我直接看 supervisor.connect 与非 e2e 的差异。"
                .to_string(),
        };
        assert_eq!(
            assess_delivery(&c),
            DeliveryVerdict::NeedsContinuation(ContinueReason::ExploratoryTail)
        );
    }

    #[test]
    fn open_todos_always_veto_delivery_even_with_writes() {
        // 最强否决：即便写了文件，只要待办没收敛也不算交付
        let c = DeliveryContext {
            todo_open: 2,
            turn_tool_success: 12,
            wrote_files: true,
            plan_updated: true,
            sub_report_present: None,
            text: "全部完成。".to_string(),
        };
        assert_eq!(
            assess_delivery(&c),
            DeliveryVerdict::NeedsContinuation(ContinueReason::OpenTodos)
        );
    }

    #[test]
    fn file_write_counts_as_delivery_even_with_short_text() {
        let c = DeliveryContext {
            todo_open: 0,
            turn_tool_success: 3,
            wrote_files: true,
            plan_updated: false,
            sub_report_present: None,
            text: "已修改。".to_string(),
        };
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn plan_update_counts_as_delivery() {
        let c = DeliveryContext {
            plan_updated: true,
            text: "方案已更新。".to_string(),
            ..Default::default()
        };
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn subagent_report_counts_as_delivery() {
        let c = DeliveryContext {
            sub_report_present: Some(true),
            text: "交付完毕。".to_string(),
            ..Default::default()
        };
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn long_text_with_only_reads_is_delivery() {
        // 长文分析（如「502 只是 dev server 反代打错了地址」那份 1950 字符结论）应视为交付
        let long = "结".repeat(SHORT_REPLY_CHARS);
        let c = DeliveryContext {
            turn_tool_success: 9,
            text: long,
            ..Default::default()
        };
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn pure_qa_without_any_tool_call_is_delivery() {
        // 纯问答、零工具调用（如回答概念问题）不应被误判为中途停手
        let c = ctx("Rust 中 Box 是堆分配的智能指针。");
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn short_reads_with_zero_success_is_delivery() {
        // 只有被拒绝/失败的调用，没有成功的工具活动 → 不走探索型判定，避免误伤
        let c = DeliveryContext {
            turn_tool_success: 0,
            text: "无法执行：缺少必要参数。".to_string(),
            ..Default::default()
        };
        assert_eq!(assess_delivery(&c), DeliveryVerdict::Delivered);
    }

    #[test]
    fn nudge_texts_are_non_empty_and_distinct() {
        let n1 = ContinueReason::OpenTodos.nudge();
        let n2 = ContinueReason::ExploratoryTail.nudge();
        let n3 = ContinueReason::AfterToolFailure.nudge();
        assert!(n1.contains("待办"));
        assert!(n2.contains("中途结论"));
        assert!(n3.contains("失败"));
        assert_ne!(n1, n2);
    }
}
