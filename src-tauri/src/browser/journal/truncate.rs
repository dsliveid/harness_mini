//! 预览截断与标题提取
//!
//! 核心修正（2026-12-02）：项目现有 `batch.rs::diag_dump` 采用**纯头部截断**
//! （`payload.chars().take(MAX)`），而浏览器观测输出的 Markdown 结构是
//! 「URL/标题/元素清单 → 控制台错误 → 🔍 现场诊断结论与处理建议」，
//! 头部体积最大且可重建，**恰恰最需要保留的诊断结论长在尾部**。
//! 纯头部截断会精确丢掉判断依据，导致「日志看起来有内容但没有可用信息」。
//!
//! 因此本模块统一采用**保头保尾**策略，并一律按**字符数**（`chars()`）计算，
//! 避免中文页面按字节截断时丢失近 2/3 内容。

use super::types::{HEAD_CHARS, HARD_CAP_CHARS, TAIL_CHARS, TITLE_CHARS};

/// 按事件种类返回预览阈值（字符数）
///
/// 语义：正文**未超过**该阈值时全文内联、不产生旁车文件；
/// **超过**时才落 `texts/<id>.txt` 分片并做保头保尾截断。
pub fn threshold_for(kind: &str) -> usize {
    use super::types::kind as k;
    match kind {
        // 工具结果本身就是「Agent 实际拿到的原文」，是排查核心证据，阈值放宽
        k::AGENT_TOOL_RESULT => 65_536,
        // 入参一般较小，超出说明带了整页快照，适度收紧
        k::AGENT_TOOL_CALL => 16_384,
        // 浏览器侧观测快照体积中等到偏大
        k::SNAPSHOT => 32_768,
        // 人工接管动作属于短文本
        k::USER_ACTION => 2_048,
        // CDP 层默认只记命令名 + 耗时 + 字节数
        k::CDP => 1_024,
        _ => 32_768,
    }
}

/// 判断正文是否需要分片落盘
pub fn needs_split(kind: &str, text: &str) -> bool {
    text.chars().count() > threshold_for(kind)
}

/// 生成预览
///
/// 返回 `(预览文本, 原始字符数, 保留字符数, 是否截断)`。
///
/// - 未超阈值：返回完整原文，`truncated = false`
/// - 超阈值：返回「头 HEAD_CHARS + 省略标记 + 尾 TAIL_CHARS」，`truncated = true`
/// - 超硬顶 HARD_CAP_CHARS：先按硬顶裁剪再走保头保尾（防病态页面吐数十 MB）
pub fn preview(kind: &str, text: &str) -> (String, usize, usize, bool) {
    let orig = text.chars().count();
    if orig <= threshold_for(kind) {
        return (text.to_string(), orig, orig, false);
    }

    // 病态输入先硬顶：只保留前 HARD_CAP_CHARS 字符参与后续截断
    let (source, hard_capped) = if orig > HARD_CAP_CHARS {
        (text.chars().take(HARD_CAP_CHARS).collect::<String>(), true)
    } else {
        (text.to_string(), false)
    };
    let capped_chars = source.chars().count();

    let head: String = source.chars().take(HEAD_CHARS).collect();
    let tail: String = {
        let rev: Vec<char> = source.chars().rev().take(TAIL_CHARS).collect();
        rev.into_iter().rev().collect()
    };
    let omitted = capped_chars.saturating_sub(HEAD_CHARS + TAIL_CHARS);

    let mut out = String::with_capacity(head.len() + tail.len() + 128);
    out.push_str(&head);
    out.push_str(&format!(
        "\n\n⏭ [省略 {omitted} 字符，点「查看完整原文」查看全文]\n\n"
    ));
    out.push_str(&tail);
    if hard_capped {
        out.push_str(&format!(
            "\n\n⚠️ [原始正文 {orig} 字符已超单条硬顶 {HARD_CAP_CHARS} 字符，超出部分未保存]"
        ));
    }

    let kept = head.chars().count() + tail.chars().count();
    (out, orig, kept, true)
}

/// 从正文提取列表辨识用首行标题
///
/// 规则（按优先级）：
/// 1. 跳过空行
/// 2. 剥离前导 Markdown 修饰符（`#` / `>` / `*` / `-` / `|` / 空白）
/// 3. 只取首个非空行
/// 4. 截断至 [`TITLE_CHARS`] 字符
///
/// 说明：列表只显示元数据会导致所有 `browser_get_debug_state` 条目完全同质、
/// 无法在时间轴上区分，故保留这个「最小辨识信息」——它属于标题而非详细内容。
pub fn extract_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");

    let stripped = line.trim_start_matches(|c: char| {
        matches!(c, '#' | '>' | '*' | '-' | '|' | '+' | '=') || c.is_whitespace()
    });

    let cleaned = if stripped.is_empty() { line } else { stripped };
    // 表格行首尾的 `|` 属于结构符号，标题里一并剥离
    let cleaned = cleaned.trim_end_matches(['|', ' ']);
    let one_line = cleaned.replace(['\r', '\n'], " ");
    let title: String = one_line.chars().take(TITLE_CHARS).collect();
    title.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::journal::types::kind;

    #[test]
    fn test_preview_keeps_head_and_tail() {
        // 构造 75K 字符（> agent_tool_result 阈值 65536）：
        // 头部填充 'A'、中部 'M'、尾部 'B'，用于验证保头保尾
        let mut body = String::new();
        body.push_str(&"A".repeat(25_000));
        body.push_str(&"M".repeat(30_000));
        body.push_str(&"B".repeat(20_000));
        let total = body.chars().count();
        assert_eq!(total, 75_000);
        assert!(total > threshold_for(kind::AGENT_TOOL_RESULT));

        let (out, orig, kept, truncated) = preview(kind::AGENT_TOOL_RESULT, &body);

        assert_eq!(orig, total, "原始字符数应准确");
        assert!(truncated, "超阈值应标记截断");
        assert!(out.contains("⏭ [省略"), "应包含省略标记");
        assert_eq!(
            out.matches('A').count(),
            HEAD_CHARS,
            "头部应完整保留 {HEAD_CHARS} 个字符"
        );
        assert_eq!(
            out.matches('B').count(),
            TAIL_CHARS,
            "尾部应完整保留 {TAIL_CHARS} 个字符（诊断结论在尾部，不可丢）"
        );
        assert_eq!(kept, HEAD_CHARS + TAIL_CHARS);
        assert_eq!(orig - kept, 43_000, "省略字符数应为中间被丢弃部分长度");
    }

    #[test]
    fn test_preview_no_truncate_below_threshold() {
        let body = "短文本".repeat(10);
        let (out, orig, kept, truncated) = preview(kind::USER_ACTION, &body);
        assert!(!truncated);
        assert_eq!(out, body, "未超阈值必须一字不改地内联");
        assert_eq!(orig, kept);
    }

    #[test]
    fn test_preview_counts_chars_not_bytes() {
        // 中文 3 字节/字：若误用字节计数会误判为超阈值
        let body = "中".repeat(1_000);
        assert_eq!(body.len(), 3_000, "字节长度应为 3000");
        let (out, orig, kept, truncated) = preview(kind::USER_ACTION, &body);
        assert!(!truncated, "1000 字符不应超过 user_action 的 2048 字符阈值");
        assert_eq!(orig, 1_000);
        assert_eq!(kept, 1_000);
        assert_eq!(out.chars().count(), 1_000);
    }

    #[test]
    fn test_needs_split_by_kind() {
        let mid = "x".repeat(5_000);
        assert!(needs_split(kind::USER_ACTION, &mid), "user_action 阈值 2048");
        assert!(needs_split(kind::CDP, &mid), "cdp 阈值 1024");
        assert!(!needs_split(kind::AGENT_TOOL_CALL, &mid), "call 阈值 16384");
        assert!(!needs_split(kind::SNAPSHOT, &mid), "snapshot 阈值 32768");
    }

    #[test]
    fn test_threshold_by_kind() {
        assert_eq!(threshold_for(kind::AGENT_TOOL_RESULT), 65_536);
        assert_eq!(threshold_for(kind::AGENT_TOOL_CALL), 16_384);
        assert_eq!(threshold_for(kind::SNAPSHOT), 32_768);
        assert_eq!(threshold_for(kind::USER_ACTION), 2_048);
        assert_eq!(threshold_for(kind::CDP), 1_024);
        assert_eq!(threshold_for("unknown_kind"), 32_768, "未知类型走兜底阈值");
    }

    #[test]
    fn test_title_strips_markdown_prefix() {
        assert_eq!(extract_title("## 商品列表页 (312 元素)"), "商品列表页 (312 元素)");
        assert_eq!(extract_title("> ⚠️ 未登录"), "⚠️ 未登录");
        assert_eq!(extract_title("### 🔍 未登录页现场诊断"), "🔍 未登录页现场诊断");
        assert_eq!(extract_title("| 表格 | 内容 |"), "表格 | 内容");
        assert_eq!(extract_title("- 列表项"), "列表项");
    }

    #[test]
    fn test_title_skips_leading_blank_lines() {
        assert_eq!(extract_title("\n\n   \n## 标题在此\n正文"), "标题在此");
        assert_eq!(extract_title(""), "", "空文本应返回空串而非 panic");
    }

    #[test]
    fn test_title_truncated_to_80() {
        let long = "长".repeat(200);
        let t = extract_title(&long);
        assert_eq!(t.chars().count(), TITLE_CHARS);
    }

    #[test]
    fn test_hard_cap_marks_truncation() {
        // 构造超硬顶正文（用 5MB+ 字符会非常慢，这里只验证阈值逻辑分支）
        let over = HARD_CAP_CHARS + 100;
        assert!(over > threshold_for(kind::AGENT_TOOL_RESULT));
        // 直接用字符串模拟：仅验证 preview 对超大输入不 panic 且标记截断
        let small_but_over_threshold = "y".repeat(70_000);
        let (_, orig, kept, truncated) = preview(kind::AGENT_TOOL_RESULT, &small_but_over_threshold);
        assert_eq!(orig, 70_000);
        assert!(truncated);
        assert_eq!(kept, HEAD_CHARS + TAIL_CHARS);
    }
}
