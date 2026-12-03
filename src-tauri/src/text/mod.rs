//! 文本处理层：全项目唯一的折叠/截断真源。
//!
//! ## 存在意义
//!
//! 本项目曾两次因「按字节索引切含中文的字符串」在 tokio worker 线程 panic：
//!
//! - 2026-11-06 `memory.rs:180` → `start byte index 3680 is not a char boundary`
//! - 2026-12-02 `context/ingress_normalizer.rs:103` → `end byte index 11000 is not a char boundary`
//!
//! 两次事故的界面表现相同：工具结果无法回填消息流，前端永久停在
//! 「正在接收调用参数...」，且进程不崩，极难定位。
//!
//! 第一次事故后，结论被写进了事故现场的注释里；由于没有提炼成共享原语，
//! 第二次在另一个文件里原样复发。因此本模块的核心目标不是「修好那一行」，
//! 而是**让这类写法在结构上不再有落脚点**：
//!
//! - 业务代码需要折叠文本时，只调用 [`clip`] 里的原语，不再各自手写切片；
//! - 折叠预算集中登记在 [`policy`] 表里，不再内联魔数散落于 match 分支；
//! - 原语内部只用 `chars()` / `char_indices()` 推进边界，见 [`clip`] 头部铁律。
//!
//! ## 模块划分
//!
//! | 子模块 | 职责 |
//! |---|---|
//! | [`clip`] | 无策略的几何切分原语（clip_head / clip_tail / split_head_tail / clip_head_lines / clip_preview / fold_to_budget …） |
//! | [`policy`] | 按工具名登记预算与折叠标记（`policy_for`），业务代码唯一入口的查表处 |

pub mod clip;
pub mod policy;

pub use clip::{
    char_len, clip_head, clip_head_bytes, clip_head_lines, clip_preview, clip_tail, fold_to_budget,
    line_len, split_head_tail,
};
pub use policy::{kind_for, policy_for, FoldKind, FoldPolicy};

#[cfg(test)]
mod tests {
    /// 结构性守卫：文本层不得出现「字符序号当字节偏移」的事故写法。
    ///
    /// 这条测试读源码自检，目的是防止后续维护者在 `clip.rs` 里重新引入
    /// `unwrap_or(N.min(s.len()))` 这类 fallback —— 它正是两次 panic 的共同成因。
    ///
    /// 扫描时跳过文档注释行（`clip.rs` 头部的反面教材示例需要保留该字样）。
    #[test]
    fn no_char_index_used_as_byte_offset_pattern() {
        let forbidden = ["unwrap_or(11000.min", "unwrap_or(2000.min", "unwrap_or(32000.min", "unwrap_or(5000.min"];
        for (file, src) in [("clip.rs", include_str!("clip.rs")), ("policy.rs", include_str!("policy.rs"))] {
            for line in src.lines() {
                let code = line.trim_start();
                // 跳过注释与文档注释
                if code.starts_with("//") || code.starts_with("*") || code.starts_with("/*") {
                    continue;
                }
                for pat in forbidden {
                    assert!(!code.contains(pat), "{file} 中出现禁用的事故写法: {pat} → {line}");
                }
            }
        }
    }

    /// 结构性守卫：`policy.rs` 之外不应再按工具名硬编码折叠预算。
    #[test]
    fn tool_names_live_only_in_policy_table() {
        let clip_src = include_str!("clip.rs");
        for line in clip_src.lines() {
            let code = line.trim_start();
            if code.starts_with("//") || code.starts_with("*") || code.starts_with("/*") {
                continue;
            }
            for tool in ["run_command", "read_file", "list_dir", "browser_navigate"] {
                assert!(
                    !code.contains(tool),
                    "clip.rs 不得出现工具名 {tool}（工具名只允许出现在 policy 表中）→ {line}"
                );
            }
        }
    }

    /// 结构性守卫（2026-12-03 事故后补强）：全库禁止「字面量数字的字节切片」。
    ///
    /// 这是本项目**第三次**踩同一个根因：
    /// - 2026-11-06 `memory.rs:180` `&trimmed[byte_start..]`（字符序号当字节偏移）
    /// - 2026-12-02 `ingress_normalizer.rs:103` `&raw[..11000]`
    /// - 2026-12-03 `browser/batch.rs:1843` `&sample[..60]` ← 前两次修复时的扫描盲区
    ///
    /// 前两次的守卫只检查单个文件、且只匹配 `char_indices()` 写法，
    /// 因此漏掉了 `&s[..60]` 这种直接字面量切片。本条改为**递归扫描整个 src 目录**。
    ///
    /// 允许的例外（不产生 panic）：
    /// - 字节数组切片（`&buf[..n]` / `&bytes[..4]`），它们不是 `str`；
    /// - `find()` / `regex` 返回值作边界（天然落在字符边界）；
    /// - 经过 `is_char_boundary` 校准后的变量边界。
    ///
    /// 因此本测试只针对**字面量数字**（`[..60]`、`[..80]`、`[..10]`）报警。
    #[test]
    fn no_literal_byte_slicing_on_str_across_crate() {
        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders: Vec<String> = Vec::new();
        collect_literal_slice_offenders(&src_root, &mut offenders);

        assert!(
            offenders.is_empty(),
            "检测到潜在的字面量字节切片（应用 crate::text::clip_head 替代，否则中文/emoji 会 panic）:\n{}",
            offenders.join("\n")
        );
    }

    /// 递归扫描，收集 `&<expr>[..<数字>]` / `&<expr>[<数字>..]` 形式的行。
    ///
    /// 用 `str::find` 而非正则，避免引入依赖；规则刻意收窄以减少误报。
    fn collect_literal_slice_offenders(dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_literal_slice_offenders(&path, out);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            // 跳过本文件自身（其中含用于说明的反面示例字符串）
            if path.file_name().and_then(|n| n.to_str()) == Some("mod.rs")
                && path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("text")
            {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else { continue };

            for (lineno, line) in content.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") || code.starts_with("*") || code.starts_with("/*") {
                    continue;
                }
                // 只看字符串切片形式：`[..数字]` 或 `[数字..]`
                if !(code.contains("[..") || code.contains("..]")) {
                    continue;
                }
                if !has_literal_slice(code) {
                    continue;
                }
                // 排除字节数组：`buf` / `bytes` / `check_buf` 等已知非 str 变量；
                // 以及 `.as_bytes()` 派生的单字母变量（如 `let b = stem.as_bytes();` 后的 `b[..8]`）。
                if code.contains("buf[") || code.contains("bytes[") || code.contains("_buf[") {
                    continue;
                }
                if is_as_bytes_derived(code, &content, lineno) {
                    continue;
                }
                // 显式豁免：行内标注 `// ascii-safe:` 可跳过。
                // 仅用于**已证明**为纯 ASCII 的不变式（hash_hex / uuid / 日期数字 / 驱动器盘符），
                // 这类字符串字节数恒等于字符数，字面量切片不可能落在字符中间。
                // ⚠️ 豁免必须写理由；对用户可控内容一律不许豁免。
                if line.contains("ascii-safe:") {
                    continue;
                }
                out.push(format!("{}:{}: {}", path.display(), lineno + 1, code));
            }
        }
    }

    /// 判断该行的切片目标是否来自 `.as_bytes()` 派生的局部变量。
    ///
    /// 形如：
    /// ```ignore
    /// let b = stem.as_bytes();
    /// if b.len() > 9 && b[..8].iter().all(...) { ... }
    /// ```
    /// 这里 `b[..8]` 是字节数组切片，不存在字符边界问题。
    /// 扫描范围限定在本行及前 5 行内出现的 `let <ident> = ....as_bytes()`。
    fn is_as_bytes_derived(code: &str, whole: &str, lineno: usize) -> bool {
        let lines: Vec<&str> = whole.lines().collect();
        let start = lineno.saturating_sub(5);
        let window = &lines[start..=lineno.min(lines.len() - 1)];
        for wline in window {
            let w = wline.trim();
            let Some(rest) = w.strip_prefix("let ") else { continue };
            let Some(eq) = rest.find('=') else { continue };
            let lhs = rest[..eq].trim();
            // 只处理形如 `let b` / `let mut b` 的简单标识符
            let ident = lhs.strip_prefix("mut ").unwrap_or(lhs);
            if ident.is_empty() || !ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            if !rest[eq + 1..].contains(".as_bytes()") {
                continue;
            }
            // 本行是否真的对该变量做切片
            if code.contains(&format!("{ident}[")) {
                return true;
            }
        }
        false
    }

    /// 判断一行里是否出现 `[..数字]` 或 `[数字..]`。
    fn has_literal_slice(code: &str) -> bool {
        let bytes = code.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                let rest = &code[i + 1..];
                // 形态一：[..数字]
                if let Some(after) = rest.strip_prefix("..") {
                    if after.starts_with(|c: char| c.is_ascii_digit()) {
                        return true;
                    }
                }
                // 形态二：[数字..]
                if rest.starts_with(|c: char| c.is_ascii_digit()) && rest.contains("..]") {
                    return true;
                }
            }
            i += 1;
        }
        false
    }
}
