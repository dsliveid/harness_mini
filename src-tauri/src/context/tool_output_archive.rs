//! 不可重取工具输出的全量归档（阶段 4b）。
//!
//! ## 为什么需要
//!
//! 入库折叠是全链路**唯一**的折叠（`message_stream::assemble_execution_context_with_vision`
//! 逐字注入、零折叠，4a 已用契约测试锁死）。因此对本就不可重取的输出来说，
//! 入库时切掉的内容就是**永久销毁**：
//!
//! - `browser_navigate` / `browser_interact` / `browser_batch`：重跑等价于重做一次
//!   带副作用的交互，页面状态可能已经改变，agent 无法原样补取；
//! - `load_browser_flow`：虽有磁盘原件，但 agent 不知道路径。
//!
//! 失败形态是**静默**的：不报错、不卡死，只是 agent 从某一步起基于残缺事实做决策。
//!
//! ## 做法
//!
//! 入库内容 = 现有折叠结果 + **一行引用**（路径 / 字符数 / 行数 / 取用指引）。
//! 全文另存磁盘。这样既不改变任何既有折叠预算，又让信息从「已销毁」变成「可补取」。
//!
//! ## 三条硬约束（与 4a 的契约测试对齐）
//!
//! - **C2 锚点入库定型**：[`render_reference`] 是只依赖 [`ArchivedOutput`] 的纯函数，
//!   文案在入库阶段一次拼定写进 `content`。GC 只删文件、**绝不改动 DB 内容**——
//!   否则同一条历史消息会在不同轮次被重渲染成不同文本，从该位置击穿前缀缓存。
//! - **静默降级**：归档 IO 失败时必须退回纯折叠，绝不让磁盘问题改变工具调用结果。
//! - **零丢失**：写入的字节数必须等于原始输出字节数。

use std::io;
use std::path::{Path, PathBuf};

/// 单会话归档条目上限。超过后按 mtime 清理最旧的 20%。
///
/// 阈值取保守值：一次浏览器调试会话通常几十次调用，200 已远超正常需求，
/// 又不至于让磁盘无界膨胀。
const MAX_ARCHIVES_PER_SESSION: usize = 200;

/// 归档上下文：由调用方（agent 层）提供落盘位置。
pub struct ArchiveCtx<'a> {
    /// 会话专属目录，通常是 `.dev-data/sessions/<session_id>`
    pub session_dir: &'a Path,
    /// 与消息一一对应的工具调用 ID，天然唯一且稳定
    pub call_id: &'a str,
}

/// 归档结果，供 [`render_reference`] 渲染引用行。
///
/// 字段全是入库时确定的快照值，不做任何延迟求值——这是 C2 的前提。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedOutput {
    /// 归档文件的物理路径
    pub path: PathBuf,
    /// 原始输出字节数（零丢失校验用）
    pub bytes: usize,
    /// 原始输出字符数（引用行展示用）
    pub chars: usize,
    /// 原始输出行数（引用行展示用）
    pub lines: usize,
}

impl ArchivedOutput {
    /// 引用行里展示的路径：优先相对化，便于阅读且不泄露绝对路径。
    fn display_path(&self) -> String {
        self.path.to_string_lossy().replace('\\', "/")
    }
}

/// 把原始工具输出全量落盘，返回归档元信息。
///
/// 这是一个**尽力而为**的操作：调用方必须在其返回 `Err` 时静默降级为纯折叠，
/// 绝不能因为磁盘问题让工具调用失败。
pub fn archive(ctx: &ArchiveCtx<'_>, raw: &str) -> io::Result<ArchivedOutput> {
    let dir = ctx.session_dir.join("tool_outputs");
    std::fs::create_dir_all(&dir)?;

    // call_id 可能含路径分隔符或非法字符（各 provider 格式不一），统一净化
    let safe_id = sanitize_file_stem(ctx.call_id);
    let path = dir.join(format!("{safe_id}.txt"));

    std::fs::write(&path, raw.as_bytes())?;

    // 惰性 GC：只在超阈值时触发，正常会话零成本
    let _ = gc_if_needed(&dir);

    Ok(ArchivedOutput {
        path,
        bytes: raw.len(),
        chars: raw.chars().count(),
        lines: raw.lines().count(),
    })
}

/// 渲染引用行。**纯函数**：只依赖归档元信息，不含时间戳、序号或任何易变成分。
///
/// 文案里必须明确告诉 agent「优先读归档，不要重跑」——因为对 browser 类工具，
/// 重跑会改变站点状态，反而制造新的不一致。
pub fn render_reference(a: &ArchivedOutput) -> String {
    format!(
        "\n\n...[完整输出已归档：{}\n   共 {} 字符 / {} 行。需要完整内容请 read_file 该路径（可用 offset_line/max_lines）。\n   注意：本内容为实测观测，重跑该工具可能改变站点状态，优先读取归档]...",
        a.display_path(),
        a.chars,
        a.lines
    )
}

/// 文件名净化：只保留 ASCII 字母数字、下划线、连字符，其余替换为下划线。
///
/// 不净化的后果：`call_id` 若含 `/`、`\`、`:` 会创建子目录或抛 os error 267
/// （Windows 目录名非法字符），归档静默失败。
fn sanitize_file_stem(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        "unnamed_call".to_string()
    } else {
        // 防止极长 call_id 触发 Windows 长路径/文件名上限
        cleaned.chars().take(120).collect()
    }
}

/// 条目超阈值时按 mtime 清理最旧的 20%。失败一律忽略（GC 不是关键路径）。
fn gc_if_needed(dir: &Path) -> io::Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            entries.push((path, mtime));
        }
    }
    if entries.len() <= MAX_ARCHIVES_PER_SESSION {
        return Ok(());
    }
    entries.sort_by_key(|(_, t)| *t);
    // 删除量必须保证结果回到阈值内：取「20%」与「超出量」的较大者。
    // 只删 20% 在条目大幅超标时不足以回到阈值（如 260 条只删 52 条仍剩 208）。
    let over = entries.len() - MAX_ARCHIVES_PER_SESSION;
    let remove_count = over.max(entries.len() / 5);
    for (path, _) in entries.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_session_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness_archive_{tag}_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn archive_writes_full_content_zero_loss() {
        let dir = temp_session_dir("zero_loss");
        let raw = "登录页元素：\n".to_string() + &"<button @e1>登录</button>\n".repeat(500);
        let out = archive(
            &ArchiveCtx { session_dir: &dir, call_id: "call_abc123" },
            &raw,
        )
        .unwrap();

        let written = std::fs::read_to_string(&out.path).unwrap();
        assert_eq!(written, raw, "归档内容必须与原文逐字节一致");
        assert_eq!(out.bytes, raw.len());
        assert_eq!(out.chars, raw.chars().count());
        assert_eq!(out.lines, raw.lines().count());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn archive_handles_chinese_at_budget_boundary() {
        // 覆盖历史事故的成因：字符 / 字节单位错位
        let dir = temp_session_dir("chinese");
        let raw = "即".repeat(11000); // 33000 字节 / 11000 字符
        let out = archive(&ArchiveCtx { session_dir: &dir, call_id: "c1" }, &raw).unwrap();
        assert_eq!(out.chars, 11000);
        assert_eq!(out.bytes, 33000);
        assert_eq!(std::fs::read_to_string(&out.path).unwrap().chars().count(), 11000);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn archive_sanitizes_dangerous_call_id() {
        let dir = temp_session_dir("sanitize");
        // 含路径分隔符与 Windows 非法字符
        let out = archive(
            &ArchiveCtx { session_dir: &dir, call_id: "a/b\\c:d*e?f" },
            "内容",
        )
        .unwrap();
        assert!(out.path.exists(), "净化后的路径必须可写入");
        // 文件必须落在 tool_outputs 目录内，不得因分隔符逃逸
        assert_eq!(out.path.parent().unwrap(), dir.join("tool_outputs"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn archive_empty_call_id_falls_back() {
        let dir = temp_session_dir("empty_id");
        let out = archive(&ArchiveCtx { session_dir: &dir, call_id: "" }, "x").unwrap();
        assert!(out.path.to_string_lossy().contains("unnamed_call"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// C2：引用行必须是纯函数，两次渲染逐字节相同（不含时间戳/序号）。
    #[test]
    fn reference_is_pure_function() {
        let out = ArchivedOutput {
            path: PathBuf::from(".dev-data/sessions/s1/tool_outputs/call_x.txt"),
            bytes: 21847,
            chars: 12003,
            lines: 412,
        };
        let a = render_reference(&out);
        let b = render_reference(&out);
        assert_eq!(a, b, "引用行必须可重复渲染出完全相同文本");
        assert!(a.contains("12003 字符"));
        assert!(a.contains("412 行"));
        assert!(a.contains("read_file"));
        // 不得含易变成分
        assert!(!a.contains("第 "), "引用行不得含序号");
    }

    #[test]
    fn reference_path_uses_forward_slashes() {
        let out = ArchivedOutput {
            path: PathBuf::from("C:\\data\\sessions\\s1\\tool_outputs\\c.txt"),
            bytes: 1,
            chars: 1,
            lines: 1,
        };
        assert!(render_reference(&out).contains("C:/data/sessions/s1/tool_outputs/c.txt"));
    }

    #[test]
    fn gc_keeps_directory_under_threshold() {
        let dir = temp_session_dir("gc");
        let target = dir.join("tool_outputs");
        std::fs::create_dir_all(&target).unwrap();
        // 造 260 个文件，超过 200 阈值
        for i in 0..260 {
            std::fs::write(target.join(format!("f{i}.txt")), "x").unwrap();
        }
        gc_if_needed(&target).unwrap();
        let remaining = std::fs::read_dir(&target).unwrap().count();
        assert!(remaining <= MAX_ARCHIVES_PER_SESSION, "GC 后条目数应回到阈值内，实际 {remaining}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
