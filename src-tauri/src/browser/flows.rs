//! 浏览器调试流程固化（Browser Debug Flow Library）
//!
//! ## 为什么需要它
//!
//! 现状痛点（实测）：Agent 调试某个业务模块时，必须先 `probe_page` 探清控件类型与
//! 可操作方式。同一会话内第二次操作很快——因为 `session.rs` 的 ref 地图与页面状态
//! 还热着；一旦换会话或换模块，这些全部归零，只能从零反复试错。
//!
//! 已有的持久化机制都**不具备「可回放的控件操作序列」这一形态**：
//! - `.harness/skills/`：存可执行脚本/命令，不是操作步骤；
//! - `.harness/browser_secrets.json`：只存凭据值；
//! - `.harness/journal/*.jsonl`：逐条流水日志，只给人回放看。
//!
//! 本模块补的正是缺的那一维：**`app` × `flow` 的可回放 `browser_batch` steps 库**。
//!
//! ## 存储布局（2026-12-03 按 app 维度重构）
//!
//! ```text
//! .harness/browser_flows/<app_slug>/<flow_slug>.md
//! ```
//!
//! **host 不再参与存储路径**。历史事故：`save` 用调用方手填 host（常漏端口）派目录、
//! `load` 用页面 URL 派 host（必带端口），两条链路不同源 → 同一站点裂成
//! `192.168.200.97/` 与 `192.168.200.97_5611/` 两个目录，`list` 看得见、`load` 读不到。
//! 升维为 `app` 一级维度后，同一 app 用任何地址访问都只有一份流程文件，
//! 访问过的地址累积进 frontmatter 的 `origins` 列表。
//!
//! 文件为「YAML frontmatter + 正文 + 一个 ```json 代码块」，其中 json 块与
//! `browser_batch` 的入参**同构**，下次可零转换直接回放。
//!
//! ## 硬性约束（防回退）
//!
//! 1. **只在 Agent 显式调用时落盘**：不在 `browser_batch` 成功路径上写任何文件，
//!    避免未经确认的半成品污染库。
//! 2. **严禁跨 app 复用**：`load` 只在当前 app 目录内查找，绝不静默 fallback 到其它 app
//!    ——把 A 系统的选择器用在 B 系统上比不存更危险。且不同 app 的 host 允许重复，
//!    任何跨 app 的 host 反查都会引入错误归并，必须禁止。
//! 3. **严禁明文口令**：`save` 时检测形似密码的明文并回告警，引导改用 `${secret:KEY}`。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// flow 名最大字符数（防止超长文件名与日志噪声）
const MAX_FLOW_NAME_CHARS: usize = 64;

/// app 名最大字符数（防止超长目录名）
const MAX_APP_NAME_CHARS: usize = 64;

/// pitfalls 条数上限（防止长期反复调试导致无限累积）
const MAX_PITFALLS: usize = 40;

/// pitfalls 字符总量上限（防单条超长描述撑爆文件）
const MAX_PITFALLS_CHARS: usize = 8000;

/// 裁剪 pitfalls 到合法上限，返回 (保留列表, 淘汰条数)
///
/// 淘汰策略：合并后按写入顺序保留**最近的**，从头部丢最老的。
/// 不做时间戳排序——现有 frontmatter 无逐条时间，新条目 append 到尾部，
/// 因此「从头部丢」恒等于「丢最老」。先按条数裁，再按字符总量裁，
/// 两轮都从头部丢，保证最新写入的条目一定存活。
fn clamp_pitfalls(items: Vec<String>) -> (Vec<String>, usize) {
    let mut out = items;
    let mut dropped = 0usize;

    // ① 条数上限
    if out.len() > MAX_PITFALLS {
        let excess = out.len() - MAX_PITFALLS;
        out.drain(..excess);
        dropped += excess;
    }

    // ② 字符总量上限（从头部继续丢，直到总量达标或只剩 1 条）
    let total_chars = |v: &Vec<String>| -> usize {
        v.iter().map(|s| s.chars().count()).sum::<usize>() + v.len().saturating_sub(1)
    };
    while out.len() > 1 && total_chars(&out) > MAX_PITFALLS_CHARS {
        out.remove(0);
        dropped += 1;
    }
    // 极端情形：单条本身超上限 → 字符截断（用 chars().take 保证字符边界）
    if out.len() == 1 && total_chars(&out) > MAX_PITFALLS_CHARS {
        let truncated: String = out[0].chars().take(MAX_PITFALLS_CHARS).collect();
        out[0] = truncated;
    }

    (out, dropped)
}

/// 流程元数据（frontmatter 的强类型视图）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FlowMeta {
    pub flow: String,
    /// 所属 app（一级维度，展示名）
    #[serde(default)]
    pub app: String,
    /// app 的真正唯一键：项目绝对路径（同名不同路径项目靠它区分）
    #[serde(default)]
    pub app_path: String,
    /// 该 app 已验证过的 host 列表（save 时幂等追加，回放时做反向校验）
    #[serde(default)]
    pub origins: Vec<String>,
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
    /// 所属 app 展示名
    pub app: String,
    /// 本次记录的 origin（host[:port]，可能为空）
    pub origin: String,
    /// 该 flow 累积的完整 origins 列表
    pub origins: Vec<String>,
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

/// 清洗 app 名：允许中文/字母/数字/下划线/连字符/点/空格，禁止路径分隔符
///
/// 与 `sanitize_flow_name` 同口径（业务 app 名天然含中文，如「客户后台」），
/// 空格转 `-` 后作为目录名。
pub fn sanitize_app_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("app 名称不能为空（默认取当前项目目录名，也可显式传如 harness_go-web）".into());
    }
    if trimmed.chars().count() > MAX_APP_NAME_CHARS {
        return Err(format!("app 名称过长（上限 {MAX_APP_NAME_CHARS} 字符）"));
    }
    for ch in trimmed.chars() {
        if ch == '/' || ch == '\\' {
            return Err(format!("app 名称不允许包含路径分隔符 `{ch}`"));
        }
        if ch == ':' || ch == '*' || ch == '?' || ch == '"' || ch == '<' || ch == '>' || ch == '|' {
            return Err(format!("app 名称不允许包含文件名非法字符 `{ch}`"));
        }
        if ch.is_control() {
            return Err("app 名称不允许包含控制字符".into());
        }
    }
    let mut out = trimmed.replace(' ', "-");
    // Windows 禁止目录名以句点或空格结尾
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        return Err("app 名称清洗后为空（全为非法字符）".into());
    }
    Ok(out)
}

/// 由项目绝对路径派生默认 app 名（取目录名）
pub fn app_name_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().to_string();
    sanitize_app_name(&name).ok()
}

/// app 目录路径：`.harness/browser_flows/<app_slug>/`
///
/// 单独抽出的原因：`flow_path` 与 `list_flow_names` 都需要 app 目录本身。
/// 历史写法是构造一个假 flow 名 `_probe_` 再取其 `parent()`，语义极差
/// （虽然 `sanitize_flow_name("_probe_")` 合法，但它对读者是纯粹的噪音）。
pub fn app_dir(workspace: &Path, app: &str) -> Result<PathBuf, String> {
    let app = sanitize_app_name(app)?;
    Ok(flows_root(workspace).join(app))
}

/// 流程文件路径：`.harness/browser_flows/<app_slug>/<flow_slug>.md`
///
/// **host 不参与路径**——同一 app 用任何地址访问都只有一份流程文件。
pub fn flow_path(workspace: &Path, app: &str, flow: &str) -> Result<PathBuf, String> {
    let dir = app_dir(workspace, app)?;
    let flow = sanitize_flow_name(flow)?;
    Ok(dir.join(format!("{flow}.md")))
}

/// 列出流程库中已存在的全部 app 目录名（用于诊断提示与候选展示）
pub async fn list_app_dirs(workspace: &Path) -> Vec<String> {
    let root = flows_root(workspace);
    let mut out = Vec::new();
    let Ok(mut dir) = tokio::fs::read_dir(&root).await else {
        return out;
    };
    while let Ok(Some(entry)) = dir.next_entry().await {
        if !entry.file_type().await.map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        out.push(entry.file_name().to_string_lossy().to_string());
    }
    out.sort();
    out
}

/// 列出某 app 目录下已固化的流程名
pub async fn list_flow_names(workspace: &Path, app: &str) -> Vec<String> {
    let Ok(dir) = app_dir(workspace, app) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
        return out;
    };
    while let Ok(Some(f)) = rd.next_entry().await {
        let name = f.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".md") {
            out.push(stem.to_string());
        }
    }
    out.sort();
    out
}

/// origins 幂等追加：已存在则原样返回，否则追加到末尾
pub fn merge_origin(origins: &[String], origin: &str) -> Vec<String> {
    let mut out = origins.to_vec();
    let o = origin.trim();
    if o.is_empty() {
        return out;
    }
    if !out.iter().any(|x| x.trim() == o) {
        out.push(o.to_string());
    }
    out
}

/// 当前 host 是否在该 flow 已验证的 origins 内（用于回放反向校验）
pub fn origin_is_known(origins: &[String], host: &str) -> bool {
    let h = host.trim().to_lowercase();
    if h.is_empty() {
        return false;
    }
    origins
        .iter()
        .any(|o| o.trim().to_lowercase() == h)
}

/// 组装 `load_browser_flow` 的返回文本（纯函数，便于体积契约测试）
///
/// **体积契约（防回退）**：只输出必要内容，**绝不附整份流程文档**。
/// 历史缺陷：旧实现末尾缀 `以下是完整流程文档`，导致 steps JSON / pitfalls /
/// frontmatter 各出现两次（实测 4496 字节的流程返回约 7700 字节，冗余约 58%）；
/// 且该返回被判 `NonReFetchable` 时还会额外落盘一份全量副本，冗余再被写一遍盘。
pub fn render_load_response(
    meta: &FlowMeta,
    content: &str,
    fallback_app: &str,
    origin_warning: &str,
) -> String {
    let replay = extract_steps_json(content).unwrap_or_else(|| "{}".to_string());
    let selectors_sec = extract_section(content, "选择器备忘");
    let notes_sec = extract_section(content, "备注");

    let mut out = format!(
        "### 已载入调试流程：`{}` @ app `{}`\n\
         - **目标**: {}\n\
         - **入口 URL**: {}\n\
         - **已验证地址**: {}\n\
         - **步骤数**: {} · **累计成功**: {} 次 · **更新于**: {}\n{}\n\
         ⚠️ 回放须知：下方 `steps` 为**已验证跑通过的历史序列**，请先按原样用 `browser_batch` 回放；\n\
         若某步失效，**只针对失败那一步局部修正后单独重发该步**，不要重发全部步骤\
         （重复贴全量步骤会污染上下文），**更不要整体推倒重探**。\n\n\
         ```json\n{replay}\n```\n\n\
         ### 关键避坑\n{}\n",
        meta.flow,
        if meta.app.is_empty() { fallback_app } else { &meta.app },
        if meta.goal.is_empty() { "-" } else { &meta.goal },
        if meta.url.is_empty() { "-" } else { &meta.url },
        if meta.origins.is_empty() {
            "-".to_string()
        } else {
            meta.origins.join("、")
        },
        meta.steps_count,
        meta.success_count,
        if meta.updated_at.is_empty() { "-" } else { &meta.updated_at },
        origin_warning,
        if meta.pitfalls.is_empty() {
            "（暂无记录）".to_string()
        } else {
            meta.pitfalls
                .iter()
                .map(|p| format!("- {}", p))
                .collect::<Vec<_>>()
                .join("\n")
        }
    );

    // 选择器备忘 / 备注仅在存在时输出（多数流程没有，避免占位噪声）
    if let Some(sel) = selectors_sec {
        out.push_str(&format!("\n### 选择器备忘\n```json\n{sel}\n```\n"));
    }
    if let Some(n) = notes_sec {
        out.push_str(&format!("\n### 备注\n{n}\n"));
    }
    out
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

/// 解析后的 frontmatter：标量键值 + 列表键值
///
/// 之所以要区分列表：`origins` 是多值的地址别名列表，形式为
/// ```text
/// origins:
///   - 192.168.200.97:5611
///   - 127.0.0.1:5611
/// ```
/// 旧的「只认 `key: value` 单行」解析器会把 `- x` 当成无 key 的行丢弃。
#[derive(Debug, Default)]
struct Frontmatter {
    scalars: Vec<(String, String)>,
    lists: Vec<(String, Vec<String>)>,
}

impl Frontmatter {
    fn scalar(&self, key: &str) -> Option<&str> {
        self.scalars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn list(&self, key: &str) -> Vec<String> {
        self.lists
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }
}

/// 解析 frontmatter（`---` 包围区域），同时支持标量与 `- item` 列表
fn parse_frontmatter(content: &str) -> Frontmatter {
    let mut fm = Frontmatter::default();
    let mut lines = content.lines();
    if lines.next().map(|s| s.trim()) != Some("---") {
        return fm;
    }
    // 当前正在收集列表的键（遇到 `key:` 后才可能出现 `- item`）
    let mut list_key: Option<String> = None;
    for line in lines {
        let raw = line;
        let trimmed = raw.trim();
        if trimmed == "---" {
            break;
        }
        if trimmed.is_empty() {
            continue;
        }
        // 列表项：`- item`（缩进可有可无，本文件由我们自己渲染）
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(ref key) = list_key {
                let val = item.trim().trim_matches('"').trim_matches('\'').to_string();
                if let Some(slot) = fm.lists.iter_mut().find(|(k, _)| k == key) {
                    slot.1.push(val);
                }
                continue;
            }
        }
        // 标量 / 列表起始：`key: value` 或 `key:`（value 空 → 后续是列表项）
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if key.is_empty() {
                continue;
            }
            if val.is_empty() {
                // 空值视为「下一行开始是列表」
                list_key = Some(key.clone());
                fm.lists.push((key, Vec::new()));
            } else {
                list_key = None;
                fm.scalars.push((key, val));
            }
        }
    }
    fm
}

/// 兼容旧调用点的标量取值（保留原签名语义）
fn field<'a>(fm: &'a Frontmatter, key: &str) -> Option<&'a str> {
    fm.scalar(key)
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

/// 提取 `## <heading>` 段落的正文（不含标题行本身）
///
/// 用途：`load_browser_flow` 需要把 `选择器备忘` / `备注` 单独摘出来，
/// 而不是把整份流程文档（含重复的 steps/pitfalls/frontmatter）再贴一遍。
///
/// **切片安全性**：所有偏移都来自 `find()` 返回的字节位置（天然落在字符边界），
/// 不使用任何字面量数字切片，遵守 `text/mod.rs::no_literal_byte_slicing_on_str_across_crate`
/// 的全库守卫。
pub fn extract_section(content: &str, heading: &str) -> Option<String> {
    let marker = format!("## {heading}");
    let start = content.find(&marker)?;
    // 从标题行之后开始（跳过该行剩余部分，含换行）
    let after_heading = start + marker.len();
    let rest = &content[after_heading..];
    let body_start = match rest.find('\n') {
        Some(nl) => after_heading + nl + 1,
        None => return None,
    };
    // 段落到下一个 `## ` 或文末为止
    let tail = &content[body_start..];
    let body_end = tail.find("\n## ").map(|p| body_start + p).unwrap_or(content.len());
    let body = content[body_start..body_end].trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

/// 只读 frontmatter 头部，返回元数据（**流式读取，读到第二个 `---` 立即停**）
///
/// 用途：`list_flows` 的索引展示只需要 frontmatter 字段，无需把正文读进内存。
///
/// ## 为什么必须流式（2026-12-03 修正）
///
/// 首版实现是 `read_to_string` 读全文后再截头部——注释写着「不读正文」但实际
/// IO 一点没省，只是省了 `body_pitfalls` 的 CPU 解析。而单 flow 文件完全可能
/// 涨到 20~30 KB（pitfalls 上限 8000 字符 + 长 steps），此时「读全文只为取
/// 头部 20 行」是实打实的浪费。现改为 `BufReader::lines()` 逐行读，
/// 遇到闭合的 `---` 立刻 `break`，后面再长的正文一个字节都不读。
///
/// `pitfalls` 字段恒为空（索引展示不需要，也不该为此读正文）。
pub async fn read_flow_meta(workspace: &Path, app: &str, flow: &str) -> Option<FlowMeta> {
    use tokio::io::AsyncBufReadExt;

    let path = flow_path(workspace, app, flow).ok()?;
    let file = tokio::fs::File::open(&path).await.ok()?;
    let mut reader = tokio::io::BufReader::new(file).lines();

    let mut head = String::new();
    let mut opened = false;
    loop {
        let next = match reader.next_line().await {
            Ok(v) => v,
            Err(_) => break,
        };
        let Some(line) = next else { break };
        let trimmed = line.trim();
        if trimmed == "---" {
            if !opened {
                // 首个分隔符：文件以 frontmatter 开头
                opened = true;
                head.push_str("---\n");
                continue;
            }
            // 第二个分隔符：frontmatter 结束，**立即停，不再读正文**
            head.push_str("---\n");
            break;
        }
        if !opened {
            // 首行不是 `---` → 无 frontmatter，放弃解析（避免无谓读完整个文件）
            return None;
        }
        head.push_str(&line);
        head.push('\n');
    }

    if !opened {
        return None;
    }
    let fm = parse_frontmatter(&head);
    Some(FlowMeta {
        flow: field(&fm, "flow")
            .map(|s| s.to_string())
            .unwrap_or_else(|| flow.to_string()),
        app: field(&fm, "app").map(|s| s.to_string()).unwrap_or_else(|| app.to_string()),
        app_path: field(&fm, "app_path").unwrap_or("").to_string(),
        origins: fm.list("origins"),
        goal: field(&fm, "goal").unwrap_or("").to_string(),
        url: field(&fm, "url").unwrap_or("").to_string(),
        created_at: field(&fm, "created_at").unwrap_or("").to_string(),
        updated_at: field(&fm, "updated_at").unwrap_or("").to_string(),
        success_count: field(&fm, "success_count").and_then(|s| s.parse().ok()).unwrap_or(0),
        steps_count: field(&fm, "steps_count").and_then(|s| s.parse().ok()).unwrap_or(0),
        // 索引展示不需要 pitfalls，也不为此读正文
        pitfalls: Vec::new(),
    })
}

/// 读取单个流程的元数据 + 原始正文
///
/// **只在 `app` 目录内查找**，绝不跨 app 兜底——不同 app 的 host 允许重复，
/// 任何跨 app 的归并都会让 A 系统的选择器被用到 B 系统上。
pub async fn read_flow(
    workspace: &Path,
    app: &str,
    flow: &str,
) -> Result<(FlowMeta, String), String> {
    let path = flow_path(workspace, app, flow)?;
    let clean_app = sanitize_app_name(app).unwrap_or_else(|_| app.to_string());
    let lookup_flow = sanitize_flow_name(flow).unwrap_or_else(|_| flow.to_string());
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) => {
            let mut msg = format!(
                "app `{clean_app}` 暂无流程 `{lookup_flow}`：读取 {} 失败（{e}）。",
                rel_posix(workspace, &path)
            );
            // 命中失败时把该 app 已存在的流程名列出来，避免 Agent 靠猜名字反复试错。
            let siblings = list_flow_names(workspace, &clean_app).await;
            if !siblings.is_empty() {
                msg.push_str(&format!(
                    "\n> 该 app 已固化流程：{}（请用其中之一作为 flow 重试）",
                    siblings.join("、")
                ));
            }
            let apps = list_app_dirs(workspace).await;
            if !apps.is_empty() {
                msg.push_str(&format!("\n> 流程库现有 app：{}", apps.join("；")));
            }
            msg.push_str(
                "\n> 这是新模块，请正常探查控件后用 browser_batch 跑通，再主动调用 save_browser_flow 固化。",
            );
            return Err(msg);
        }
    };

    let fm = parse_frontmatter(&content);
    let meta = FlowMeta {
        flow: field(&fm, "flow")
            .map(|s| s.to_string())
            .unwrap_or_else(|| flow.to_string()),
        app: field(&fm, "app")
            .map(|s| s.to_string())
            .unwrap_or_else(|| clean_app.clone()),
        app_path: field(&fm, "app_path").unwrap_or("").to_string(),
        origins: fm.list("origins"),
        goal: field(&fm, "goal").unwrap_or("").to_string(),
        url: field(&fm, "url").unwrap_or("").to_string(),
        created_at: field(&fm, "created_at").unwrap_or("").to_string(),
        updated_at: field(&fm, "updated_at").unwrap_or("").to_string(),
        success_count: field(&fm, "success_count")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        steps_count: field(&fm, "steps_count")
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
    out.push_str(&format!("app: {}\n", meta.app));
    if !meta.app_path.is_empty() {
        out.push_str(&format!("app_path: {}\n", meta.app_path));
    }
    // origins 以 YAML 列表形式落盘（多地址别名）
    if !meta.origins.is_empty() {
        out.push_str("origins:\n");
        for o in &meta.origins {
            out.push_str(&format!("  - {o}\n"));
        }
    }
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

    out.push_str("## 所属 app\n");
    out.push_str(&format!("{}", meta.app));
    if !meta.app_path.is_empty() {
        out.push_str(&format!("（`{}`）", meta.app_path));
    }
    out.push_str("\n\n");

    if !meta.origins.is_empty() {
        out.push_str("## 已验证的访问地址\n");
        out.push_str("> 同一 app 用以下任一路径访问都可直接回放此流程（host 不参与存储，因此只有一份文件）。\n");
        for o in &meta.origins {
            out.push_str(&format!("- `{o}`\n"));
        }
        out.push('\n');
    }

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
/// 更新语义（**同名同 app** 再存）：`steps` 整体覆盖（以最新跑通的为准）、
/// `pitfalls` 合并去重（历史踩坑不丢）、`origins` 幂等追加、`success_count` 递增、
/// `created_at` 保留。这也是「同一模块第二次调试很容易」能跨会话延续的关键。
///
/// ⚠️ **同一个 app 用不同地址访问永远只有一份文件**——origin 只作为
/// `origins` 别名记录，不参与路径。这正是「host 不再是一级维度」的核心收益。
#[allow(clippy::too_many_arguments)]
pub async fn save_flow(
    workspace: &Path,
    app: &str,
    app_path: &str,
    flow: &str,
    origin: &str,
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
    let clean_app = sanitize_app_name(app)?;
    let clean_flow = sanitize_flow_name(flow)?;
    let path = flows_root(workspace).join(&clean_app).join(format!("{clean_flow}.md"));

    let mut warnings = plaintext_secret_warnings(steps);

    let (created, prev_meta) = match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            let fm = parse_frontmatter(&content);
            let prev = FlowMeta {
                flow: field(&fm, "flow").unwrap_or(&clean_flow).to_string(),
                app: field(&fm, "app").unwrap_or(&clean_app).to_string(),
                app_path: field(&fm, "app_path").unwrap_or(app_path).to_string(),
                origins: fm.list("origins"),
                goal: field(&fm, "goal").unwrap_or("").to_string(),
                url: field(&fm, "url").unwrap_or("").to_string(),
                created_at: field(&fm, "created_at").unwrap_or("").to_string(),
                updated_at: field(&fm, "updated_at").unwrap_or("").to_string(),
                success_count: field(&fm, "success_count")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                steps_count: field(&fm, "steps_count")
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

    // pitfalls 封顶：只增不减会让单文件随调试次数无限膨胀（steps 是整体覆盖、
    // origins 是幂等追加，二者都有界，只有 pitfalls 无界）。
    // 超出上限时从头部淘汰最老条目，并告知 Agent 已丢失哪些历史。
    let (merged_pitfalls, dropped_pitfalls) = clamp_pitfalls(merged_pitfalls);
    if dropped_pitfalls > 0 {
        warnings.push(format!(
            "pitfalls 已达上限（{MAX_PITFALLS} 条 / {MAX_PITFALLS_CHARS} 字符），\
             已淘汰 {dropped_pitfalls} 条最早的避坑记录；最新写入的条目已保留。"
        ));
    }

    // origins 幂等追加：同一 app 换地址访问时累积，绝不产生重复条目
    let prev_origins = prev_meta
        .as_ref()
        .map(|m| m.origins.clone())
        .unwrap_or_default();
    let merged_origins = merge_origin(&prev_origins, origin);

    let meta = FlowMeta {
        flow: clean_flow.clone(),
        app: clean_app.clone(),
        app_path: prev_meta
            .as_ref()
            .map(|m| m.app_path.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| app_path.trim().to_string()),
        origins: merged_origins.clone(),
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
        app: clean_app,
        origin: origin.trim().to_string(),
        origins: merged_origins,
        steps_count: steps.len(),
        success_count: meta.success_count,
        warnings,
    })
}

/// 列出流程索引
///
/// - `app = Some(x)`：**只列该 app 下的流程**（严格按用户要求：默认只关心当前 app，
///   完全不在意其他 app 的流程，仅用一行提示告知「其他 app 存在」）。
/// - `app = None`：列出全部 app（供人工总览 / 用户明确要求时使用）。
pub async fn list_flows(workspace: &Path, app: Option<&str>) -> Result<String, String> {
    let root = flows_root(workspace);
    if !root.exists() {
        return Ok(
            "该工作区尚未固化任何浏览器调试流程（`.harness/browser_flows/` 不存在）。\n\
             > 首次调试某模块时正常探查，跑通后调用 `save_browser_flow` 固化，下次即可直接 `load_browser_flow` 回放。"
                .into(),
        );
    }

    let app_filter = app.map(sanitize_app_name).transpose()?;
    let mut apps = Vec::new();
    let mut dir = tokio::fs::read_dir(&root)
        .await
        .map_err(|e| format!("读取流程目录失败: {e}"))?;
    while let Some(entry) = dir.next_entry().await.map_err(|e| e.to_string())? {
        if !entry.file_type().await.map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        let app_name = entry.file_name().to_string_lossy().to_string();
        if let Some(ref f) = app_filter {
            if &app_name != f {
                continue;
            }
        }
        apps.push(app_name);
    }
    apps.sort();

    // 当前 app 无流程时，明确报「该 app 尚未固化」并附上其他 app 的存在性提示
    if apps.is_empty() {
        let all = list_app_dirs(workspace).await;
        return Ok(match app_filter {
            Some(a) => {
                let mut msg = format!("app `{a}` 尚未固化任何流程（当前项目）。");
                if !all.is_empty() {
                    msg.push_str(&format!(
                        "\n> 注意：流程库中还有其它 app（{}），但它们属于别的项目，**不要跨 app 套用**；\
                         如确需调试它们，请显式传 `app` 参数。",
                        all.join("；")
                    ));
                }
                msg.push_str(&format!(
                    "\n> 请正常探查控件并跑通后，主动调用 `save_browser_flow`（app=\"{a}\"）固化。"
                ));
                msg
            }
            None => "当前工作区流程库为空。".to_string(),
        });
    }

    let mut out = String::new();
    out.push_str("## 已固化的浏览器调试流程\n\n");
    for app_name in &apps {
        let files = list_flow_names(workspace, app_name).await;

        // 展示时优先用 frontmatter 里的 app 原文与 app_path（与人读一致）
        let mut display_app = app_name.clone();
        let mut display_path = String::new();
        let mut entries = Vec::new();
        // 索引展示只需 frontmatter：用 read_flow_meta 避免每个流程都读全文
        // （40 个 flow = 40 次全文读取 → 40 次头部读取），规避 N+1 读放大。
        for stem in &files {
            match read_flow_meta(workspace, app_name, stem).await {
                Some(meta) => {
                    if !meta.app.is_empty() {
                        display_app = meta.app.clone();
                    }
                    if !meta.app_path.is_empty() && display_path.is_empty() {
                        display_path = meta.app_path.clone();
                    }
                    entries.push(Ok(meta));
                }
                None => entries.push(Err(stem.clone())),
            }
        }
        out.push_str(&format!("### {display_app}"));
        if !display_path.is_empty() {
            out.push_str(&format!("（`{display_path}`）"));
        }
        out.push('\n');
        for entry in entries {
            match entry {
                Ok(meta) => {
                    let origins = if meta.origins.is_empty() {
                        String::new()
                    } else {
                        format!(" · 地址 {}", meta.origins.join("、"))
                    };
                    out.push_str(&format!(
                        "- `{}`（{} 步 · 累计成功 {} 次 · 更新于 {}{}）{}",
                        meta.flow,
                        meta.steps_count,
                        meta.success_count,
                        if meta.updated_at.is_empty() {
                            "-"
                        } else {
                            &meta.updated_at
                        },
                        origins,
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

    // 只列当前 app 时，附带告知还存在其他 app（不展开其流程，避免跨 app 误用）
    if app_filter.is_some() {
        let all = list_app_dirs(workspace).await;
        let others: Vec<&String> = all.iter().filter(|a| !apps.contains(a)).collect();
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(|s| s.to_string()).collect();
            out.push_str(&format!(
                "> 另有其他 app 的流程库（{}）属于别的项目，本次未加载——**严禁跨 app 套用选择器**。\n",
                names.join("；")
            ));
        }
    }
    out.push_str("> 用 `load_browser_flow(flow=\"<名称>\")` 取出完整步骤，直接回放。\n");
    // 轻量引导（不做强制校验）：不传 flow 时 tools 会降级为本索引，这本身有价值
    // （冷启动时 Agent 不知道流程叫什么，一次调用即可同时拿到候选名）。
    // 但已知流程名时直接传 flow 可省掉一次索引往返。
    out.push_str(
        "> 已知流程名时请直接传 `flow=\"<名称>\"` 一步取回 steps，可省去先拉索引的往返。\n",
    );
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
        // app 名与 flow 名同口径：允许中文、空格转 -、禁路径分隔符
        assert_eq!(sanitize_app_name("harness_go").unwrap(), "harness_go");
        assert_eq!(sanitize_app_name("客户 后台").unwrap(), "客户-后台");
        assert!(sanitize_app_name("a/b").is_err());
        assert!(sanitize_app_name("").is_err());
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

    #[test]
    fn test_merge_origin_is_idempotent() {
        let mut o: Vec<String> = Vec::new();
        o = merge_origin(&o, "192.168.200.97:5611");
        o = merge_origin(&o, "192.168.200.97:5611");
        assert_eq!(o, vec!["192.168.200.97:5611".to_string()], "重复 origin 不得产生重复条目");
        o = merge_origin(&o, "127.0.0.1:5611");
        assert_eq!(o.len(), 2, "不同 origin 应累积");
        // 空 origin 不参与记录
        assert_eq!(merge_origin(&o, "  ").len(), 2);
    }

    #[test]
    fn test_origin_is_known() {
        let origins = vec!["192.168.200.97:5611".to_string()];
        assert!(origin_is_known(&origins, "192.168.200.97:5611"));
        assert!(origin_is_known(&origins, " 192.168.200.97:5611 "));
        // 大小写不敏感（host 规范化为小写）
        assert!(origin_is_known(&origins, "192.168.200.97:5611"));
        // 未登记的地址必须判为未知（用于回放前的风险提示）
        assert!(!origin_is_known(&origins, "192.168.200.50:8080"));
        assert!(!origin_is_known(&origins, ""));
    }

    /// 核心回归测试：同一 app 用不同 host 访问，永远只有一份流程文件
    #[tokio::test]
    async fn test_same_app_multiple_origins_single_file() {
        let ws = tmp_ws("origins");
        let steps = vec![json!({"op": "click", "target": "#a"})];

        // 第一次：局域网地址
        save_flow(
            &ws, "harness_go", "F:\\WorkSpace\\Other\\harness_go", "登录",
            "192.168.200.97:5611", "登录", "http://192.168.200.97:5611/",
            &steps, &[], None, "",
        )
        .await
        .unwrap();
        // 第二次：本机地址（同一 app 不同 host）
        let info = save_flow(
            &ws, "harness_go", "F:\\WorkSpace\\Other\\harness_go", "登录",
            "127.0.0.1:5611", "登录", "http://127.0.0.1:5611/",
            &steps, &[], None, "",
        )
        .await
        .unwrap();
        assert!(!info.created, "同一 app 同 flow 应更新而非新建");
        assert_eq!(info.success_count, 2);
        assert_eq!(info.origins.len(), 2, "两个地址应累积进 origins");

        // 磁盘上只有一份文件，且 app 目录只有一层（host 不参与路径）
        let app_dir = flows_root(&ws).join("harness_go");
        let mut files = Vec::new();
        let mut rd = tokio::fs::read_dir(&app_dir).await.unwrap();
        while let Some(f) = rd.next_entry().await.unwrap() {
            files.push(f.file_name().to_string_lossy().to_string());
        }
        assert_eq!(files, vec!["登录.md".to_string()], "不得出现 host 子目录：{files:?}");

        let (meta, _) = read_flow(&ws, "harness_go", "登录").await.unwrap();
        assert_eq!(meta.app, "harness_go");
        assert_eq!(meta.origins.len(), 2);
        assert!(origin_is_known(&meta.origins, "192.168.200.97:5611"));
        assert!(origin_is_known(&meta.origins, "127.0.0.1:5611"));
    }

    /// 跨 app 隔离：不同 app 完全允许同名 flow 与相同 host，且互不可见
    #[tokio::test]
    async fn test_cross_app_isolation_with_same_host() {
        let ws = tmp_ws("appiso");
        let steps_a = vec![json!({"op": "click", "target": "#a"})];
        let steps_b = vec![
            json!({"op": "click", "target": "#b"}),
            json!({"op": "click", "target": "#c"}),
        ];

        // 两个不同 app 用了完全相同的 host（用户明确指出这是合法场景）
        save_flow(
            &ws, "appA", "F:\\proj\\A", "登录", "127.0.0.1:8080", "", "",
            &steps_a, &[], None, "",
        )
        .await
        .unwrap();
        save_flow(
            &ws, "appB", "F:\\proj\\B", "登录", "127.0.0.1:8080", "", "",
            &steps_b, &[], None, "",
        )
        .await
        .unwrap();

        // 各读各的，绝不互相串味
        let (ma, _) = read_flow(&ws, "appA", "登录").await.unwrap();
        let (mb, _) = read_flow(&ws, "appB", "登录").await.unwrap();
        assert_eq!(ma.steps_count, 1, "appA 不得读到 appB 的步骤");
        assert_eq!(mb.steps_count, 2, "appB 不得读到 appA 的步骤");
        assert_eq!(ma.app_path, "F:\\proj\\A");
        assert_eq!(mb.app_path, "F:\\proj\\B");

        // 不存在的 app 必须明确报错，绝不静默兜底到其它 app
        let err = read_flow(&ws, "appC", "登录").await.unwrap_err();
        assert!(err.contains("app `appC` 暂无流程"), "实际错误: {err}");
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
            "demo-app",
            "F:\\proj\\demo",
            "login",
            "127.0.0.1:8080",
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
        assert_eq!(info.origin, "127.0.0.1:8080");

        let (meta, content) = read_flow(&ws, "demo-app", "login").await.unwrap();
        assert_eq!(meta.flow, "login");
        assert_eq!(meta.app, "demo-app");
        assert_eq!(meta.steps_count, 3);
        assert_eq!(meta.goal, "登录系统");
        assert_eq!(meta.pitfalls.len(), 1);
        assert_eq!(meta.origins, vec!["127.0.0.1:8080".to_string()]);

        // 回放块必须能解析回 3 步（零转换回放的关键保证）
        let json_text = extract_steps_json(&content).expect("应能提取回放 json 块");
        let parsed: Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed["steps"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_update_overwrites_steps_and_merges_pitfalls() {
        let ws = tmp_ws("update");
        let v1 = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "appX", "", "流程A", "h:1", "", "", &v1, &["坑一".to_string()], None, "")
            .await
            .unwrap();

        let v2 = vec![
            json!({"op": "click", "target": "#a"}),
            json!({"op": "click", "target": "#b"}),
        ];
        let info = save_flow(
            &ws,
            "appX",
            "",
            "流程A",
            "h:1",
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

        let (meta, _) = read_flow(&ws, "appX", "流程A").await.unwrap();
        assert_eq!(meta.steps_count, 2, "steps 应按最新序列整体覆盖");
        assert_eq!(meta.success_count, 2);
        assert_eq!(meta.goal, "目标二");
        assert_eq!(meta.pitfalls, vec!["坑一".to_string(), "坑二".to_string()]);
    }

    #[tokio::test]
    async fn test_list_flows_index() {
        let ws = tmp_ws("list");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "harness_go", "F:\\proj\\hg", "新增机构", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();
        save_flow(&ws, "harness_go", "F:\\proj\\hg", "导出报表", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();
        save_flow(&ws, "客户后台", "F:\\proj\\c", "登录", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();

        // 只列当前 app：不应出现别的 app 的流程名
        let only_hg = list_flows(&ws, Some("harness_go")).await.unwrap();
        assert!(only_hg.contains("### harness_go"), "{only_hg}");
        assert!(only_hg.contains("新增机构"));
        assert!(only_hg.contains("导出报表"));
        assert!(!only_hg.contains("`登录`"), "不得列出其他 app 的流程：{only_hg}");
        assert!(only_hg.contains("客户后台"), "应提示还有别的 app 存在");

        // 全列：两个 app 都要出现
        let all = list_flows(&ws, None).await.unwrap();
        assert!(all.contains("harness_go"));
        assert!(all.contains("客户后台"));
    }

    #[tokio::test]
    async fn test_list_flows_empty_app_reports_candidates() {
        let ws = tmp_ws("emptylist");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "appA", "", "登录", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();

        let out = list_flows(&ws, Some("appZ")).await.unwrap();
        assert!(out.contains("app `appZ` 尚未固化任何流程"), "{out}");
        assert!(out.contains("appA"), "应告知流程库中还有别的 app：{out}");
        assert!(out.contains("不要跨 app 套用"), "必须明确禁止跨 app 复用：{out}");
    }

    // ---------------- 体积治理相关测试 ----------------

    /// pitfalls 条数上限：超 40 条时淘汰最老的，最新写入的必须保留
    #[tokio::test]
    async fn test_pitfalls_count_capped_drops_oldest() {
        let ws = tmp_ws("pitcap");
        let steps = vec![json!({"op": "click", "target": "#a"})];

        // 首批灌入 40 条
        let first: Vec<String> = (0..40).map(|i| format!("坑{i}")).collect();
        save_flow(&ws, "appP", "", "流程", "", "", "", &steps, &first, None, "")
            .await
            .unwrap();
        let (meta, _) = read_flow(&ws, "appP", "流程").await.unwrap();
        assert_eq!(meta.pitfalls.len(), 40, "40 条不应被裁");
        assert_eq!(meta.pitfalls[0], "坑0");

        // 再写入 5 条新的 → 应丢最老的 5 条
        let more: Vec<String> = (40..45).map(|i| format!("坑{i}")).collect();
        let info = save_flow(&ws, "appP", "", "流程", "", "", "", &steps, &more, None, "")
            .await
            .unwrap();
        let (meta, _) = read_flow(&ws, "appP", "流程").await.unwrap();
        assert_eq!(meta.pitfalls.len(), 40, "应被裁回 40 条");
        assert_eq!(meta.pitfalls[0], "坑5", "最老的 5 条应被淘汰");
        assert_eq!(meta.pitfalls[39], "坑44", "最新写入的必须保留");
        assert!(
            info.warnings.iter().any(|w| w.contains("已淘汰")),
            "淘汰时必须回告警：{:?}",
            info.warnings
        );
    }

    /// pitfalls 字符上限：总量超 8000 字符时继续从头部淘汰
    #[test]
    fn test_pitfalls_char_cap_trims_from_head() {
        // 每条恰好 500 字符，20 条 = 10000 字符（含换行分隔）> 8000
        let items: Vec<String> = (0..20).map(|i| format!("{}{}", i, "x".repeat(499))).collect();
        let (kept, dropped) = clamp_pitfalls(items);
        assert!(dropped > 0, "应发生淘汰");
        let total: usize = kept.iter().map(|s| s.chars().count()).sum::<usize>()
            + kept.len().saturating_sub(1);
        assert!(total <= MAX_PITFALLS_CHARS, "字符总量应达标：{total}");
        // 最新写入的（最后一条）必须存活，且是最后一条
        assert!(kept.last().unwrap().starts_with("19"), "最新条目必须保留");
        // 头部被裁
        assert!(!kept[0].starts_with('0'), "最老条目应被淘汰");
    }

    /// 极端：单条自身就超字符上限 → 用 chars().take 截断（不得 panic，不得切汉字）
    #[test]
    fn test_pitfalls_single_huge_entry_is_char_truncated() {
        let huge = "坑".repeat(MAX_PITFALLS_CHARS + 500);
        let (kept, _) = clamp_pitfalls(vec![huge]);
        assert_eq!(kept.len(), 1);
        assert!(
            kept[0].chars().count() <= MAX_PITFALLS_CHARS,
            "单条应被截断到上限"
        );
        // 截断必须落在字符边界（能正常转成 chars 计数即已证明）
        assert!(kept[0].chars().all(|c| c == '坑'));
    }

    /// extract_section 必须能正确切出中文段落，且缺失段落返回 None
    #[test]
    fn test_extract_section() {
        let content = "---\nflow: 登录\n---\n\n# 标题\n\n## 目标\n进入工作台\n\n\
                       ## 关键避坑\n- 坑一\n- 坑二\n\n\
                       ## 选择器备忘\n```json\n{\"账号\": \"input[placeholder='admin']\"}\n```\n\n\
                       ## 备注\n本次跑通证据：5/5 步成功。\n";
        assert_eq!(extract_section(content, "目标").unwrap(), "进入工作台");
        assert_eq!(extract_section(content, "关键避坑").unwrap(), "- 坑一\n- 坑二");
        let sel = extract_section(content, "选择器备忘").unwrap();
        assert!(sel.contains("input[placeholder='admin']"), "{sel}");
        assert_eq!(
            extract_section(content, "备注").unwrap(),
            "本次跑通证据：5/5 步成功。"
        );
        // 缺失段落
        assert!(extract_section(content, "不存在的段").is_none());
        // 末段（无后续 `## `）必须能取到文末
        let tail = "## 备注\n只有一段备注";
        assert_eq!(extract_section(tail, "备注").unwrap(), "只有一段备注");
    }

    /// read_flow_meta 只读 frontmatter：pitfalls 为空、正文再长也不影响
    #[tokio::test]
    async fn test_read_flow_meta_reads_frontmatter_only() {
        let ws = tmp_ws("meta");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(
            &ws, "appM", "F:\\proj\\M", "登录", "127.0.0.1:5611", "目标X", "",
            &steps, &["坑A".to_string(), "坑B".to_string()], None, "备注X",
        )
        .await
        .unwrap();

        let meta = read_flow_meta(&ws, "appM", "登录").await.expect("应能读到元数据");
        assert_eq!(meta.flow, "登录");
        assert_eq!(meta.app, "appM");
        assert_eq!(meta.app_path, "F:\\proj\\M");
        assert_eq!(meta.goal, "目标X");
        assert_eq!(meta.steps_count, 1);
        assert_eq!(meta.origins, vec!["127.0.0.1:5611".to_string()]);
        // 关键：不解析正文 pitfalls（索引展示不需要，也不为此读正文）
        assert!(meta.pitfalls.is_empty(), "read_flow_meta 不应解析 pitfalls");

        // 不存在的文件返回 None（不 panic）
        assert!(read_flow_meta(&ws, "appM", "不存在").await.is_none());
    }

    /// 流式读取正确性：正文超大（含多个 `---` 分隔行）时，只解析 frontmatter，
    /// 不得因正文里的 `---` 分隔线而误判、也不得把正文内容混入元数据。
    #[tokio::test]
    async fn test_read_flow_meta_streams_and_ignores_body_dashes() {
        let ws = tmp_ws("meta_stream");
        let dir = app_dir(&ws, "appS").unwrap();
        tokio::fs::create_dir_all(&dir).await.unwrap();

        // 正文里刻意塞入 `---`（水平分割线）与伪造的 flow: 行，验证不会被误读
        let mut body = String::new();
        body.push_str("---\n");
        body.push_str("flow: 真名\n");
        body.push_str("app: appS\n");
        body.push_str("app_path: F:\\proj\\S\n");
        body.push_str("origins:\n  - 127.0.0.1:5611\n");
        body.push_str("goal: 真目标\n");
        body.push_str("steps_count: 7\n");
        body.push_str("success_count: 3\n");
        body.push_str("---\n\n");
        body.push_str("# 正文开始\n\n");
        body.push_str("---\n");          // 正文里的水平分割线
        body.push_str("flow: 假名\n");    // 伪造字段，必须被忽略
        body.push_str("---\n");
        for _ in 0..500 {
            body.push_str("这一行是很长的正文内容，用来把文件撑大到远超 frontmatter。\n");
        }
        let path = dir.join("真名.md");
        tokio::fs::write(&path, &body).await.unwrap();
        let file_len = tokio::fs::metadata(&path).await.unwrap().len();
        assert!(file_len > 20_000, "正文必须足够大：{file_len}");

        let meta = read_flow_meta(&ws, "appS", "真名").await.expect("应能读到元数据");
        assert_eq!(meta.flow, "真名", "不得被正文里的伪造 flow 覆盖");
        assert_eq!(meta.goal, "真目标");
        assert_eq!(meta.steps_count, 7);
        assert_eq!(meta.success_count, 3);
        assert_eq!(meta.origins, vec!["127.0.0.1:5611".to_string()]);
        assert!(meta.pitfalls.is_empty());
    }

    /// 无 frontmatter 的文件：read_flow_meta 返回 None（且不 panic）
    #[tokio::test]
    async fn test_read_flow_meta_without_frontmatter_returns_none() {
        let ws = tmp_ws("meta_nofm");
        let dir = app_dir(&ws, "appN").unwrap();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("无头.md"), "# 纯正文\n没有 frontmatter\n")
            .await
            .unwrap();
        assert!(read_flow_meta(&ws, "appN", "无头").await.is_none());
    }

    /// 畸形 frontmatter（只有起始 `---` 没有闭合）：不 panic，尽力返回元数据
    #[tokio::test]
    async fn test_read_flow_meta_broken_frontmatter_does_not_panic() {
        let ws = tmp_ws("meta_broken");
        let dir = app_dir(&ws, "appB").unwrap();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("畸形.md"), "---\nflow: 畸形\napp: appB\n没有闭合符\n")
            .await
            .unwrap();
        // 不应 panic；读到文件尾时 opened=true，仍返回尽力解析的结果
        let meta = read_flow_meta(&ws, "appB", "畸形").await;
        assert!(meta.is_some(), "畸形文件应尽力解析而非直接放弃");
        assert_eq!(meta.unwrap().flow, "畸形");
    }

    /// app_dir 与 flow_path / list_flow_names 路径一致性
    #[tokio::test]
    async fn test_app_dir_path_consistency() {
        let ws = tmp_ws("appdir");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "一致性", "", "流程一", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();

        let dir = app_dir(&ws, "一致性").unwrap();
        let file = flow_path(&ws, "一致性", "流程一").unwrap();
        assert_eq!(file.parent().unwrap(), dir, "flow_path 的父目录必须是 app_dir");
        assert!(file.exists());

        // list_flow_names 走同一目录
        let names = list_flow_names(&ws, "一致性").await;
        assert_eq!(names, vec!["流程一".to_string()]);

        // 非法 app 名必须报错而非 panic
        assert!(app_dir(&ws, "a/b").is_err());
    }

    /// 体积契约：load 返回不得重复粘贴 steps / pitfalls / frontmatter
    ///
    /// 历史缺陷：旧实现末尾附整份 content，导致 steps JSON 与 pitfalls 各出现两次，
    /// 实测 4496 字节的流程返回约 7700 字节（冗余约 58%），且被判 NonReFetchable
    /// 时会额外落盘全量副本。本测试锁死该回退。
    #[tokio::test]
    async fn test_load_response_has_no_duplicated_content() {
        let ws = tmp_ws("slim");
        let steps = vec![
            json!({"op": "fill", "target": "input[placeholder='admin']", "value": "admin"}),
            json!({"op": "fill", "target": "input[type='password']", "value": "${secret:ADMIN_PWD}"}),
            json!({"op": "click", "target": "button:has-text('进入工作台')"}),
            json!({"op": "wait_for_selector", "target": "textarea", "timeout_ms": 15000}),
        ];
        let pitfalls: Vec<String> = (0..5).map(|i| format!("第{i}条避坑：SPA 登录后 URL 不变")).collect();
        save_flow(
            &ws,
            "harness_go",
            "F:\\proj\\hg",
            "登录",
            "192.168.200.97:5611",
            "登录系统",
            "http://192.168.200.97:5611/",
            &steps,
            &pitfalls,
            Some(&json!({"账号": "input[placeholder='admin']"})),
            "本次 5/5 步成功。",
        )
        .await
        .unwrap();

        let (meta, content) = read_flow(&ws, "harness_go", "登录").await.unwrap();
        let rendered = render_load_response(&meta, &content, "harness_go", "");

        // ① frontmatter 原文不得出现（旧实现会整份贴进来）
        assert!(
            !rendered.contains("---\nflow:"),
            "load 返回不得包含 frontmatter 原文"
        );
        // ② steps JSON 只出现一次
        assert_eq!(
            rendered.matches("\"op\": \"fill\"").count(),
            2,
            "两个 fill 步骤应各出现一次（共 2 次），不得因重复贴全文翻倍"
        );
        // ③ pitfalls 只出现一次
        assert_eq!(
            rendered.matches("第0条避坑").count(),
            1,
            "避坑条目不得重复出现"
        );
        // ④ 选择器备忘 / 备注应存在（本次确实有）
        assert!(rendered.contains("### 选择器备忘"), "{rendered}");
        assert!(rendered.contains("本次 5/5 步成功。"), "{rendered}");
        // ⑤ 体积应显著小于「摘要 + 全文」，粗略以 content 长度为基准
        assert!(
            rendered.len() < content.len() + 1500,
            "返回体不应明显大于原文（rendered={}, content={}）",
            rendered.len(),
            content.len()
        );
        // ⑥ 回放须知必须含「只改失败那一步」
        assert!(rendered.contains("只针对失败那一步"), "{rendered}");
    }

    /// 无 selectors/notes 时不得输出空占位标题
    #[tokio::test]
    async fn test_load_response_omits_empty_sections() {
        let ws = tmp_ws("slim2");
        let steps = vec![json!({"op": "click", "target": "#a"})];
        save_flow(&ws, "a1", "", "流程", "", "", "", &steps, &[], None, "")
            .await
            .unwrap();
        let (meta, content) = read_flow(&ws, "a1", "流程").await.unwrap();
        let rendered = render_load_response(&meta, &content, "a1", "");
        assert!(!rendered.contains("### 选择器备忘"), "{rendered}");
        assert!(!rendered.contains("### 备注"), "{rendered}");
    }
}
