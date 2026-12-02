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
}
