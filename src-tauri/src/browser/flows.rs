//! 浏览器调试流程固化（Browser Debug Flow Library）
//!
//! ## 为什么需要它
//!
//! 现状痛点（实测）：Agent 调试某个业务模块时，必须先 `probe_page` 探清控件类型与
//! 可操作方式。同一会话内第二次操作很快——因为 `session.rs` 的 ref 地图与页面状态
//! 还热着；一旦换会话或换模块，这些全部归零，只能从零反复试错。
//!
//! 已有的四套持久化机制都**不具备「可回放的控件操作序列」这一形态**：
//! - `.harness/skills/`：存可执行脚本/命令，不是操作步骤；
//! - `.harness/login_sop.md`：全局单文件模板，无站点维度，且只覆盖登录；
//! - `.harness/browser_secrets.json`：只存凭据值；
//! - `.harness/journal/*.jsonl`：逐条流水日志，只给人回放看。
//!
//! 本模块补的正是缺的那一维：**`host` × `flow` 的可回放 `browser_batch` steps 库**。
//!
//! ## 存储布局
//!
//! ```text
//! .harness/browser_flows/<host_slug>/<flow_slug>.md
//! ```
//!
//! 文件为「YAML frontmatter + 正文 + 一个 ```json 代码块」，其中 json 块与
//! `browser_batch` 的入参**同构**，下次可零转换直接回放。
//!
//! ## 硬性约束（防回退）
//!
//! 1. **只在 Agent 显式调用时落盘**：不在 `browser_batch` 成功路径上写任何文件，
//!    避免未经确认的半成品污染库。
//! 2. **严禁跨 host 复用**：`load` 时 host 必须匹配；未命中必须明确报「该站点暂无流程」，
//!    绝不静默 fallback 到其它 host——把 A 系统的选择器用在 B 系统上比不存更危险。
//! 3. **严禁明文口令**：`save` 时检测形似密码的明文并回告警，引导改用 `${secret:KEY}`。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// flow 名最大字符数（防止超长文件名与日志噪声）
const MAX_FLOW_NAME_CHARS: usize = 64;

/// 流程元数据（frontmatter 的强类型视图）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FlowMeta {
    pub flow: String,
    pub host: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub steps_count: usize,
    #[serde(default)]
    pub pitfalls: Vec<String>,
}

/// 保存结果回执
#[derive(Debug, Clone, Serialize)]
pub struct FlowSavedInfo {
    /// 相对于工作区的 POSIX 路径
    pub rel_path: String,
    pub created: bool,
    pub flow: String,
    pub host: String,
    pub steps_count: usize,
    pub success_count: u32,
    pub warnings: Vec<String>,
}

pub fn flows_root(workspace: &Path) -> PathBuf {
    workspace.join(".harness").join("browser_flows")
}

/// 从 URL 派生站点标识（host[:port]）
///
/// 只保留 scheme 之后、第一个路径分隔符之前的部分；端口保留，因为
/// `127.0.0.1:8080` 与 `127.0.0.1:9090` 是完全不同的系统。
pub fn host_from_url(url: &str) -> String {
    let trimmed = url.trim();
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("");
    authority.trim().to_lowercase()
}

/// 清洗 host：仅允许字母数字、`.`、`-`、`_`、`:` 及非 ASCII 字符（中文域名）
pub fn sanitize_host(host: &str) -> Result<String, String> {
    let trimmed = host.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err("host 不能为空（未激活浏览器会话时应显式传 host，如 127.0.0.1:8080）".into());
    }
    if trimmed.len() > 128 {
        return Err("host 过长（上限 128 字符）".into());
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let ok = ch.is_ascii_alphanumeric()
            || ch == '.'
            || ch == '-'
            || ch == '_'
            || ch == ':'
            || !ch.is_ascii();
        if !ok {
            return Err(format!(
                "host 含非法字符 `{ch}`（仅允许字母数字、`.`、`-`、`_`、`:`，如 127.0.0.1:8080）"
            ));
        }
        out.push(ch);
    }
    Ok(out)
}

/// 清洗 flow 名：允许中文/字母/数字/下划线/连字符/空格，禁止路径分隔符
///
/// 与 `skills::sanitize_skill_name` 的差异：**必须支持中文**（业务模块名天然是
/// 「新增机构」「导出报表」这类中文），否则每次都得让 Agent 先翻译一遍。
pub fn sanitize_flow_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("flow 名称不能为空（如 login / 新增机构 / 导出报表）".into());
    }
    if trimmed.chars().count() > MAX_FLOW_NAME_CHARS {
        return Err(format!("flow 名称过长（上限 {MAX_FLOW_NAME_CHARS} 字符）"));
    }
    for ch in trimmed.chars() {
        if ch == '/' || ch == '\\' {
            return Err(format!("flow 名称不允许包含路径分隔符 `{ch}`"));
        }
        if ch == ':' || ch == '*' || ch == '?' || ch == '"' || ch == '<' || ch == '>' || ch == '|'
        {
            return Err(format!("flow 名称不允许包含文件名非法字符 `{ch}`"));
        }
        if ch.is_control() {
            return Err("flow 名称不允许包含控制字符".into());
        }
    }
    Ok(trimmed.replace(' ', "-"))
}

/// 派生实际目录名
///
/// **Windows 文件系统不允许目录名包含 `:`**（实测报 os error 267「目录名称无效」），
/// 而 `127.0.0.1:8080` 这种带端口的 host 是常态。因此 host 必须 slug 化后才能当目录名：
/// `127.0.0.1:8080` → `127.0.0.1_8080`。frontmatter 里仍保留原始 host 原文，索引展示用它。
pub fn host_dir_name(host: &str) -> Result<String, String> {
    let host = sanitize_host(host)?;
    let mut out = String::with_capacity(host.len());
    for ch in host.chars() {
        let ok = ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' || !ch.is_ascii();
        out.push(if ok { ch } else { '_' });
    }
    // Windows 还禁止目录名以句点或空格结尾
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        return Err("host 无法派生出合法目录名（全为非法字符）".into());
    }
    Ok(out)
}

pub fn flow_path(workspace: &Path, host: &str, flow: &str) -> Result<PathBuf, String> {
    let host_dir = host_dir_name(host)?;
    let flow = sanitize_flow_name(flow)?;
    Ok(flows_root(workspace).join(host_dir).join(format!("{flow}.md")))
}

/// 相对工作区的 POSIX 路径（用于回执与提示）
fn rel_posix(workspace: &Path, path: &Path) -> String {
    path
        .strip_prefix(workspace)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 解析 frontmatter（`---` 包围的 `key: value`）
fn parse_frontmatter(content: &str) -> (Vec<(String, String)>, usize) {
    let lines: Vec<&str> = content.lines().collect();
    if lines.first().map(|s| s.trim()) != Some("---") {
        return (Vec::new(), 0);
    }
    let mut fields = Vec::new();
    for (i, line) in lines.iter().enumerate().skip(1) {
        let line = line.trim();
        if line == "---" {
            return (fields, i + 1);
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !key.is_empty() {
                fields.push((key, val));
            }
        }
    }
    (fields, 0)
}

fn field<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// 从流程文件正文中提取可回放的 `{"steps": [...], "detail": ...}` JSON 文本
pub fn extract_steps_json(content: &str) -> Option<String> {
    let fence_start = content.find("```json")?;
    let body_start = fence_start + "```json".len();
    let rest = &content[body_start..];
    let fence_end = rest.find("```")?;
    let body = rest[..fence_end].trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

/// 读取单个流程的元数据 + 原始正文
pub async fn read_flow(
    workspace: &Path,
    host: &str,
    flow: &str,
) -> Result<(FlowMeta, String), String> {
    let path = flow_path(workspace, host, flow)?;
    let content = tokio::fs::read_to_string(&path).await.map_err(|e| {
        format!(
            "该站点暂无流程 `{}`（{host}）：读取 {} 失败（{e}）。\n\
             > 这是新模块，请正常探查控件后用 browser_batch 跑通，再主动调用 save_browser_flow 固化。",
            sanitize_flow_name(flow).unwrap_or_else(|_| flow.to_string()),
            rel_posix(workspace, &path)
        )
    })?;

    let (fields, _) = parse_frontmatter(&content);
    let meta = FlowMeta {
        flow: field(&fields, "flow")
            .map(|s| s.to_string())
            .unwrap_or_else(|| flow.to_string()),
        host: field(&fields, "host")
            .map(|s| s.to_string())
            .unwrap_or_else(|| host.to_string()),
        goal: field(&fields, "goal").unwrap_or("").to_string(),
        url: field(&fields, "url").unwrap_or("").to_string(),
        created_at: field(&fields, "created_at").unwrap_or("").to_string(),
        updated_at: field(&fields, "updated_at").unwrap_or("").to_string(),
        success_count: field(&fields, "success_count")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        steps_count: field(&fields, "steps_count")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        pitfalls: body_pitfalls(&content),
    };
    Ok((meta, content))
}

/// 从正文 `## 关键避坑` 段提取条目（用于更新时合并去重）
fn body_pitfalls(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## ") {
            in_section = trimmed.contains("关键避坑");
            continue;
        }
        if in_section {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let item = item.trim();
                if !item.is_empty() {
                    out.push(item.to_string());
                }
            }
        }
    }
    out
}

/// 检测形似明文口令的填值（应改用 `${secret:KEY}`）
fn plaintext_secret_warnings(steps: &[Value]) -> Vec<String> {
    let mut warnings = Vec::new();
    for (idx, step) in steps.iter().enumerate() {
        let op = step.get("op").and_then(|v| v.as_str()).unwrap_or("");
        if op != "fill" && op != "type" {
            continue;
        }
        let value = step.get("value").and_then(|v| v.as_str()).unwrap_or("");
        if value.is_empty() || value.contains("${secret:") {
            continue;
        }
        let marker = format!(
            "{} {} {}",
            step.get("target").and_then(|v| v.as_str()).unwrap_or(""),
            step.get("desc").and_then(|v| v.as_str()).unwrap_or(""),
            step.get("op").and_then(|v| v.as_str()).unwrap_or("")
        )
        .to_lowercase();
        if marker.contains("password")
            || marker.contains("passwd")
            || marker.contains("pwd")
            || marker.contains("密码")
            || marker.contains("口令")
            || marker.contains("token")
            || marker.contains("secret")
        {
            warnings.push(format!(
                "第 {} 步（{}）疑似明文口令，已照存但强烈建议改为 `${{secret:KEY}}` 占位符——明文会进入对话上下文与数据库。",
                idx + 1,
                step.get("target").and_then(|v| v.as_str()).unwrap_or("<无 target>")
            ));
        }
    }
    warnings
}

fn render_flow(
    meta: &FlowMeta,
    steps: &Value,
    selectors: Option<&Value>,
    notes: &str,
) -> Result<String, String> {
    let replay = json!({
        "steps": steps.clone(),
        "detail": "diff"
    });
    let replay_text =
        serde_json::to_string_pretty(&replay).map_err(|e| format!("序列化 steps 失败: {e}"))?;

    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("flow: {}\n", meta.flow));
    out.push_str(&format!("host: {}\n", meta.host));
    out.push_str(&format!("goal: {}\n", meta.goal));
    out.push_str(&format!("url: {}\n", meta.url));
    out.push_str(&format!("created_at: {}\n", meta.created_at));
    out.push_str(&format!("updated_at: {}\n", meta.updated_at));
    out.push_str(&format!("success_count: {}\n", meta.success_count));
    out.push_str(&format!("steps_count: {}\n", meta.steps_count));
    out.push_str("---\n\n");

    out.push_str(&format!("# 浏览器调试流程：{}\n\n", meta.flow));
    out.push_str("> 本文件由 `save_browser_flow` 主动落盘，`load_browser_flow` 读取。\n");
    out.push_str("> 下方 json 块与 `browser_batch` 入参**同构**，可直接零转换回放。\n\n");

    out.push_str("## 目标\n");
    if meta.goal.is_empty() {
        out.push_str("（未填写）\n");
    } else {
        out.push_str(&format!("{}\n", meta.goal));
    }
    out.push('\n');

    if !meta.url.is_empty() {
        out.push_str("## 入口 URL\n");
        out.push_str(&format!("{}\n\n", meta.url));
    }

    out.push_str("## 回放（可直接交给 browser_batch）\n```json\n");
    out.push_str(&replay_text);
    out.push_str("\n```\n\n");

    out.push_str("## 关键避坑\n");
    if meta.pitfalls.is_empty() {
        out.push_str("（暂无，下次遇到坑请用 save_browser_flow 的 pitfalls 追加）\n");
    } else {
        for p in &meta.pitfalls {
            out.push_str(&format!("- {p}\n"));
        }
    }
    out.push('\n');

    if let Some(sel) = selectors {
        if !sel.is_null() {
            out.push_str("## 选择器备忘\n```json\n");
            out.push_str(&serde_json::to_string_pretty(sel).unwrap_or_else(|_| "{}".into()));
            out.push_str("\n```\n\n");
        }
    }

    if !notes.trim().is_empty() {
        out.push_str("## 备注\n");
        out.push_str(notes.trim());
        out.push_str("\n\n");
    }

    Ok(out)
}

/// 保存或更新流程
///
/// 更新语义（同名同 host 再存）：`steps` 整体覆盖（以最新跑通的为准）、
/// `pitfalls` 合并去重（历史踩坑不丢）、`success_count` 递增、`created_at` 保留。
/// 这也是「同一模块第二次调试很容易」能跨会话延续的关键。
pub async fn save_flow(
    workspace: &Path,
    host: &str,
    flow: &str,
    goal: &str,
    url: &str,
    steps: &[Value],
    pitfalls: &[String],
    selectors: Option<&Value>,
    notes: &str,
) -> Result<FlowSavedInfo, String> {
    if workspace.as_os_str().is_empty() {
        return Err("工作区路径为空，无法落盘浏览器流程".into());
    }
    if steps.is_empty() {
        return Err("steps 不能为空：请把本次**已验证跑通**的 browser_batch steps 原样传入".into());
    }
    let path = flow_path(workspace, host, flow)?;
    let clean_host = sanitize_host(host)?;
    let clean_flow = sanitize_flow_name(flow)?;

    let mut warnings = plaintext_secret_warnings(steps);

    let (created, prev_meta) = match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            let (fields, _) = parse_frontmatter(&content);
            let prev = FlowMeta {
                flow: field(&fields, "flow").unwrap_or(&clean_flow).to_string(),
                host: field(&fields, "host").unwrap_or(&clean_host).to_string(),
                goal: field(&fields, "goal").unwrap_or("").to_string(),
                url: field(&fields, "url").unwrap_or("").to_string(),
                created_at: field(&fields, "created_at").unwrap_or("").to_string(),
                updated_at: field(&fields, "updated_at").unwrap_or("").to_string(),
                success_count: field(&fields, "success_count")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                steps_count: field(&fields, "steps_count")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                pitfalls: body_pitfalls(&content),
            };
            (false, Some(prev))
        }
        Err(_) => (true, None),
    };

    let stamp = now_stamp();
    let mut merged_pitfalls: Vec<String> = prev_meta
        .as_ref()
        .map(|m| m.pitfalls.clone())
        .unwrap_or_default();
    for p in pitfalls {
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        if merged_pitfalls.iter().any(|existing| existing.trim() == p) {
            continue;
        }
        merged_pitfalls.push(p.to_string());
    }

    let meta = FlowMeta {
        flow: clean_flow.clone(),
        host: clean_host.clone(),
        goal: if goal.trim().is_empty() {
            prev_meta
                .as_ref()
                .map(|m| m.goal.clone())
                .unwrap_or_default()
        } else {
            goal.trim().to_string()
        },
        url: if url.trim().is_empty() {
            prev_meta
                .as_ref()
                .map(|m| m.url.clone())
                .unwrap_or_default()
        } else {
            url.trim().to_string()
        },
        created_at: prev_meta
            .as_ref()
            .map(|m| m.created_at.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| stamp.clone()),
        updated_at: stamp,
        success_count: prev_meta.as_ref().map(|m| m.success_count + 1).unwrap_or(1),
        steps_count: steps.len(),
        pitfalls: merged_pitfalls,
    };

    let steps_value = Value::Array(steps.to_vec());
    let rendered = render_flow(&meta, &steps_value, selectors, notes)?;

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建流程目录失败（{}）: {e}", parent.display()))?;
    }
    tokio::fs::write(&path, rendered)
        .await
        .map_err(|e| format!("写入流程文件失败（{}）: {e}", path.display()))?;

    if !created
        && prev_meta
            .as_ref()
            .map(|m| m.steps_count > 0 && m.steps_count != steps.len())
            .unwrap_or(false)
    {
        warnings.push(format!(
            "本次 steps 数量由 {} 变为 {}，已按最新跑通的序列整体覆盖（历史避坑条目已保留）。",
            prev_meta.map(|m| m.steps_count).unwrap_or(0),
            steps.len()
        ));
    }

    Ok(FlowSavedInfo {
        rel_path: rel_posix(workspace, &path),
        created,
        flow: clean_flow,
        host: clean_host,
        steps_count: steps.len(),
        success_count: meta.success_count,
        warnings,
    })
}

/// 列出流程索引（host 为空则列出全部站点）
pub async fn list_flows(workspace: &Path, host: Option<&str>) -> Result<String, String> {
    let root = flows_root(workspace);
    if !root.exists() {
        return Ok(
            "该工作区尚未固化任何浏览器调试流程（`.harness/browser_flows/` 不存在）。\n\
             > 首次调试某模块时正常探查，跑通后调用 `save_browser_flow` 固化，下次即可直接 `load_browser_flow` 回放。"
                .into(),
        );
    }

    let host_filter = host.map(|h| host_dir_name(h)).transpose()?;
    let mut hosts = Vec::new();
    let mut dir = tokio::fs::read_dir(&root)
        .await
        .map_err(|e| format!("读取流程目录失败: {e}"))?;
    while let Some(entry) = dir.next_entry().await.map_err(|e| e.to_string())? {
        if !entry.file_type().await.map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        let host_name = entry.file_name().to_string_lossy().to_string();
        if let Some(ref f) = host_filter {
            if &host_name != f {
                continue;
            }
        }
        hosts.push(host_name);
    }
    hosts.sort();

    if hosts.is_empty() {
        return Ok(match host_filter {
            Some(h) => format!(
                "站点 `{h}` 尚未固化任何流程。请正常探查控件并跑通后，主动调用 `save_browser_flow`（host=\"{h}\"）固化。"
            ),
            None => "当前工作区流程库为空。".to_string(),
        });
    }

    let mut out = String::new();
    out.push_str("## 已固化的浏览器调试流程\n\n");
    for host_name in &hosts {
        let dir_path = root.join(host_name);
        let mut files = Vec::new();
        let mut fd = tokio::fs::read_dir(&dir_path)
            .await
            .map_err(|e| format!("读取站点目录失败: {e}"))?;
        while let Some(f) = fd.next_entry().await.map_err(|e| e.to_string())? {
            let name = f.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".md") {
                files.push(stem.to_string());
            }
        }
        files.sort();

        // 目录名是 slug（`127.0.0.1_8080`），展示时优先用 frontmatter 里的原始 host 原文
        let mut display_host = host_name.clone();
        let mut entries = Vec::new();
        for stem in &files {
            match read_flow(workspace, host_name, stem).await {
                Ok((meta, _)) => {
                    if !meta.host.is_empty() {
                        display_host = meta.host.clone();
                    }
                    entries.push(Ok(meta));
                }
                Err(_) => entries.push(Err(stem.clone())),
            }
        }
        out.push_str(&format!("### {display_host}\n"));
        for entry in entries {
            match entry {
                Ok(meta) => {
                    out.push_str(&format!(
                        "- `{}`（{} 步 · 累计成功 {} 次 · 更新于 {}）{}",
                        meta.flow,
                        meta.steps_count,
                        meta.success_count,
                        if meta.updated_at.is_empty() {
                            "-"
                        } else {
                            &meta.updated_at
                        },
                        if meta.goal.is_empty() {
                            "\n".to_string()
                        } else {
                            format!(" — {}\n", meta.goal)
                        }
                    ));
                }
                Err(stem) => {
                    out.push_str(&format!("- `{}`（文件无法解析）\n", stem));
                }
            }
        }
        out.push('\n');
    }
    out.push_str("> 用 `load_browser_flow(flow=\"<名称>\")` 取出完整步骤，直接回放。\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_ws(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "harness_flows_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn test_host_from_url() {
        assert_eq!(
            host_from_url("http://127.0.0.1:8080/#/login"),
            "127.0.0.1:8080"
        );
        assert_eq!(
            host_from_url("https://Example.com/a/b?x=1"),
            "example.com"
        );
        assert_eq!(host_from_url("127.0.0.1:9090"), "127.0.0.1:9090");
        assert_eq!(host_from_url(""), "");
    }

    #[test]
    fn test_sanitize_names() {
        assert!(sanitize_host("127.0.0.1:8080").is_ok());
        assert!(sanitize_host("a/b").is_err());
        assert!(sanitize_host("  ").is_err());
        // 中文 flow 名必须放行，这是业务模块的常态
        assert_eq!(sanitize_flow_name("新增机构").unwrap(), "新增机构");
        assert_eq!(sanitize_flow_name(" 导出 报表 ").unwrap(), "导出-报表");
        assert!(sanitize_flow_name("a/b").is_err());
        assert!(sanitize_flow_name("").is_err());
        assert!(sanitize_flow_name("a:b").is_err());
    }

    #[test]
    fn test_plaintext_secret_warning() {
        let steps = vec![
            json!({"op": "fill", "target": "input[type=password]", "value": "123456"}),
            json!({"op": "fill", "target": "input[type=password]", "value": "${secret:login_pwd}"}),
            json!({"op": "fill", "target": "input[name=username]", "value": "admin"}),
        ];
        let warnings = plaintext_secret_warnings(&steps);
        assert_eq!(warnings.len(), 1);
    }

    #[tokio::test]
    async fn test_save_then_read_roundtrip() {
        let ws = tmp_ws("roundtrip");
        let steps = vec![
            json!({"op": "wait_for_selector", "target": "input[type=password]"}),
            json!({"op": "fill", "target": "input[name=username]", "value": "admin"}),
            json!({"op": "click", "target": "button:has-text('登录')"}),
        ];
        let info = save_flow(
            &ws,
            "127.0.0.1:8080",
            "login",
            "登录系统",
            "http://127.0.0.1:8080/#/login",
            &steps,
            &["机构弹窗可能不出现，加 optional".to_string()],
            Some(&json!({"account": "input[name=username]"})),
            "",
        )
        .await
        .unwrap();
        assert!(info.created);
        assert_eq!(info.steps_count, 3);
        assert_eq!(info.success_count, 1);

        let (meta, content) = read_flow(&ws, "127.0.0.1:8080", "login").await.unwrap();
        assert_eq!(meta.flow, "login");
        assert_eq!(meta.steps_count, 3);
        assert_eq!(meta.goal, "登录系统");
        assert_eq!(meta.pitfalls.len(), 1);

        // 回放块必须能解析回 3 步（零转换回放的关键保证）
        let json_text = extract_steps_json(&content).expect("应能提取回放 json 块");
        let parsed: Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed["steps"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_update_overwrites_steps_and_merges_pitfalls() {
        let ws = tmp_ws("update");
        let v1 = vec![json!({"op": "click", "target": "#a"})];
        save_flow(
            &ws, "h:1", "流程A", "", "", &v1, &["坑一".to_string()], None, "",
        )
        .await
        .unwrap();

        let v2 = vec![
            json!({"op": "click", "target": "#a"}),
            json!({"op": "click", "target": "#b"}),
        ];
        let info = save_flow(
            &ws,
            "h:1",
            "流程A",
            "目标二",
            "",
            &v2,
            &["坑一".to_string(), "坑二".to_string()],
            None,
            "备注",
        )
        .await
        .unwrap();
        assert!(!info.created);
        assert_eq!(info.success_count, 2);

        let (meta, _) = read_flow(&ws, "h:1", "流程A").await.unwrap();
        assert_eq!(meta.steps_count, 2, "steps 应按最新序列整体覆盖");
        assert_eq!(meta.success_count, 2);
        assert_eq!(meta.goal, "目标二");
        assert_eq!(meta.pitfalls, vec!["坑一".to_string(), "坑二".to_string()]);
    }

    #[tokio::test]
    async fn test_cross_host_miss_is_explicit_error() {
        let ws = tmp_ws("crosshost");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "a.example:80", "登录", "", "", &steps, &[], None, "")
            .await
            .unwrap();

        // B 站点必须明确报「暂无流程」，绝不能静默拿到 A 站点的步骤
        let err = read_flow(&ws, "b.example:80", "登录").await.unwrap_err();
        assert!(err.contains("该站点暂无流程"), "实际错误: {err}");
    }

    #[tokio::test]
    async fn test_list_flows_index() {
        let ws = tmp_ws("list");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "h:1", "新增机构", "开机构", "", &steps, &[], None, "")
            .await
            .unwrap();
        save_flow(&ws, "h:1", "导出报表", "导数据", "", &steps, &[], None, "")
            .await
            .unwrap();
        let out = list_flows(&ws, None).await.unwrap();
        assert!(
            out.contains("### h:1"),
            "索引应展示 frontmatter 原始 host 而非 slug：{out}"
        );
        assert!(out.contains("新增机构"));
        assert!(out.contains("导出报表"));
    }
}
