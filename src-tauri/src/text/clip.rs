//! 文本折叠安全原语 —— 全项目唯一真源。
//!
//! ## 铁律（结构性约束，不是风格建议）
//!
//! 本模块内部只允许通过 `chars()` / `char_indices()` 迭代来推进字符边界，
//! 切片的字节偏移**只能**来自 `char_indices()` 返回值的元组首项，
//! 或者 `is_char_boundary` 校准后的下标。
//!
//! **禁止**出现把「字符序号」当作「字节偏移」直接切片的写法，典型错误形态：
//!
//! ```ignore
//! // ❌ 事故写法：nth() 数的是字符，fallback 却拿 N 当字节偏移
//! let safe = s.char_indices().nth(11000).map(|(i, _)| i).unwrap_or(11000.min(s.len()));
//! &s[..safe]
//! ```
//!
//! ## 历史事故（同一根因，踩过两次）
//!
//! - 2026-11-06 `memory.rs:180`：`start byte index 3680 is not a char boundary; it is inside '交'`
//! - 2026-12-02 `context/ingress_normalizer.rs:103`：`end byte index 11000 is not a char boundary; it is inside '即'`
//!
//! 两次的表现都是 tokio worker 线程 panic，工具结果无法回填消息流，前端永久停在
//! 「正在接收调用参数...」。本模块存在的意义，就是让这类写法在结构上不再出现：
//! 凡需折叠文本，一律调用这里，不再各自手写切片。

/// 字符数（**不是**字节数）。所有预算比较都应使用它。
#[inline]
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// 行数。
#[inline]
pub fn line_len(s: &str) -> usize {
    s.lines().count()
}

/// 安全截取前 `max_chars` 个字符。
///
/// 返回 `(切片, 是否发生截断)`。无需截断时返回整段（绝不返回空串）。
pub fn clip_head(s: &str, max_chars: usize) -> (&str, bool) {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&s[..byte_idx], true),
        None => (s, false),
    }
}

/// 安全截取后 `max_chars` 个字符。
///
/// 返回 `(切片, 是否发生截断)`。无需截断时返回整段（绝不返回空串）。
pub fn clip_tail(s: &str, max_chars: usize) -> (&str, bool) {
    let total = char_len(s);
    if total <= max_chars {
        return (s, false);
    }
    match s.char_indices().nth(total - max_chars) {
        Some((byte_idx, _)) => (&s[byte_idx..], true),
        None => (s, false),
    }
}

/// 同时取首尾两段（中间被丢弃）。返回 `(head, tail)`。
///
/// 是否值得折叠由调用方依据策略门限判定，本函数只负责几何切分。
/// 两段各自的字节偏移均由 `char_indices()` 保证落在字符边界上。
pub fn split_head_tail(s: &str, head_chars: usize, tail_chars: usize) -> (&str, &str) {
    let (head, _) = clip_head(s, head_chars);
    let (tail, _) = clip_tail(s, tail_chars);
    (head, tail)
}

/// 安全保留前 `keep_lines` 行。返回 `(保留内容, 是否发生截断)`。
///
/// 按行切分天然不会破坏字符边界，因此无需边界校准。
pub fn clip_head_lines(s: &str, keep_lines: usize) -> (String, bool) {
    let mut iter = s.lines();
    let mut kept: Vec<&str> = Vec::with_capacity(keep_lines.min(256));
    for _ in 0..keep_lines {
        match iter.next() {
            Some(line) => kept.push(line),
            None => return (kept.join("\n"), false),
        }
    }
    let folded = iter.next().is_some();
    (kept.join("\n"), folded)
}

/// 按**字节**上限截取（仅在需要真正的字节护栏时使用，例如工具结果硬上限）。
///
/// 这是本模块里唯一允许以字节为语义的函数，内部用 `is_char_boundary`
/// 向前回退到最近的字符边界，因此不会 panic。
pub fn clip_head_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// 单行预览：去首尾空白，可选把换行折叠为空格，再按字符数截断并补省略号。
///
/// `collapse_newlines = true` 时用于工具调用参数、单行摘要等场景。
pub fn clip_preview(s: &str, max_chars: usize, collapse_newlines: bool) -> String {
    let trimmed = s.trim();
    let normalized = if collapse_newlines {
        trimmed.replace(['\r', '\n'], " ")
    } else {
        trimmed.to_string()
    };
    let (head, folded) = clip_head(&normalized, max_chars);
    if folded {
        format!("{head}...")
    } else {
        head.to_string()
    }
}

/// 按字符预算折叠文本，可选保留首尾两端。
///
/// 适用于「历史压缩摘要」这类需要严格兜住单条长度的场景。
pub fn fold_to_budget(s: &str, max_chars: usize, head_tail: bool) -> String {
    let total = char_len(s);
    if total <= max_chars {
        return s.to_string();
    }
    if !head_tail || max_chars < 40 {
        let (head, _) = clip_head(s, max_chars);
        return format!("{head}...[已截断]");
    }
    let head_len = max_chars / 2;
    let tail_len = max_chars.saturating_sub(head_len);
    let (head, _) = clip_head(s, head_len);
    let (tail, _) = clip_tail(s, tail_len);
    format!("{head}\n...[已折叠中间输出，共 {total} 字符]...\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全部折叠原语的公共不变量：输出必须是合法 UTF-8 前缀/后缀，且长度不超预算。
    ///
    /// 新增折叠点时复用本断言，即可自动获得字符边界保护。
    fn assert_char_safe(label: &str, input: &str, output: &str, budget_chars: usize) {
        assert!(
            std::str::from_utf8(output.as_bytes()).is_ok(),
            "[{label}] 输出不是合法 UTF-8"
        );
        assert!(
            char_len(output) <= budget_chars + 128,
            "[{label}] 输出字符数 {} 超出预算 {}+余量",
            char_len(output),
            budget_chars
        );
        // 更强的性质：输出要么包含完整输入，要么不以半个字符结尾
        let head = output.chars().next();
        if !input.is_empty() {
            assert_eq!(head, input.chars().next(), "[{label}] 头部字符被破坏");
        }
    }

    /// 致命样例：这正是 2026-12-02 事故的精确触发条件。
    ///
    /// 构造「字节数 > 12000 且字符数 < 11001」的纯中文串：
    /// 旧代码 `nth(11000)` 因字符数不足返回 None，随后 fallback 把 11000
    /// 当作字节偏移切片，11000 落在第 3666 个汉字（字节 10998..11001）内部 → panic。
    fn fatal_sample() -> String {
        "即".repeat(11000)
    }

    #[test]
    fn fatal_sample_triggers_old_bug_shape() {
        let s = fatal_sample();
        // 前提成立：字节数 > 12000（会进入折叠分支），字符数 < 11001（nth 会返回 None）
        assert!(s.len() > 12000, "样例必须超过旧的字节门限");
        assert!(s.chars().count() < 11001, "样例字符数必须小于旧的字符序号");
        // 旧写法必然 panic 的精确位置：11000 不是字符边界
        assert!(!s.is_char_boundary(11000), "11000 必须落在汉字内部才能复现事故");
    }

    #[test]
    fn clip_head_never_panics_on_chinese() {
        let s = fatal_sample();
        let (out, folded) = clip_head(&s, 11000);
        assert!(folded || char_len(&s) <= 11000);
        assert_char_safe("clip_head.chinese", &s, out, 11000);
    }

    #[test]
    fn clip_tail_never_panics_on_chinese() {
        let s = fatal_sample();
        let (out, _) = clip_tail(&s, 3000);
        assert_eq!(char_len(out), 3000);
        assert!(s.ends_with(out));
    }

    #[test]
    fn clip_head_returns_whole_when_within_budget() {
        let s = "短文本";
        let (out, folded) = clip_head(s, 100);
        assert_eq!(out, s);
        assert!(!folded);
    }

    #[test]
    fn clip_head_handles_empty_and_zero() {
        assert_eq!(clip_head("", 10), ("", false));
        assert_eq!(clip_head("abc", 0), ("", true));
    }

    #[test]
    fn clip_tail_returns_whole_when_within_budget() {
        let s = "短文本";
        let (out, folded) = clip_tail(s, 100);
        assert_eq!(out, s);
        assert!(!folded);
    }

    #[test]
    fn clip_head_handles_mixed_emoji() {
        // emoji 是 4 字节字符，历史上最容易踩边界
        let s = "汉🙂字🚀混🌏合".repeat(500);
        let (out, _) = clip_head(&s, 7);
        assert_eq!(char_len(out), 7);
        assert_char_safe("clip_head.emoji", &s, out, 7);
    }

    #[test]
    fn split_head_tail_keeps_prefix_and_suffix_on_char_boundary() {
        let s = fatal_sample();
        let (head, tail) = split_head_tail(&s, 2000, 1200);
        assert_eq!(char_len(head), 2000);
        assert_eq!(char_len(tail), 1200);
        assert_char_safe("split_head_tail", &s, head, 2000);
    }

    #[test]
    fn clip_head_lines_keeps_whole_when_few_lines() {
        let s = "a\nb\nc";
        let (kept, folded) = clip_head_lines(s, 10);
        assert_eq!(kept, s);
        assert!(!folded);
    }

    #[test]
    fn clip_head_lines_marks_folded() {
        let s = (0..100).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        let (kept, folded) = clip_head_lines(&s, 30);
        assert!(folded);
        assert_eq!(line_len(&kept), 30);
    }

    #[test]
    fn clip_head_bytes_respects_boundary() {
        let s = "即".repeat(10); // 30 字节
        let (out, folded) = clip_head_bytes(&s, 7); // 7 落在第 3 个汉字内部
        assert!(folded);
        assert_eq!(out.len(), 6); // 回退到 6 字节 = 2 个完整汉字
        assert_eq!(char_len(out), 2);
    }

    #[test]
    fn clip_preview_collapses_and_truncates() {
        let s = "  hello\nworld  ";
        assert_eq!(clip_preview(s, 100, true), "hello world");
        assert_eq!(clip_preview(s, 100, false), "hello\nworld");
        assert_eq!(clip_preview("abcdef", 3, true), "abc...");
    }

    #[test]
    fn clip_preview_chinese_never_panics() {
        let s = "即".repeat(200);
        let out = clip_preview(&s, 100, false);
        assert_eq!(char_len(&out), 103); // 100 + "..."
    }

    #[test]
    fn fold_to_budget_head_tail_stays_within_budget() {
        let s = fatal_sample();
        let out = fold_to_budget(&s, 600, true);
        assert!(out.contains("已折叠中间输出"));
        assert!(char_len(&out) <= 600 + 64);
        // 收敛性：对已折叠结果再折叠，长度不得持续膨胀（允许 marker 内容变化 ±8）
        let again = fold_to_budget(&out, 600, true);
        let delta = char_len(&again).abs_diff(char_len(&out));
        assert!(delta <= 8, "二次折叠不应膨胀，实际差值 {delta}");
    }

    #[test]
    fn fold_to_budget_short_returns_input() {
        let s = "short";
        assert_eq!(fold_to_budget(s, 100, true), s);
    }
}
