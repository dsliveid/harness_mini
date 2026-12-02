/// 工具输出入库前轻量化定型器 (Ingress Normalizer)
///
/// 核心准则：工具结果一旦进入数据库与消息流，终生不可变（Immutable）。
/// 针对重量级工具（run_command, grep, read_file, list_dir, glob, browser），
/// 在初次写入 messages 时即进行结构化收敛与首尾保留，防止巨型控制台日志或大文件全文
/// 永久污染历史上下文并引发梯形积分爆炸。
///
/// ## 本文件只做三件事
///
/// 1. 按工具名向 [`crate::text::policy`] 查策略；
/// 2. 调用 [`crate::text::clip`] 的几何原语拿到首/尾切片；
/// 3. 把策略里的 marker 文案拼回去。
///
/// **本文件不允许出现任何 `&s[..n]` 形式的切片代码。** 折叠预算登记在策略表，
/// 边界安全由 `text::clip` 保证。历史教训：2026-12-02 本文件 103 行
/// 「end byte index 11000 is not a char boundary」直接 panic 掉 tokio worker，
/// 界面永久停在「正在接收调用参数...」。
use crate::context::tool_output_archive::{self, ArchiveCtx};
use crate::text::policy::{policy_for, FoldKind, FoldPolicy};
use crate::text::{char_len, clip_head, clip_head_lines, kind_for, line_len, split_head_tail};

/// 纯折叠入口：只按策略表折叠，**无副作用、无 IO**。
///
/// 保持原签名不变，因为它是 C2 纯函数性契约的被测对象，且既有调用点依赖它。
pub fn normalize_tool_output_for_ingress(tool_name: &str, raw_output: &str) -> String {
    fold_by_policy(tool_name, raw_output)
}

/// 带归档的入库入口（阶段 4b）。
///
/// 分流规则：
/// - [`FoldKind::ReFetchable`] → 纯折叠，行为与 4a **逐字节一致**；
/// - [`FoldKind::NonReFetchable`] 且提供 `archive_ctx` → 落盘全量副本，
///   并在折叠结果后追加引用行；
/// - [`FoldKind::NonReFetchable`] 但 `archive_ctx` 为 `None`，或归档 IO 失败
///   → **静默降级为纯折叠**。
///
/// 降级绝不报错、绝不 panic：磁盘问题不得改变工具调用的可见结果，
/// 否则会把「信息更完整」这个优化变成新的故障源。
pub fn normalize_tool_output_for_ingress_with_archive(
    tool_name: &str,
    raw_output: &str,
    archive_ctx: Option<&ArchiveCtx<'_>>,
) -> String {
    let folded = fold_by_policy(tool_name, raw_output);

    if kind_for(tool_name) != FoldKind::NonReFetchable {
        return folded;
    }
    let Some(ctx) = archive_ctx else {
        // 无会话目录（如某些子代理场景）：退回纯折叠
        return folded;
    };

    match tool_output_archive::archive(ctx, raw_output) {
        Ok(archived) => {
            let mut out = folded;
            out.push_str(&tool_output_archive::render_reference(&archived));
            out
        }
        Err(_) => folded,
    }
}

/// 按策略表折叠。未登记工具 / 未达门限时原样返回。
fn fold_by_policy(tool_name: &str, raw_output: &str) -> String {
    match policy_for(tool_name) {
        Some(policy) if policy.should_fold(raw_output) => apply_fold(&policy, raw_output),
        // 未登记工具 / 未达折叠门限：原样入库
        _ => raw_output.to_string(),
    }
}

/// 按策略折叠。两种形态互斥，由策略字段决定，不含工具名分支。
fn apply_fold(policy: &FoldPolicy, raw: &str) -> String {
    let chars = char_len(raw);
    let lines = line_len(raw);
    let marker = policy.render_marker(chars, lines);

    if policy.keep_lines > 0 {
        // 行折叠形态：grep / list_dir / glob
        let (kept, _) = clip_head_lines(raw, policy.keep_lines);
        return format!("{kept}{marker}");
    }

    if policy.tail_chars == 0 {
        // 仅保留头部形态：load_browser_flow / browser_*
        let (head, _) = clip_head(raw, policy.head_chars);
        return format!("{head}{marker}");
    }

    // 首尾保留形态：run_command / read_file
    let (head, tail) = split_head_tail(raw, policy.head_chars, policy.tail_chars);
    format!("{head}{marker}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalizer_run_command_short() {
        let short = "total 0\n-rw-r--r-- 1 user 0 test.txt";
        assert_eq!(normalize_tool_output_for_ingress("run_command", short), short);
    }

    #[test]
    fn test_normalizer_run_command_long() {
        let long = "A".repeat(8000);
        let res = normalize_tool_output_for_ingress("run_command", &long);
        assert!(res.contains("已在入库时安全收敛"));
        assert!(res.len() < 8000);
    }

    #[test]
    fn test_normalizer_grep_long() {
        let lines: Vec<String> = (0..80).map(|i| format!("file.rs:{}: match line {}", i, i)).collect();
        let raw = lines.join("\n");
        let res = normalize_tool_output_for_ingress("grep", &raw);
        assert!(res.contains("grep 搜索命中项较多"));
        assert!(res.lines().count() <= 35);
    }

    #[test]
    fn test_normalizer_read_file_medium_preserves_full() {
        let medium = "fn hello() { println!(\"world\"); }\n".repeat(500); // ~17,500 chars (< 64KB)
        let res = normalize_tool_output_for_ingress("read_file", &medium);
        assert_eq!(res, medium, "Files under 64KB must be fully preserved without truncation");
    }

    #[test]
    fn test_normalizer_read_file_long() {
        let long = "fn hello() { println!(\"world\"); }\n".repeat(2000); // > 68,000 chars (> 64KB)
        let res = normalize_tool_output_for_ingress("read_file", &long);
        assert!(res.contains("文件内容过长"));
        assert!(res.len() < long.len());
    }

    #[test]
    fn test_normalizer_list_dir_long() {
        let lines: Vec<String> = (0..100).map(|i| format!("item_{}.ts", i)).collect();
        let raw = lines.join("\n");
        let res = normalize_tool_output_for_ingress("list_dir", &raw);
        assert!(res.contains("文件清单项数较多"));
        assert!(res.lines().count() <= 45);
    }

    // ─────────────────── 以下为阶段一新增：字符边界安全回归 ───────────────────

    /// 2026-12-02 事故的精确复现用例。
    ///
    /// 旧实现在 `load_browser_flow` 分支用 `len()`（字节）做门限、却用 `nth(11000)`
    /// （字符序号）取偏移，中文串下 fallback 把 11000 当字节偏移切片 → panic。
    ///
    /// 新语义：11000 个汉字 = 33000 字节但仅 11000 字符，**未达 12000 字符门限**，
    /// 因此不折叠、原样返回 —— 既消除了 panic，也避免了对中文内容提前 3 倍折叠。
    #[test]
    fn load_browser_flow_chinese_does_not_panic() {
        let raw = "即".repeat(11000);
        assert!(raw.len() > 12000, "字节数必须超过旧门限（旧代码会误折叠）");
        assert!(raw.chars().count() < 11001, "字符数必须小于旧的字符序号（旧代码因此取 None）");
        assert!(!raw.is_char_boundary(11000), "11000 必须落在汉字内部");

        let res = normalize_tool_output_for_ingress("load_browser_flow", &raw);
        // 未达字符门限 → 原样返回，不折叠
        assert_eq!(res, raw, "字符数未超门限必须原样保留");
    }

    /// 真正触发折叠路径时的字符边界安全（12001 字符 ≥ 12000 门限）。
    #[test]
    fn load_browser_flow_fold_path_is_char_safe() {
        let raw = "即".repeat(12001);
        assert!(raw.chars().count() > 12000, "必须超过字符门限");

        let res = normalize_tool_output_for_ingress("load_browser_flow", &raw);
        assert!(res.contains("流程文档正文过长"));
        assert!(std::str::from_utf8(res.as_bytes()).is_ok(), "折叠结果必须是合法 UTF-8");
        // 头部保留 11000 个完整汉字 + marker
        assert!(res.starts_with("即"));
        assert_eq!(res.chars().take(11000).filter(|c| *c == '即').count(), 11000);
    }

    #[test]
    fn browser_outputs_chinese_do_not_panic() {
        for tool in ["browser_interact", "browser_open", "browser_batch", "browser_navigate"] {
            let raw = "登录按钮\n".repeat(4000); // 大量中文
            let res = normalize_tool_output_for_ingress(tool, &raw);
            assert!(std::str::from_utf8(res.as_bytes()).is_ok(), "{tool} 输出非法 UTF-8");
            assert!(res.contains("浏览器渲染页面元素较多"), "{tool} 未触发折叠");
        }
    }

    #[test]
    fn run_command_chinese_head_tail_do_not_panic() {
        let raw = "即".repeat(3000); // 9000 字节 / 3000 字符
        let res = normalize_tool_output_for_ingress("run_command", &raw);
        assert!(std::str::from_utf8(res.as_bytes()).is_ok());
        assert!(res.starts_with('即') && res.ends_with('即'));
    }

    /// 未登记工具必须原样入库，不得被静默套用某个预算。
    #[test]
    fn unregistered_tool_passes_through_unchanged() {
        let raw = "即".repeat(50000);
        assert_eq!(normalize_tool_output_for_ingress("write_file", &raw), raw);
        assert_eq!(normalize_tool_output_for_ingress("call_extended_tool", &raw), raw);
    }

    /// 折叠幂等：对已折叠结果再次折叠，文本不应持续收紧（收敛到不动点）。
    #[test]
    fn fold_is_convergent() {
        let raw = (0..500).map(|i| format!("line {i} 内容")).collect::<Vec<_>>().join("\n");
        let once = normalize_tool_output_for_ingress("grep", &raw);
        let twice = normalize_tool_output_for_ingress("grep", &once);
        assert!(twice.lines().count() <= once.lines().count() + 2);
    }

    // ─────────────────── 4a：缓存硬约束 C2 基线 ───────────────────

    /// C2：入库折叠必须是 `(tool_name, raw_output)` 的**纯函数**。
    ///
    /// 4b 会把 `browser_*` 改为「全量落盘 + 锚点引用」。届时锚点文案必须
    /// **在入库阶段一次定型并写入 content**，绝不能在投影期重算——
    /// 否则归档文件被 GC 后，同一条历史消息会被重新渲染成不同文本，
    /// 直接从该位置击穿前缀缓存（静默、不报错，只变贵）。
    ///
    /// 本测试锁定纯函数性质，作为 4b「锚点入库定型」的判断基线。
    #[test]
    fn ingress_fold_is_pure_function() {
        let cases: Vec<(&str, String)> = vec![
            ("run_command", "即".repeat(5000)),
            ("grep", (0..200).map(|i| format!("f.rs:{i}: 命中")).collect::<Vec<_>>().join("\n")),
            ("read_file", "文件内容行\n".repeat(20000)),
            ("browser_navigate", "<button @e1>登录</button>\n".repeat(800)),
            ("load_browser_flow", "流程步骤说明\n".repeat(3000)),
            ("未登记工具", "任意内容".repeat(100)),
        ];
        for (tool, raw) in cases {
            let a = normalize_tool_output_for_ingress(tool, &raw);
            let b = normalize_tool_output_for_ingress(tool, &raw);
            let c = normalize_tool_output_for_ingress(tool, &raw);
            assert_eq!(a, b, "{tool} 折叠结果不是纯函数（第 1/2 次不同）");
            assert_eq!(b, c, "{tool} 折叠结果不是纯函数（第 2/3 次不同）");
            assert!(std::str::from_utf8(a.as_bytes()).is_ok(), "{tool} 输出非法 UTF-8");
        }
    }

    /// C2 补充：折叠结果不得包含任何随调用次数/时间变化的成分。
    ///
    /// 一旦有人往锚点里塞入时间戳、序号或「第 N 次」字样，前缀缓存即失效。
    #[test]
    fn ingress_fold_has_no_volatile_fields() {
        let raw = "登录页元素\n".repeat(5000);
        let out = normalize_tool_output_for_ingress("browser_navigate", &raw);
        // 不应出现类似 "2026-12-02" 的日期、或 "第 2 次" 的计数器
        assert!(!out.contains("第 "), "折叠输出不应含易变序号");
        assert!(!out.contains("T00:"), "折叠输出不应含时间戳");
    }

    // ─────────────────── 4b：归档与引用行 ───────────────────

    fn temp_session_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("harness_ingress_{tag}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 4b 核心：不可重取工具的入库内容 = 折叠结果 + 引用行，且归档零丢失。
    #[test]
    fn non_refetchable_output_is_archived_with_reference() {
        let dir = temp_session_dir("archived");
        let raw = "登录页元素：\n".to_string() + &"<button @e1>登录</button>\n".repeat(800);
        let ctx = crate::context::ArchiveCtx { session_dir: &dir, call_id: "call_nav_1" };

        let out = normalize_tool_output_for_ingress_with_archive(
            "browser_navigate",
            &raw,
            Some(&ctx),
        );

        // 1) 仍保留原有折叠（可见量不变）
        assert!(out.contains("浏览器渲染页面元素较多"), "原有折叠标记必须保留");
        // 2) 新增引用行
        assert!(out.contains("完整输出已归档"), "必须附加归档引用");
        assert!(out.contains("call_nav_1.txt"), "引用中应含归档文件名");
        // 3) 归档零丢失
        let archived = std::fs::read_to_string(dir.join("tool_outputs").join("call_nav_1.txt")).unwrap();
        assert_eq!(archived, raw, "归档必须与原文逐字节一致");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 可重取工具**绝不能被归档**（零行为漂移）。
    #[test]
    fn refetchable_tool_ignores_archive_ctx() {
        let dir = temp_session_dir("refetchable");
        let ctx = crate::context::ArchiveCtx { session_dir: &dir, call_id: "call_grep_1" };
        let raw = (0..200).map(|i| format!("f.rs:{i}: 命中")).collect::<Vec<_>>().join("\n");

        let with_ctx = normalize_tool_output_for_ingress_with_archive("grep", &raw, Some(&ctx));
        let without = normalize_tool_output_for_ingress("grep", &raw);
        assert_eq!(with_ctx, without, "可重取工具在有无 ctx 时输出必须完全一致");
        assert!(!with_ctx.contains("完整输出已归档"), "可重取工具不应产生归档引用");
        // 也不应写出任何归档文件
        assert!(!dir.join("tool_outputs").exists(), "可重取工具不应触发归档落盘");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 静默降级：ctx 为 None 时退回纯折叠，不 panic、不加引用。
    #[test]
    fn degrades_to_plain_fold_without_ctx() {
        let raw = "登录页元素\n".repeat(4000);
        let out = normalize_tool_output_for_ingress_with_archive("browser_interact", &raw, None);
        assert_eq!(out, normalize_tool_output_for_ingress("browser_interact", &raw));
        assert!(!out.contains("完整输出已归档"));
    }

    /// 静默降级：归档目录不可写时退回纯折叠（磁盘问题不得改变可见结果）。
    #[test]
    fn degrades_when_archive_io_fails() {
        // 用一个必定失败的 session_dir：把文件当目录用
        let base = std::env::temp_dir().join(format!("harness_bad_{}", uuid::Uuid::new_v4()));
        std::fs::write(&base, b"not a dir").unwrap();
        let ctx = crate::context::ArchiveCtx { session_dir: &base, call_id: "c" };

        let raw = "页面元素\n".repeat(4000);
        let out = normalize_tool_output_for_ingress_with_archive("browser_navigate", &raw, Some(&ctx));
        assert_eq!(
            out,
            normalize_tool_output_for_ingress("browser_navigate", &raw),
            "IO 失败必须静默降级为纯折叠"
        );
        assert!(!out.contains("完整输出已归档"));

        std::fs::remove_file(&base).ok();
    }

    /// load_browser_flow：steps 与避坑必须仍在可见区（头部 11000 字符不被破坏）。
    #[test]
    fn load_browser_flow_keeps_steps_visible_when_archived() {
        let dir = temp_session_dir("flow");
        let ctx = crate::context::ArchiveCtx { session_dir: &dir, call_id: "call_flow_1" };
        // 模拟流程文档：steps 在最前，长正文在后
        let steps = "```json\n{\"steps\":[{\"action\":\"navigate\"}]}\n```\n";
        let body = "流程正文说明\n".repeat(2000);
        let raw = format!("{steps}{body}");

        let out = normalize_tool_output_for_ingress_with_archive("load_browser_flow", &raw, Some(&ctx));
        assert!(out.contains("\"steps\""), "回放 steps 必须仍在可见区");
        assert!(out.contains("完整输出已归档"));
        // 全文归档，含被折叠掉的正文
        let archived = std::fs::read_to_string(dir.join("tool_outputs").join("call_flow_1.txt")).unwrap();
        assert_eq!(archived, raw);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// C2：同输入 + 同 call_id 两次调用，引用行逐字节相同（纯函数）。
    #[test]
    fn archive_reference_is_deterministic_across_calls() {
        let dir = temp_session_dir("deterministic");
        let ctx = crate::context::ArchiveCtx { session_dir: &dir, call_id: "call_same" };
        let raw = "页面元素\n".repeat(3000);
        let a = normalize_tool_output_for_ingress_with_archive("browser_batch", &raw, Some(&ctx));
        let b = normalize_tool_output_for_ingress_with_archive("browser_batch", &raw, Some(&ctx));
        assert_eq!(a, b, "同输入同 call_id 必须产出完全相同文本，否则前缀缓存漂移");
        std::fs::remove_dir_all(&dir).ok();
    }
}
