//! 工具输出入库折叠策略表 —— 全项目唯一真源。
//!
//! ## 为什么要有这张表
//!
//! 折叠预算原先以内联魔数散落在 `context/ingress_normalizer.rs` 的 match 分支里
//! （4000/2000/1200、3500/30、32000/16000、12000/11000、8000/5000 …）。
//! 策略与数据耦合在同一处，无法被集中审视，也无法被单测覆盖，
//! 于是 `load_browser_flow` 分支上线即崩却不掉任何测试。
//!
//! 现在：**工具名只出现在这张表里**。新增工具 = 加一行；
//! 折叠逻辑本身不许再出现在业务代码里。

use crate::text::clip::char_len;

/// 折叠形态 —— 决定「工具结果是否可重取」，是本项目最关键的一个分类维度。
///
/// 之所以要把它和预算正交拆开：预算回答「裁多少」，形态回答「能不能裁」。
/// 把两者混在一个 match 分支里，就会出现「对不可重取的 browser DOM 套用可重取工具的
/// 折叠策略」——切掉即永久销毁（入库折叠是全链路唯一折叠，
/// `message_stream.rs::assemble_execution_context_with_vision` 逐字注入、零折叠，已核实）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldKind {
    /// 可重取：折叠后 agent 能通过 `offset_line` / `max_lines` 或重新调用工具补回细节。
    /// `read_file` / `grep` / `run_command` / `list_dir` / `glob` 属此类。
    ReFetchable,
    /// 不可重取：重跑等价于重做一次带副作用的交互（如浏览器点击、页面导航），
    /// 或压根无法从 agent 侧重新取回。折叠即永久销毁信息。
    ///
    /// ⚠️ 阶段 4b 才把 `browser_*` 迁入本形态（改为入库全量落盘 + 头部锚点引用）。
    /// 当前 `kind_for` 对所有工具返回 `ReFetchable`，即与引入本枚举前行为完全一致。
    NonReFetchable,
}

/// 单个工具的折叠策略。
///
/// 所有预算字段均为**字符数**（不是字节数）。门限比较必须用 [`char_len`]，
/// 否则中文内容会提前约 3 倍触发折叠。
#[derive(Debug, Clone, Copy)]
pub struct FoldPolicy {
    /// 触发折叠的字符数门限；`0` 表示本策略不按字符门限折叠。
    pub budget_chars: usize,
    /// 触发折叠的行数门限；`0` 表示不按行折叠。
    pub budget_lines: usize,
    /// 折叠后保留的头部字符数。
    pub head_chars: usize,
    /// 折叠后保留的尾部字符数；`0` 表示只保留头部。
    pub tail_chars: usize,
    /// 折叠后保留的头部行数（行折叠形态专用）。
    pub keep_lines: usize,
    /// 折叠标记文案，插入在首尾之间。承载对 agent 的动作指引，务必保留。
    pub marker: &'static str,
}

impl FoldPolicy {
    /// 头部折叠形态（`run_command` / `read_file` / `browser_*`）。
    const fn head_tail(
        budget_chars: usize,
        head_chars: usize,
        tail_chars: usize,
        marker: &'static str,
    ) -> Self {
        Self { budget_chars, budget_lines: 0, head_chars, tail_chars, keep_lines: 0, marker }
    }

    /// 行折叠形态（`grep` / `list_dir` / `glob`）。
    const fn by_lines(
        budget_chars: usize,
        budget_lines: usize,
        keep_lines: usize,
        marker: &'static str,
    ) -> Self {
        Self { budget_chars, budget_lines, head_chars: 0, tail_chars: 0, keep_lines, marker }
    }
}

// ─────────────────────────── 策略常量（数值原样搬运自 ingress_normalizer） ───────────────────────────

/// `run_command`：超 4000 字符时保留头 2000 + 尾 1200。
pub const RUN_COMMAND: FoldPolicy = FoldPolicy::head_tail(
    4000,
    2000,
    1200,
    "\n\n...[执行输出过长，已在入库时安全收敛（保留首尾核心，原始共 {chars} 字符）]...\n\n",
);

/// `grep`：超 40 行或 3500 字符时保留前 30 行。
pub const GREP: FoldPolicy = FoldPolicy::by_lines(
    3500,
    40,
    30,
    "\n\n...[grep 搜索命中项较多（共 {lines} 行，{chars} 字符），已收敛保留前 30 行核心命中]...",
);

/// `read_file`：超 `TOOL_RESULT_LIMIT`（64KB）时保留前 32000 + 尾 16000 字符。
pub const READ_FILE: FoldPolicy = FoldPolicy::head_tail(
    crate::models::TOOL_RESULT_LIMIT,
    32000,
    16000,
    "\n\n...[文件内容过长（共 {chars} 字符），已在入库时安全收敛首尾关键段落。需阅读特定区域请指定 offset_line 与 max_lines]...\n\n",
);

/// `list_dir` / `glob`：超 50 行或 3500 字符时保留前 40 项。
pub const LIST_DIR: FoldPolicy = FoldPolicy::by_lines(
    3500,
    50,
    40,
    "\n\n...[文件清单项数较多（共 {lines} 项，{chars} 字符），已收敛保留前 40 项]...",
);

/// `load_browser_flow`：超 12000 字符时保留前 11000 字符。
///
/// 流程文档自带「回放 steps + 避坑 + 完整正文」，steps 与避坑在最前面，
/// 因此只截尾部完整正文，绝不截掉可回放的 steps。
pub const LOAD_BROWSER_FLOW: FoldPolicy = FoldPolicy::head_tail(
    12000,
    11000,
    0,
    "\n\n...[流程文档正文过长，已收敛保留前 11000 字符（回放 steps 与避坑清单已在其中）]...",
);

/// `browser_interact` / `browser_batch` / `browser_navigate`：超 8000 字符时保留前 5000 字符。
pub const BROWSER: FoldPolicy = FoldPolicy::head_tail(
    8000,
    5000,
    0,
    "\n\n...[浏览器渲染页面元素较多，已入库定型截断前 5000 字符]...",
);

/// 按工具名裁决折叠形态 —— **阶段 4b 的唯一接入点，也是唯一回滚点**。
///
/// 与 [`policy_for`] 正交：本函数回答「能不能裁」，`policy_for` 回答「裁多少」。
///
/// ## 当前状态（4b 已启用）
///
/// `browser_navigate` / `browser_interact` / `browser_batch` / `load_browser_flow`
/// 判定为 [`FoldKind::NonReFetchable`]：入库时额外落盘全量副本并附加引用行，
/// 使被折叠切掉的内容从「永久销毁」变为「可 read_file 补取」。
///
/// 其余工具仍为 [`FoldKind::ReFetchable`]，折叠行为与 4a 逐字节一致。
///
/// ## 回滚方式
///
/// 把本函数改回恒返回 `FoldKind::ReFetchable`，即整体退回 4a 行为，
/// `tool_output_archive` 成为死代码。这是一行回滚。
///
/// ## 为什么不能按 `policy_for().is_some()` 推导
///
/// 命中策略表 ≠ 可重取。`browser_*` 也在策略表里（有预算），但结果不可重取。
/// 两个维度必须独立表达。
pub fn kind_for(tool: &str) -> FoldKind {
    match tool {
        // 重跑等价于重做一次带副作用的交互，页面状态可能已变，agent 无法原样补取
        "browser_navigate" | "browser_interact" | "browser_batch" => FoldKind::NonReFetchable,
        // 磁盘有原件但 agent 不知路径，且切割点是 steps 之后的正文
        "load_browser_flow" => FoldKind::NonReFetchable,
        _ => FoldKind::ReFetchable,
    }
}

/// 按工具名查策略。返回 `None` 表示该工具输出原样入库、不做任何折叠。
///
/// ⚠️ 这是**唯一**允许出现工具名的地方。业务代码不得再按工具名分支写折叠逻辑。
pub fn policy_for(tool: &str) -> Option<FoldPolicy> {
    match tool {
        "run_command" => Some(RUN_COMMAND),
        "grep" => Some(GREP),
        "read_file" => Some(READ_FILE),
        "list_dir" | "glob" => Some(LIST_DIR),
        "load_browser_flow" => Some(LOAD_BROWSER_FLOW),
        "browser_interact" | "browser_open" | "browser_batch" | "browser_navigate" => Some(BROWSER),
        _ => None,
    }
}

impl FoldPolicy {
    /// 输出是否需要折叠。
    ///
    /// 门限比较全部走字符/行计数，绝不使用 `str::len()` 的字节数。
    /// 门限值为 `0` 表示该维度未启用（**不是**「超过 0 即折叠」）。
    pub fn should_fold(&self, raw: &str) -> bool {
        let exceeds_chars = self.budget_chars > 0 && char_len(raw) > self.budget_chars;
        let exceeds_lines = self.budget_lines > 0 && raw.lines().count() > self.budget_lines;
        exceeds_chars || exceeds_lines
    }

    /// 渲染 marker 文案（替换 `{chars}` / `{lines}` 占位）。
    pub fn render_marker(&self, chars: usize, lines: usize) -> String {
        self.marker
            .replace("{chars}", &chars.to_string())
            .replace("{lines}", &lines.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_for_known_tools() {
        for t in [
            "run_command",
            "grep",
            "read_file",
            "list_dir",
            "glob",
            "load_browser_flow",
            "browser_interact",
            "browser_open",
            "browser_batch",
            "browser_navigate",
        ] {
            assert!(policy_for(t).is_some(), "工具 {t} 必须命中策略表");
        }
    }

    #[test]
    fn policy_for_unknown_tool_is_none() {
        // 未登记工具必须原样入库（None），不得静默套用某个默认预算
        assert!(policy_for("write_file").is_none());
        assert!(policy_for("read_memory").is_none());
        assert!(policy_for("call_extended_tool").is_none());
    }

    #[test]
    fn load_browser_flow_preserves_head_and_never_truncates_tail() {
        let p = policy_for("load_browser_flow").unwrap();
        assert_eq!(p.head_chars, 11000);
        assert_eq!(p.tail_chars, 0, "尾部不保留，避免把 steps 之后的正文挤进预算");
    }

    #[test]
    fn should_fold_uses_char_count_not_bytes() {
        let p = policy_for("load_browser_flow").unwrap();
        // 5000 个汉字 = 15000 字节但只有 5000 字符：旧代码会误折叠，新代码不应折叠
        let chinese = "即".repeat(5000);
        assert!(chinese.len() > 12000, "字节数确实超过门限");
        assert_eq!(char_len(&chinese), 5000);
        assert!(!p.should_fold(&chinese), "字符数未超门限就不应折叠");

        // 12001 个字符才该折叠
        let long = "即".repeat(12001);
        assert!(p.should_fold(&long));
    }

    #[test]
    fn should_fold_respects_line_budget() {
        let p = policy_for("grep").unwrap();
        let mut few_lines_but_long = "x".repeat(4000);
        assert!(p.should_fold(&few_lines_but_long), "超字符门限应折叠");
        few_lines_but_long = (0..41).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
        assert!(p.should_fold(&few_lines_but_long), "超行门限应折叠");
    }

    #[test]
    fn marker_placeholders_render() {
        let p = policy_for("grep").unwrap();
        let rendered = p.render_marker(3500, 42);
        assert!(rendered.contains("42 行"));
        assert!(rendered.contains("3500 字符"));
        assert!(!rendered.contains("{chars}"));
        assert!(!rendered.contains("{lines}"));
    }

    // ─────────────────── 折叠形态裁决点 ───────────────────

    /// 4b 后的期望形态：不可重取工具必须被判为 `NonReFetchable`。
    ///
    /// 这条断言同时是**回滚检查点**：若有人把 `kind_for` 改回全 `ReFetchable`
    /// 作临时回滚，这条会变红（属预期，回滚时需一并调整本断言）。
    #[test]
    fn kind_for_marks_non_refetchable_tools() {
        for t in ["browser_navigate", "browser_interact", "browser_batch", "load_browser_flow"] {
            assert_eq!(
                kind_for(t),
                FoldKind::NonReFetchable,
                "{t} 结果不可重取，必须归档；否则折叠即永久销毁"
            );
        }
        assert_eq!(kind_for("browser_open"), FoldKind::ReFetchable);
    }

    /// 可重取工具必须保持 `ReFetchable`（折叠行为与 4a 逐字节一致）。
    #[test]
    fn kind_for_keeps_refetchable_tools() {
        for t in [
            "run_command",
            "grep",
            "read_file",
            "list_dir",
            "glob",
            "write_file",
            "todo",
            "create_plan",
        ] {
            assert_eq!(kind_for(t), FoldKind::ReFetchable, "{t} 可重取，无需归档");
        }
    }

    /// `kind_for` 与 `policy_for` 必须正交：命中策略表不代表不可重取。
    #[test]
    fn kind_and_policy_are_orthogonal() {
        // browser_open 有预算（命中策略表）但仍可重取
        assert!(policy_for("browser_open").is_some());
        assert_eq!(kind_for("browser_open"), FoldKind::ReFetchable);
        // 未命中策略表的工具同样有形态判定，不得 panic 或返回 None
        assert!(policy_for("write_file").is_none());
        assert_eq!(kind_for("write_file"), FoldKind::ReFetchable);
    }
}
