//! 浏览器调试日志（Browser Journal）数据结构定义
//!
//! 设计原则（2026-12-02 定稿 v4）：
//! 1. **内联为主、旁车为辅**：未超过该 kind 预览阈值的 payload 直接全文内联到 `text`，
//!    零旁车文件；仅超阈值时才把完整原文落到 `texts/<id>.txt` 并置 `text_file`。
//! 2. **列表极轻**：`JournalSummary` 不含 `text`/`payload`，仅元数据 + 首行标题（≤80 字符），
//!    保证翻页 IPC 体积恒定在数 KB 量级。
//! 3. **游标定位**：`JournalCursor` 编码为 `文件名#字节偏移`，后端 `seek` 直读实现 O(1) 定位，
//!    并携带文件名以便识别「日志已轮转、旧游标失效」。
//! 4. 无图：`browser_screenshot` 走 Artifact 中台（CAS 去重 + 滚动配额），
//!    journal 仅记录 `artifact` 路径字符串，不落任何图片字节。

use serde::{Deserialize, Serialize};

/// 预览保留的头部字符数
pub const HEAD_CHARS: usize = 24_000;
/// 预览保留的尾部字符数（诊断结论/建议常位于尾部，必须保留）
pub const TAIL_CHARS: usize = 8_000;
/// 列表行标题最大字符数
pub const TITLE_CHARS: usize = 80;
/// 单条事件硬上限（防病态页面死循环吐数据）
pub const HARD_CAP_CHARS: usize = 5 * 1024 * 1024;
/// 单个 JSONL 文件轮转阈值
pub const ROTATE_BYTES: u64 = 8 * 1024 * 1024;
/// 日志目录软上限
pub const DIR_SOFT_LIMIT_BYTES: u64 = 200 * 1024 * 1024;
/// 默认每页条数
pub const DEFAULT_PAGE_LIMIT: usize = 20;
/// 每页条数上限
pub const MAX_PAGE_LIMIT: usize = 200;
/// 关键词搜索累计耗时护栏（毫秒）
pub const AGGREGATE_SCAN_TIMEOUT_MS: u64 = 300;
/// 反向分页每次回退读取的块大小
pub const READ_BLOCK_BYTES: u64 = 8 * 1024;

/// 事件种类常量（避免各处硬编码字符串拼写漂移）
pub mod kind {
    /// Agent 发起工具调用（记入参）
    pub const AGENT_TOOL_CALL: &str = "agent_tool_call";
    /// 工具返回给 Agent 的内容（记模型实际收到的原文）
    pub const AGENT_TOOL_RESULT: &str = "agent_tool_result";
    /// 浏览器侧观测快照（DOM / 可交互元素 / 页面状态）
    pub const SNAPSHOT: &str = "snapshot";
    /// 人工接管动作（点击 / 输入 / 导航）
    pub const USER_ACTION: &str = "user_action";
    /// CDP 层调用（默认仅记命令名 + 耗时 + 字节数）
    pub const CDP: &str = "cdp";
}

/// 事件发起方常量
pub mod actor {
    pub const AGENT: &str = "agent";
    pub const BROWSER: &str = "browser";
    pub const USER: &str = "user";
}

/// 一条完整的调试日志事件（即 JSONL 中的一行）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEvent {
    /// 全局单调递增 ID，跨轮转不重置（同时用作 texts/<id>.txt 文件名）
    pub id: u64,
    /// 进程内自增序号（便于观察写入顺序）
    pub seq: u64,
    /// 本地时间戳，格式 `2026-12-02T15:03:11.482`
    pub ts: String,
    /// 所属轮次：取自 `ToolCtx.message_id`
    #[serde(default)]
    pub turn: Option<String>,
    /// 所属工具事件：取自 `ToolCtx.event_id`
    #[serde(default)]
    pub event: Option<String>,
    /// 事件种类，见 [`kind`]
    pub kind: String,
    /// 发起方，见 [`actor`]
    pub actor: String,
    /// 工具名（如 `browser_get_debug_state`），非工具事件可为空串
    pub tool: String,
    /// 本次调用是否成功
    pub ok: bool,
    /// 耗时毫秒
    pub dur_ms: u64,
    /// 列表辨识用首行标题（已剥离 markdown 前缀，≤80 字符）
    pub title: String,
    /// 原始正文字符数（截断前）
    pub orig_chars: usize,
    /// 实际保留在 `text` 中的字符数
    pub kept_chars: usize,
    /// 是否发生截断
    pub truncated: bool,
    /// 完整原文分片路径（相对日志目录，如 `texts/1024.txt`）；
    /// `truncated == false` 时恒为 `None`
    #[serde(default)]
    pub text_file: Option<String>,
    /// 正文：未超阈值时即完整原文；超阈值时为「保头 + 省略标记 + 保尾」
    pub text: String,
    /// 结构化附加数据（入参 JSON 等）
    #[serde(default)]
    pub payload: Option<serde_json::Value>,
    /// 截图资产路径字符串（仅 `browser_screenshot` 事件携带，不存图片字节）
    #[serde(default)]
    pub artifact: Option<String>,
}

impl JournalEvent {
    /// 转换为列表级摘要（丢弃 `text` / `payload` / `artifact`，大幅压缩 IPC 体积）
    pub fn to_summary(&self) -> JournalSummary {
        JournalSummary {
            id: self.id,
            seq: self.seq,
            ts: self.ts.clone(),
            turn: self.turn.clone(),
            kind: self.kind.clone(),
            actor: self.actor.clone(),
            tool: self.tool.clone(),
            ok: self.ok,
            dur_ms: self.dur_ms,
            orig_chars: self.orig_chars,
            truncated: self.truncated,
            title: self.title.clone(),
        }
    }
}

/// 列表级摘要：仅元数据 + 首行标题，不含任何详细内容
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalSummary {
    pub id: u64,
    pub seq: u64,
    pub ts: String,
    #[serde(default)]
    pub turn: Option<String>,
    pub kind: String,
    pub actor: String,
    pub tool: String,
    pub ok: bool,
    pub dur_ms: u64,
    pub orig_chars: usize,
    pub truncated: bool,
    pub title: String,
}

/// 分页游标：`文件名#字节偏移`
///
/// 携带文件名是为了识别轮转：若游标所指文件既不是当前 active 文件、
/// 也不是其 `.1` 备份，则视为游标失效，由调用方重置到最新一页。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalCursor {
    /// 仅文件名，不含目录
    pub file: String,
    /// 该行起始字节偏移
    pub offset: u64,
}

impl JournalCursor {
    /// 编码为 `{file}#{offset}`
    pub fn encode(&self) -> String {
        format!("{}#{}", self.file, self.offset)
    }

    /// 解析 `{file}#{offset}`；非法输入返回 `None`
    ///
    /// 说明：文件名本身可能包含 `#`（理论上不会出现，但仍从右侧切分以保证健壮）。
    pub fn decode(s: &str) -> Option<Self> {
        let (file, offset) = s.rsplit_once('#')?;
        if file.is_empty() {
            return None;
        }
        let offset = offset.parse::<u64>().ok()?;
        Some(Self {
            file: file.to_string(),
            offset,
        })
    }
}

/// 分页/搜索查询入参（字段全部可选，便于前端按需传）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct JournalQuery {
    /// 游标；`None` 表示从最新一页开始
    pub cursor: Option<String>,
    /// 每页条数；`None` → [`DEFAULT_PAGE_LIMIT`]，并 clamp 到 1..=[`MAX_PAGE_LIMIT`]
    pub limit: Option<usize>,
    /// 翻页方向：`back`（默认，往更旧翻）/ `fwd`（往更新翻）
    pub dir: Option<String>,
    /// 关键词过滤（大小写不敏感，逐行 `contains` 后再解析 JSON）
    pub keyword: Option<String>,
    /// 事件种类过滤
    pub kinds: Option<Vec<String>>,
    /// 增量拉取：仅返回 `id > after_id` 的事件（仅 `fwd` 方向生效）
    pub after_id: Option<u64>,
}

impl JournalQuery {
    /// 归一化后的每页条数
    pub fn effective_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_PAGE_LIMIT)
            .clamp(1, MAX_PAGE_LIMIT)
    }

    /// 是否为反向（往更旧）翻页；默认 true
    pub fn is_backward(&self) -> bool {
        !matches!(self.dir.as_deref(), Some("fwd"))
    }
}

/// 分页查询结果
#[derive(Debug, Clone, Serialize)]
pub struct JournalPage {
    /// 本页数据（仅摘要，无详细内容）
    pub items: Vec<JournalSummary>,
    /// 继续向更旧一页的游标；`None` 表示已到文件头
    pub next_cursor: Option<String>,
    /// 向更新一页的游标；`None` 表示已在最新端
    pub prev_cursor: Option<String>,
    /// 事件总数（自本次日志会话启动累计）
    pub total: u64,
    /// 当前 active 文件名
    pub active_file: String,
    /// 游标所指文件已因轮转失效 → 前端应重置到最新一页
    pub rotated: bool,
    /// 附加提示（如「已轮转」「搜索超时」「跳过 N 行损坏数据」）
    pub note: Option<String>,
}

impl JournalPage {
    /// 空页（用于未初始化、轮转失效等降级场景）
    pub fn empty(total: u64, active_file: String, note: Option<String>) -> Self {
        Self {
            items: Vec::new(),
            next_cursor: None,
            prev_cursor: None,
            total,
            active_file,
            rotated: false,
            note,
        }
    }
}

/// 运行状态与统计
#[derive(Debug, Clone, Default, Serialize)]
pub struct JournalStats {
    /// 开关是否开启
    pub enabled: bool,
    /// 事件总数
    pub total: u64,
    /// 按种类计数
    pub by_kind: std::collections::BTreeMap<String, u64>,
    /// 日志目录占用字节数
    pub bytes: u64,
    /// 当前 active 文件名
    pub active_file: String,
    /// 已轮转的备份文件名列表
    pub rotated_files: Vec<String>,
    /// 日志目录绝对路径（便于用户直接去翻文件）
    pub dir: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cursor_roundtrip() {
        let c = JournalCursor {
            file: "journal.20261202-150311.jsonl".to_string(),
            offset: 184_320,
        };
        let enc = c.encode();
        assert_eq!(enc, "journal.20261202-150311.jsonl#184320");
        let dec = JournalCursor::decode(&enc).expect("应能解析");
        assert_eq!(dec, c);
    }

    #[test]
    fn test_cursor_decode_invalid() {
        assert!(JournalCursor::decode("").is_none());
        assert!(JournalCursor::decode("no-hash").is_none());
        assert!(JournalCursor::decode("#123").is_none(), "空文件名应被拒绝");
        assert!(JournalCursor::decode("file.jsonl#abc").is_none());
        assert!(JournalCursor::decode("file.jsonl#-1").is_none());
    }

    #[test]
    fn test_cursor_decode_keeps_hash_in_filename() {
        // 文件名理论上不含 '#'，但从右侧切分保证健壮
        let dec = JournalCursor::decode("a#b.jsonl#42").expect("应能解析");
        assert_eq!(dec.file, "a#b.jsonl");
        assert_eq!(dec.offset, 42);
    }

    #[test]
    fn test_effective_limit_default_and_clamp() {
        let q = JournalQuery::default();
        assert_eq!(q.effective_limit(), DEFAULT_PAGE_LIMIT);
        assert!(q.is_backward(), "默认应往更旧翻");

        let q = JournalQuery {
            limit: Some(0),
            ..Default::default()
        };
        assert_eq!(q.effective_limit(), 1, "0 应被 clamp 到 1");

        let q = JournalQuery {
            limit: Some(9999),
            ..Default::default()
        };
        assert_eq!(q.effective_limit(), MAX_PAGE_LIMIT);

        let q = JournalQuery {
            dir: Some("fwd".to_string()),
            ..Default::default()
        };
        assert!(!q.is_backward());
    }

    #[test]
    fn test_to_summary_drops_heavy_fields() {
        let ev = JournalEvent {
            id: 7,
            seq: 3,
            ts: "2026-12-02T15:03:11.482".to_string(),
            turn: Some("msg-1".to_string()),
            event: Some("evt-1".to_string()),
            kind: kind::AGENT_TOOL_RESULT.to_string(),
            actor: actor::AGENT.to_string(),
            tool: "browser_get_debug_state".to_string(),
            ok: true,
            dur_ms: 183,
            title: "商品列表页 (312 元素)".to_string(),
            orig_chars: 92_841,
            kept_chars: 32_000,
            truncated: true,
            text_file: Some("texts/7.txt".to_string()),
            text: "x".repeat(32_000),
            payload: Some(serde_json::json!({"a": 1})),
            artifact: None,
        };
        let s = ev.to_summary();
        assert_eq!(s.id, 7);
        assert_eq!(s.title, "商品列表页 (312 元素)");
        assert!(s.truncated);
        // 摘要类型本身不含 text/payload：由类型系统保证，这里再做一次序列化体积校验
        let json = serde_json::to_string(&s).expect("应能序列化");
        assert!(json.len() < 600, "摘要单条序列化应远小于 600 字节，实际 {}", json.len());
        assert!(!json.contains("xxxx"), "摘要不应包含正文");
    }

    #[test]
    fn test_event_serde_roundtrip_with_missing_optional() {
        // 模拟老版本日志（缺 turn/event/text_file/artifact/payload 字段）
        let raw = r#"{"id":1,"seq":1,"ts":"t","kind":"cdp","actor":"browser",
            "tool":"Runtime.evaluate","ok":true,"dur_ms":5,"title":"x",
            "orig_chars":1,"kept_chars":1,"truncated":false,"text":"x"}"#;
        let ev: JournalEvent = serde_json::from_str(raw).expect("应能兼容缺省字段");
        assert!(ev.turn.is_none());
        assert!(ev.text_file.is_none());
        assert!(ev.artifact.is_none());
        assert!(ev.payload.is_none());
    }
}
