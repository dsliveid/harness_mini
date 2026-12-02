//! 浏览器调试日志（Browser Journal）
//!
//! ## 为什么需要它
//! 浏览器调试长期存在「靠猜测」的痛点：`observe` / `get_debug_state` 的观测结果
//! 用完即弃，只能看到 2.5s 轮询的「此刻快照」，无法回看
//! **「Agent 那一次交互当刻浏览器里有什么」** 与 **「Agent 实际拿到的序列化文本」**。
//! 失败后没有可对比的现场，修复只能靠概率。
//!
//! 本模块把两类现场落到独立日志：
//! - 浏览器侧：`snapshot` / `user_action`
//! - Agent 侧：`agent_tool_call`（入参）/ `agent_tool_result`（模型实际收到的原文）
//!
//! ## 关键设计（v4 定稿）
//! - **默认关闭**，埋点函数第一行判断开关，关闭态零 IO 零开销；每次启动强制归零。
//! - **磁盘 JSONL 唯一真相源**，不做内存缓冲（避免内存/磁盘状态不一致）。
//! - **内联为主、旁车为辅**：未超阈值全文内联；超阈值才落 `texts/<id>.txt`。
//! - **埋点异常全部吞掉**：调试日志绝不能影响主业务流程。
//!
//! 存储细节见 [`store`]，截断策略见 [`truncate`]，数据结构见 [`types`]。

pub mod store;
pub mod truncate;
pub mod types;

use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Manager;

use crate::tools::ToolCtx;

/// 全局开关：默认关闭
static ENABLED: AtomicBool = AtomicBool::new(false);

/// 初始化调试日志（应用启动时调用一次）
///
/// 强制把开关置为关闭：避免上次调试忘了关，导致下次启动体积暴涨。
pub fn init(data_dir: &std::path::Path) -> Result<(), String> {
    let journal_dir = data_dir.join("browser_journal");
    store::init(&journal_dir)?;
    ENABLED.store(false, Ordering::Relaxed);
    diag_note(&format!(
        "调试日志初始化完成，目录={}",
        journal_dir.display()
    ));
    Ok(())
}

/// 开关状态
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 设置开关
pub fn set_enabled(v: bool) -> bool {
    ENABLED.store(v, Ordering::Relaxed);
    diag_note(&format!("调试日志开关 → {v}"));
    v
}

/// 写一条诊断日志（复用现有 `diag` 落盘，仅用于记录 journal 自身的异常）
pub(crate) fn diag_note(msg: &str) {
    super::diag::log("journal", msg);
}

// ============================ 埋点 API ============================

/// 事件构造参数（内部使用）
struct EventSpec<'a> {
    kind: &'a str,
    actor: &'a str,
    tool: &'a str,
    ok: bool,
    dur_ms: u64,
    text: &'a str,
    payload: Option<serde_json::Value>,
    artifact: Option<String>,
    turn: Option<String>,
    event: Option<String>,
}

/// 统一落盘（内部）
///
/// 任何异常只写 diag，不向上抛——调试日志不得影响主流程。
fn write_event(spec: EventSpec<'_>) {
    if !store::is_initialized() {
        return;
    }
    let (preview, orig_chars, kept_chars, truncated) = truncate::preview(spec.kind, spec.text);
    let mut ev = types::JournalEvent {
        id: store::next_id(),
        seq: store::next_seq(),
        ts: chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string(),
        turn: spec.turn,
        event: spec.event,
        kind: spec.kind.to_string(),
        actor: spec.actor.to_string(),
        tool: spec.tool.to_string(),
        ok: spec.ok,
        dur_ms: spec.dur_ms,
        title: truncate::extract_title(spec.text),
        orig_chars,
        kept_chars,
        truncated,
        text_file: None,
        text: preview,
        payload: spec.payload,
        artifact: spec.artifact,
    };
    if let Err(e) = store::append(&mut ev, spec.text) {
        diag_note(&format!("写入事件失败 kind={}: {e}", spec.kind));
    }
}

/// 记录一次工具调用入参
pub fn record_tool_call(ctx: &ToolCtx, tool: &str, args: &serde_json::Value) {
    if !is_enabled() {
        return;
    }
    let text = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
    write_event(EventSpec {
        kind: types::kind::AGENT_TOOL_CALL,
        actor: types::actor::AGENT,
        tool,
        ok: true,
        dur_ms: 0,
        text: &text,
        payload: Some(args.clone()),
        artifact: None,
        turn: ctx.message_id.clone(),
        event: ctx.event_id.clone(),
    });
}

/// 记录一次工具返回给 Agent 的内容（**模型实际收到的原文**）
///
/// 这是排查「Agent 到底拿到了什么」的核心证据，成功与失败都记录。
pub fn record_tool_result(
    ctx: &ToolCtx,
    tool: &str,
    dur_ms: u64,
    res: &Result<String, String>,
) {
    if !is_enabled() {
        return;
    }
    let (ok, text) = match res {
        Ok(s) => (true, s.as_str()),
        Err(e) => (false, e.as_str()),
    };
    write_event(EventSpec {
        kind: types::kind::AGENT_TOOL_RESULT,
        actor: types::actor::AGENT,
        tool,
        ok,
        dur_ms,
        text,
        payload: None,
        artifact: None,
        turn: ctx.message_id.clone(),
        event: ctx.event_id.clone(),
    });
}

/// 记录浏览器侧观测快照
pub fn record_snapshot(ctx: &ToolCtx, tool: &str, detail: &str) {
    if !is_enabled() {
        return;
    }
    write_event(EventSpec {
        kind: types::kind::SNAPSHOT,
        actor: types::actor::BROWSER,
        tool,
        ok: true,
        dur_ms: 0,
        text: detail,
        payload: None,
        artifact: None,
        turn: ctx.message_id.clone(),
        event: ctx.event_id.clone(),
    });
}

/// 记录人工接管动作（点击 / 输入 / 导航）
///
/// 人工操作发生在 Tauri command 层，没有 `ToolCtx`，因此只带会话标识。
pub fn record_user_action(session: &str, tool: &str, detail: &str) {
    if !is_enabled() {
        return;
    }
    write_event(EventSpec {
        kind: types::kind::USER_ACTION,
        actor: types::actor::USER,
        tool,
        ok: true,
        dur_ms: 0,
        text: detail,
        payload: None,
        artifact: None,
        turn: None,
        event: Some(session.to_string()),
    });
}

/// 记录 CDP 层调用（默认只记命令名 + 耗时 + 字节数，不记大 payload）
pub fn record_cdp(session: &str, cmd: &str, dur_ms: u64, bytes: usize) {
    if !is_enabled() {
        return;
    }
    let detail = format!("CDP {cmd}\n耗时 {dur_ms}ms\n响应 {bytes} 字节");
    write_event(EventSpec {
        kind: types::kind::CDP,
        actor: types::actor::BROWSER,
        tool: cmd,
        ok: true,
        dur_ms,
        text: &detail,
        payload: None,
        artifact: None,
        turn: None,
        event: Some(session.to_string()),
    });
}

/// 记录截图资产路径（**不存图片字节**）
///
/// 截图本身由 `ArtifactManager` 统一管理（CAS 内容寻址去重 + 滚动配额），
/// Agent 拿到的只是路径字符串，因此这里只登记路径以保持可追溯。
pub fn record_artifact(ctx: &ToolCtx, tool: &str, artifact_path: &str) {
    if !is_enabled() {
        return;
    }
    let detail = format!("截图已捕获（资产中台管理）\n{artifact_path}");
    write_event(EventSpec {
        kind: types::kind::SNAPSHOT,
        actor: types::actor::BROWSER,
        tool,
        ok: true,
        dur_ms: 0,
        text: &detail,
        payload: None,
        artifact: Some(artifact_path.to_string()),
        turn: ctx.message_id.clone(),
        event: ctx.event_id.clone(),
    });
}

// ============================ 对外查询封装 ============================

/// 分页查询
pub fn query(q: &types::JournalQuery) -> Result<types::JournalPage, String> {
    store::query(q)
}

/// 读取单条完整事件
pub fn read_event(id: u64) -> Result<types::JournalEvent, String> {
    store::read_event(id)
}

/// 读取完整原文分片
pub fn read_text(id: u64) -> Result<String, String> {
    store::read_text(id)
}

/// 清空
pub fn clear() -> Result<(), String> {
    store::clear()
}

/// 导出
pub fn export(target: Option<&std::path::Path>) -> Result<String, String> {
    store::export(target)
}

/// 统计
pub fn stats() -> types::JournalStats {
    store::stats(is_enabled())
}

// ============================ 工具函数 ============================

/// 从 `AppHandle` 解析当前生效的数据目录
///
/// 供 Tauri command 层导出日志时定位路径使用。
pub fn resolve_data_dir(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    let state = app.state::<crate::AppState>();
    let from_lock = state.data_dir.lock().clone();
    from_lock.or_else(|| Some(state.default_data_dir.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_switch_default_off_and_set() {
        // 注意：ENABLED 是进程级全局，与其他测试共享。
        // 这里只验证 set/get 一致性，不假设初始值。
        set_enabled(false);
        assert!(!is_enabled(), "关闭后应为 false");
        set_enabled(true);
        assert!(is_enabled(), "开启后应为 true");
        set_enabled(false);
        assert!(!is_enabled(), "复位为 false，避免污染其他测试");
    }
}
