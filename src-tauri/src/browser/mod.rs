pub mod batch;
pub mod credential;
pub mod detector;
pub mod diag;
pub mod dom_script;
pub mod evaluator;
pub mod flows;
pub mod focus;
pub mod fs_probe;
pub mod journal;
pub mod perceive;
pub mod session;
pub mod snapshot;
pub mod transport;

pub use perceive::model::{
    ElementDescriptor, ElementState, Lod, Obstruction, Rect,
};
pub use transport::{global_browser_daemon, BrowserDaemon, CdpClient};
pub use evaluator::{evaluate_page_state, PageHealthState};
pub use session::{BrowserDebugState, BrowserSession, ViewportInfo};

use crate::tools::ToolCtx;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tauri::Manager;
use tokio::sync::RwLock;

pub struct BrowserManager {
    sessions: RwLock<HashMap<String, Arc<BrowserSession>>>,
}

impl Default for BrowserManager {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_BROWSER_MANAGER: OnceLock<BrowserManager> = OnceLock::new();

pub fn global_browser_manager() -> &'static BrowserManager {
    GLOBAL_BROWSER_MANAGER.get_or_init(BrowserManager::new)
}

impl BrowserManager {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub async fn get_or_create(
        &self,
        session_id: &str,
        headless: bool,
        workspace: Option<std::path::PathBuf>,
    ) -> Result<Arc<BrowserSession>, String> {
        // 【2026-12-14】关键：存活探测必须在**释放 sessions 锁之后**进行。
        //
        // is_alive 的探测超时从 500ms 放宽到 2s（根因⑤防误杀），若仍持着读锁去 await 它，
        // 一次探测最坏会把**所有会话**的 get()/close() 全部串行阻塞 2s。
        // 因此这里只在校内 `clone()` 出 Arc 就立即释放锁，判定放到锁外。
        let existing = {
            let map = self.sessions.read().await;
            map.get(session_id).cloned()
        };

        if let Some(s) = existing {
            if s.is_alive().await {
                if let Some(ref ws) = workspace {
                    s.set_workspace(ws.clone()).await;
                }
                return Ok(s.clone());
            }

            // 确认已死：先清理旧实例（写锁内只做 remove，close 放到锁外）
            let removed = {
                let mut map = self.sessions.write().await;
                // 二次确认：可能已被其它请求换成了新的健康实例
                if map.get(session_id).map(|cur| Arc::ptr_eq(cur, &s)).unwrap_or(false) {
                    map.remove(session_id)
                } else {
                    None
                }
            };
            if let Some(old) = removed {
                old.close().await;
            }
        }

        let session = Arc::new(BrowserSession::launch(headless, workspace).await?);
        // 写锁内只做「插入或让位」，不做任何 await 的重活。
        // 并发保护：launch 可能耗时数秒，期间另一个请求可能已经建好了健康实例。
        // 那种情况下不要再覆盖它（否则刚建好的浏览器立刻被遗弃），让位并关掉自己这个。
        let (winner, loser) = {
            let mut map = self.sessions.write().await;
            match map.get(session_id).cloned() {
                Some(existing) => (existing, Some(session.clone())),
                None => {
                    map.insert(session_id.to_string(), session.clone());
                    (session.clone(), None)
                }
            }
        };
        if let Some(orphan) = loser {
            orphan.close().await;
        }
        Ok(winner)
    }

    pub async fn get(&self, session_id: &str) -> Option<Arc<BrowserSession>> {
        // 同样先把 Arc 取出来并释放锁，再做存活探测（见 get_or_create 的说明）
        let candidate = {
            let map = self.sessions.read().await;
            // 严格按 session_id 命中。
            //
            // 历史缺陷：此处曾在未命中时「回退到任意存活实例」，导致 A 会话的 Agent 可能
            // 操作到 B 会话的浏览器（人多会话/父子会话场景下表现为「界面上看到的是 A，
            // 实际在动的是 B」）。多会话隔离优先于容错便利，故删除该回退。
            map.get(session_id).cloned()
        };
        match candidate {
            Some(s) if s.is_alive().await => Some(s),
            _ => None,
        }
    }

    /// 当前是否有任意存活会话（供错误提示区分「没开过」与「标识不匹配」）
    pub async fn has_any_alive(&self) -> bool {
        // 先快照所有候选并释放锁，再逐个判定（探测可能耗时 2s，不能持锁）
        let candidates: Vec<Arc<BrowserSession>> = {
            let map = self.sessions.read().await;
            map.values().cloned().collect()
        };
        for s in candidates {
            if s.is_alive().await {
                return true;
            }
        }
        false
    }

    pub async fn close(&self, session_id: &str) {
        // 写锁内只做 remove，close（含 CDP 关闭 await）放到锁外，
        // 避免单个会话的关闭流程阻塞其它会话的 get()/get_or_create()。
        let removed = {
            let mut map = self.sessions.write().await;
            map.remove(session_id)
        };
        if let Some(session) = removed {
            session.close().await;
        }
    }
}

// ---------------- Agent 工具接口实现 ----------------

/// 统一的会话 key 解析
///
/// 历史缺陷：Agent 工具侧用 `ctx.host.session_id`（缺省 "default_browser_session"），
/// 而前端 `browser_navigate_url` 命令用传入的 `session_id` 参数。两者不等时
/// `get_or_create` 会各自新建实例 → 人在看 A、Agent 在操作 B。
///
/// 约定：凡是能拿到 host 上下文的调用一律以它为准；前端命令若已按同一 session_id
/// 传参则自然命中同一实例。
pub fn resolve_session_key(host_session_id: Option<&str>, fallback: Option<&str>) -> String {
    if let Some(h) = host_session_id.filter(|s| !s.is_empty()) {
        return h.to_string();
    }
    if let Some(f) = fallback.filter(|s| !s.is_empty()) {
        return f.to_string();
    }
    "default_browser_session".to_string()
}

fn get_session_key(ctx: &ToolCtx) -> String {
    resolve_session_key(ctx.host.as_ref().map(|h| h.session_id.as_str()), None)
}

pub async fn browser_navigate(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    if !journal::is_enabled() {
        return browser_navigate_inner(args, ctx).await;
    }
    let t0 = std::time::Instant::now();
    journal::record_tool_call(ctx, "browser_navigate", args);
    let res = browser_navigate_inner(args, ctx).await;
    journal::record_tool_result(
        ctx,
        "browser_navigate",
        t0.elapsed().as_millis() as u64,
        &res,
    );
    res
}

async fn browser_navigate_inner(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "缺少必填参数: url".to_string())?
        .trim();

    let headless = args
        .get("headless")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let session_key = get_session_key(ctx);
    let manager = global_browser_manager();
    let ws_path = if ctx.workspace.as_os_str().is_empty() {
        None
    } else {
        Some(ctx.workspace.clone())
    };
    let session = manager.get_or_create(&session_key, headless, ws_path).await?;

    let res = session.navigate(url).await;
    match res {
        Ok(debug_state) => Ok(debug_state.to_markdown()),
        Err(e) => {
            // 【2026-12-14 附带A修复】原实现无论什么错误都 `manager.close()`。
            //
            // 后果：模型某轮写错 URL、或本地服务还没起（连接被拒）、或页面 5xx，
            // 都会被当成「会话坏了」→ 整个浏览器会话被摘除 → 前端面板此后持续收到
            // 「暂无活动的浏览器调试实例」并定格，用户得手动重新启动一次浏览器。
            // 而这些错误**与会话健康度无关**，页面和 target 都还好好的。
            //
            // 现在只在「通道级不可恢复错误」时关闭 —— 那才是真的需要重建的场合。
            // 配合 is_alive 的宽松判定（根因⑤），不会出现「死会话被永久复用」：
            // 真死了 write_tx 会关闭，下一次 get() 立刻判死并自动重建。
            let channel_broken = e.contains("channel closed")
                || e.contains("CDP 连接已断开");
            if channel_broken {
                diag::log(
                    "navigate",
                    format!("通道级错误，关闭会话以便下次重建: {e}"),
                );
                manager.close(&session_key).await;
            } else {
                diag::log(
                    "navigate",
                    format!("导航失败但通道仍健康，保留会话（不摘除）: {e}"),
                );
            }

            // 联动前端诊断总线：自动探测目标本地服务状态，辅助 Agent 精准归因
            let probe_info = match crate::diagnostics::probe_dev_server(url).await {
                crate::diagnostics::DevServerStatus::CompilationFailed { stage, error_snippet } => {
                    format!("\n\n> 🛠️ **【本地开发构建诊断】**: 检测到本地 {stage} 服务处于编译报错状态！\n> 错误简述: `{error_snippet}`\n> 请重点检查最新改动的代码文件是否存在语法/导入错误。")
                }
                crate::diagnostics::DevServerStatus::NotRunning => {
                    format!("\n\n> ⚠️ **【本地服务诊断】**: 目标端口当前无法连接，请确认本地开发服务 (如 npm run serve / vite) 是否正在运行。")
                }
                _ => String::new(),
            };

            Err(format!("{e}{probe_info}"))
        }
    }
}

pub async fn browser_batch(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    if !journal::is_enabled() {
        return browser_batch_inner(args, ctx).await;
    }
    let t0 = std::time::Instant::now();
    journal::record_tool_call(ctx, "browser_batch", args);
    let res = browser_batch_inner(args, ctx).await;
    journal::record_tool_result(ctx, "browser_batch", t0.elapsed().as_millis() as u64, &res);
    res
}

async fn browser_batch_inner(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let session_key = get_session_key(ctx);
    let manager = global_browser_manager();
    let session = manager
        .get(&session_key)
        .await
        .ok_or_else(|| "未找到活动的浏览器调试会话，请先调用 browser_navigate 打开网页".to_string())?;

    // 操作互斥：防并发批次与人工接管交错在同一 CDP target 上
    let _guard = session.acquire_op_lock().await?;

    // ===== 参数归一化（2026-11-30 七期新增，必须在登录门禁之前）=====
    //
    // 实测（会话 94aba16d seq=5-6）：模型发出 {"action":"fill","ref":"@e123"}（字段名错误），
    // 导致 batch_looks_like_login / batch_is_readonly_only 都读不到 op → 都返回 false
    // → 被登录门禁误报成 AUTH_REQUIRED。模型以为需要登录，去读 SOP 后重发，白白浪费 3 步。
    //
    // 修复：参数校验与别名归一化前移到门禁之前。
    //   - 格式确实错误 → 立即返回 INVALID_ARGUMENT（明确告知正确字段名）
    //   - 只是用了别名 → 自动归一化 + 记录告警，后续流程正常走
    let normalized = batch::normalize_batch_args(args)?;
    let normalized_args = &normalized.args;
    let alias_warnings = &normalized.warnings;

    // ===== 登录门禁（2026-11-30 九期重构：从「硬拦截」改为「执行 + 分级提醒」）=====
    //
    // 历史问题（连续 3 个会话复现，八轮补丁未收敛）：
    // 旧判据 `batch_looks_like_login()` 用 `target.contains("password") || value.contains("${secret:")`
    // 假设模型必用 `input[type=password]` + `${secret:}` 占位符。
    //
    // 实测原始参数（会话 9ee7374f）：
    //   seq=29: {"op":"fill","target":"@ee2677aba","value":"zyt"}
    //           {"op":"fill","target":"@ee0593220","value":"123qwe,."}
    //   字段完全合法，但 target 是哈希 ref（不含 "password"）、value 是明文（不含 "${secret:"）
    //   → 判据两个条件都不命中 → 被误判为「非登录批次」→ 硬拦截 → 返回 AUTH_REQUIRED
    //
    // 代价对比：
    //   · 误拦截：模型卡死、5~10 步浪费、用户困惑（已连续 3 个会话出现）
    //   · 误放行：在登录页点了一次业务按钮 → 元素不存在 → 一次失败，模型看到错误自然调整
    //   结论：**误放行代价远小于误拦截**。因此改为「默认放行 + 提醒」。
    let mut auth_notice: Option<String> = None;
    if !batch::batch_is_readonly_only(normalized_args) {
        if let Ok(st) = session.get_debug_state().await {
            if let crate::browser::evaluator::PageHealthState::Unauthenticated { current_url, reason } = &st.page_state {
                let ws = if ctx.workspace.as_os_str().is_empty() {
                    std::path::PathBuf::new()
                } else {
                    ctx.workspace.clone()
                };
                // 只在「写操作 + 看起来不像登录动作」时提醒（避免登录流程本身被噪音干扰）
                let has_write = batch::batch_has_write_ops(normalized_args);
                let looks_login = batch::batch_looks_like_login(normalized_args);
                if has_write && !looks_login {
                    auth_notice = Some(build_auth_notice(&st, &ws, current_url, reason));
                }
                // 注意：不 return，继续执行批次
            }
        }
    }

    // 凭据查询回调：从工作区加密凭据库按 key 解密明文（仅在内存中使用）
    let ws = if ctx.workspace.as_os_str().is_empty() {
        None
    } else {
        Some(ctx.workspace.clone())
    };
    let master_key = if let Some(host) = &ctx.host {
        let state = host.app.state::<crate::AppState>();
        let guard = state.master_key.lock();
        Some(*guard)
    } else {
        None
    };
    let lookup = move |key: &str| -> Option<String> {
        let ws = ws.as_ref()?;
        let mk = master_key.as_ref()?;
        crate::browser::credential::load_secret(ws, mk, key).ok().flatten()
    };

    let outcome = match batch::execute_batch(&session, normalized_args, &lookup).await {
        Ok(o) => o,
        Err(e) => {
            if e.contains("channel closed") || e.contains("CDP 连接已断开") {
                manager.close(&session_key).await;
            }
            return Err(e);
        }
    };

    // 通道级异常时摘除故障会话，便于下次自动重建
    if !outcome.ok && outcome.code.as_deref() == Some("CHANNEL_CLOSED") {
        manager.close(&session_key).await;
    }

    let mut rendered = batch::render_outcome(&outcome);

    // 十一期：结果含告警/失败时，提示日志路径（避免用户手工拷贝诊断数据）
    let has_problem = !outcome.ok
        || rendered.contains("⚠️")
        || rendered.contains("❌");
    if has_problem {
        rendered.push_str(&format!(
            "\n> 📄 详细诊断已写入日志：`{}`（含本次调用的完整 JS 返回/失败原因，无需手工拷贝对话）\n",
            crate::browser::diag::log_path_hint()
        ));
    }

    // 未登录提醒（九期新增）：非阻断，仅追加在结果开头
    if let Some(ref notice) = auth_notice {
        rendered = format!("{notice}{rendered}");
    }

    // 别名兼容告警（七期新增）：用了旧字段名但已自动纠正，提示模型下次用正确字段
    if !alias_warnings.is_empty() {
        let warn_block = format!(
            "> ⚠️ **参数兼容提示**：{}。\n\
             > 已自动按正确字段名处理。正确写法：`{{\"op\":\"fill\",\"target\":\"@e123\",\"value\":\"xxx\"}}`\n\
             > （字段名是 `op` 不是 `action`，是 `target` 不是 `ref`）\n\n",
            alias_warnings.join("；")
        );
        rendered = format!("{warn_block}{rendered}");
    }

    Ok(rendered)
}

/// 构造未登录场景下的「非阻断」提醒（2026-11-30 九期新增）
///
/// 与旧的 `format_auth_diagnosis` 的区别：
/// - 旧版用于 `return Err(...)` 硬拦截，导致模型卡死
/// - 新版只作为**执行结果的前缀提醒**，批次照常执行
fn build_auth_notice(
    st: &BrowserDebugState,
    workspace: &std::path::Path,
    current_url: &str,
    reason: &str,
) -> String {
    let el_count = st.elements.len();
    let mut out = format!(
        "> ⚠️ **当前页面处于未登录态**（原因：`{reason}`，URL：`{current_url}`）\n\
         > 本批次含写操作，但它看起来不像登录动作。已**照常执行**（不再阻断，避免卡死）。\n\
         > 若这是业务操作，很可能因未登录而失败——请确认是否需要先完成登录。\n"
    );
    out.push_str(&format!("> 可交互元素：{el_count} 个\n"));

    if el_count == 0 {
        out.push_str(
            "> ⚠️ **页面无可交互元素，登录表单未渲染**。可能原因：站点要求人工登录、页面仍在加载、\
             或站点侧缓存/凭据异常。建议：让用户在浏览器视窗中人工完成登录，或重新 browser_navigate 同一 URL 重试。\n",
        );
    }
    if !st.notices.is_empty() {
        out.push_str(&format!("> 页面提示：{}\n", st.notices.iter().take(3).cloned().collect::<Vec<_>>().join(" / ")));
    }

    // 复用一个更详细的现场诊断（含控制台错误、报错遮罩等），保持信息完整
    let detail = format_auth_diagnosis(st, workspace, current_url);
    if !detail.is_empty() {
        out.push_str("\n");
        out.push_str(&detail);
    }

    out.push('\n');
    out
}

/// 生成未登录拦截时的现场只读诊断摘要。
///
/// 目的（2026-11-30）：会话 ea4e3cf8 中 Agent 卡在登录第一步，根因是登录页**只渲染水印、
/// 表单未挂载**（截图已证实），但 AUTH_REQUIRED 只告知「需要登录」，未说明页面实际状态，
/// 导致 Agent 反复重试同一套 fill 动作。这里把可交互元素数量、页面提示、控制台错误一并带出，
/// 让 Agent 一眼看出「不是我没登录，而是登录表单根本没渲染」。
fn format_auth_diagnosis(st: &BrowserDebugState, _workspace: &std::path::Path, _current_url: &str) -> String {
    let el_count = st.elements.len();
    let mut out = String::from("### 🔍 未登录页现场诊断（只读，供判断页面是否正常渲染）\n");
    out.push_str(&format!(
        "- **可交互元素数量**: {el_count}{}\n",
        if el_count == 0 { "（⚠️ 为 0 说明登录表单尚未挂载/渲染失败，此时任何 fill/click 都必然失败）" } else { "" }
    ));

    // 【2026-12-02 决策】此处原输出「落盘凭据快照」状态提示。
    // 快照机制整体删除后不再存在该文件，相关文案一并移除，避免误导 Agent 去清理不存在的快照。

    if !st.notices.is_empty() {
        out.push_str("- **页面提示**:\n");
        for n in st.notices.iter().take(5) {
            out.push_str(&format!("  - {n}\n"));
        }
    }
    if !st.dom_overlays.is_empty() {
        out.push_str("- **页面报错遮罩**:\n");
        for o in st.dom_overlays.iter().take(5) {
            out.push_str(&format!("  - {o}\n"));
        }
    }
    if !st.console_errors.is_empty() {
        out.push_str("- **控制台错误（最近 3 条）**:\n");
        for e in st.console_errors.iter().rev().take(3) {
            out.push_str(&format!("  - {e}\n"));
        }
    }

    if el_count == 0 {
        out.push_str(
            "\n> ⚠️ **诊断结论**：页面当前没有任何可交互元素，登录表单未渲染。\n\
             > 可能原因：需要人工登录（站点未保留登录态）、页面仍在加载、或站点侧凭据/缓存异常。\n\
             > 处理建议（按优先级）：\n\
             > 1. 请用户在浏览器视窗中**人工完成一次登录**，登录态会由持久化 profile 缓存自动保留；\n\
             > 2. 重新调用 `browser_navigate` 到同一 URL 重试（等待页面完全加载）；\n\
             > 3. 若仍白屏，改导航到 **`<站点根>/index.html`**（完整重载入口，可绕过前端路由守卫）；\n\
             > 4. 再不行才排查该环境后端（控制台 401 可能指向接口异常）。\n\
             > **不要反复重试 fill/click，它们此刻必然失败。**\n",
        );
    }
    out
}

pub async fn browser_get_debug_state(ctx: &ToolCtx) -> Result<String, String> {
    if !journal::is_enabled() {
        return browser_get_debug_state_inner(ctx).await;
    }
    let t0 = std::time::Instant::now();
    journal::record_tool_call(ctx, "browser_get_debug_state", &serde_json::json!({}));
    let res = browser_get_debug_state_inner(ctx).await;
    journal::record_tool_result(
        ctx,
        "browser_get_debug_state",
        t0.elapsed().as_millis() as u64,
        &res,
    );
    res
}

async fn browser_get_debug_state_inner(ctx: &ToolCtx) -> Result<String, String> {
    let session_key = get_session_key(ctx);
    let manager = global_browser_manager();
    let session = manager
        .get(&session_key)
        .await
        .ok_or_else(|| "未找到活动的浏览器调试会话，请先调用 browser_navigate 打开网页".to_string())?;

    let res = session.get_debug_state().await;
    match res {
        Ok(debug_state) => Ok(debug_state.to_markdown()),
        Err(e) => {
            if e.contains("channel closed") || e.contains("CDP 连接已断开") {
                manager.close(&session_key).await;
            }
            Err(e)
        }
    }
}

pub async fn browser_screenshot(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    if !journal::is_enabled() {
        return browser_screenshot_inner(args, ctx).await;
    }
    let t0 = std::time::Instant::now();
    journal::record_tool_call(ctx, "browser_screenshot", args);
    let res = browser_screenshot_inner(args, ctx).await;
    journal::record_tool_result(
        ctx,
        "browser_screenshot",
        t0.elapsed().as_millis() as u64,
        &res,
    );
    res
}

async fn browser_screenshot_inner(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let full_page = args
        .get("full_page")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let session_key = get_session_key(ctx);
    let manager = global_browser_manager();
    let session = manager
        .get(&session_key)
        .await
        .ok_or_else(|| "未找到活动的浏览器调试会话，请先调用 browser_navigate 打开网页".to_string())?;

    let b64 = match session.capture_screenshot(full_page).await {
        Ok(data) => data,
        Err(e) => {
            if e.contains("channel closed") || e.contains("CDP 连接已断开") {
                manager.close(&session_key).await;
            }
            return Err(e);
        }
    };

    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .map_err(|e| format!("截图 Base64 解码失败: {e}"))?;

    // 1. 获取宿主环境的数据目录与会话 ID
    let (data_dir, session_id) = if let Some(host) = &ctx.host {
        let state = host.app.state::<crate::AppState>();
        let dd = state
            .data_dir
            .lock()
            .clone()
            .unwrap_or_else(|| state.default_data_dir.clone());
        (dd, host.session_id.clone())
    } else {
        // 无宿主上下文时（如单元测试）用可写探测，避免 TEMP 不可写导致截图落盘失败
        (
            fs_probe::resolve_writable_dir(None, "harness_mini_data"),
            session_key.clone(),
        )
    };

    // 2. 委托资产中台：计算 CAS 内容寻址哈希去重并应用滚动配额管理
    let artifact = crate::artifacts::ArtifactManager::store_screenshot(
        &data_dir,
        &session_id,
        &bytes,
        Some("browser"),
    )
    .await?;

    let original_str = artifact.original_path.to_string_lossy().replace('\\', "/");
    let thumb_str = artifact
        .thumbnail_path
        .as_ref()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| original_str.clone());

    // ── 分层说明（勿合并）──
    // 上面 `ArtifactManager::store_screenshot` 是**资产层**：CAS 内容寻址去重 + 20 张滚动配额
    // + 与 purge_session 联动的持久化真迹，落在 data_dir/artifacts 下，需长期保真。
    // 下面这段是 **legacy 快捷文件缓存层**：固定名覆盖写、给人和旧调用方一个"最新一张"的
    // 顺手路径，属可随时丢弃的缓存（已归位到统一 tmp 根，可被 sweep 回收）。
    // 两者职责与生命周期完全不同，不要为了"少写一个文件"把它们合并。

    // 3. 同时更新一份快捷文件（缓存层），保持向下兼容与调试便捷性（扩展名与真实格式一致）
    let legacy_ext = crate::models::detect_image_mime_and_ext(&bytes)
        .map(|(_, ext)| ext)
        .unwrap_or("png");
    let legacy_target = crate::paths::screenshot_dir("browser")
        .join(format!("browser_screenshot.{legacy_ext}"));
    if let Some(parent) = legacy_target.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let _ = tokio::fs::write(&legacy_target, &bytes).await;

    // 调试日志：仅登记资产路径字符串，不复制图片字节
    // （图片由 ArtifactManager 走 CAS 去重 + 滚动配额管理，Agent 侧拿到的也只是路径文本）
    journal::record_artifact(ctx, "browser_screenshot", &original_str);

    let approx_kb = bytes.len() / 1024;
    Ok(format!(
        "### 浏览器页面屏幕快照已成功捕获\n\
         - **资产快照路径**: `{original_str}`\n\
         - **缩略图路径**: `{thumb_str}`\n\
         - **内容指纹 (CAS)**: `{}`\n\
         - **图像体积**: ~{approx_kb} KB\n\n\
         > **注意**：请优先依据 `browser_navigate` 与 `browser_batch` 返回的可交互元素、表格与文本进行纯语义断言；确需排查复杂 CSS 排版或渲染瑕疵时，请直接调用 `recognize_image(path=\"{original_str}\")`。",
        artifact.hash
    ))
}

pub async fn browser_close(ctx: &ToolCtx) -> Result<String, String> {
    let session_key = get_session_key(ctx);
    global_browser_manager().close(&session_key).await;
    Ok("浏览器调试会话已成功关闭".to_string())
}

// ---------------- 调试流程固化工具（flows） ----------------

/// 解析当前 host（origin）：显式入参 > 当前活动会话的页面 URL。
///
/// host **不再是一级维度**，只作为该 app 已验证的访问地址记录进 `origins`，
/// 并在回放前做反向校验。因此这里取不到 host 也不再是致命错误（记为未知）。
async fn resolve_flow_origin(ctx: &ToolCtx, explicit: Option<&str>) -> Option<String> {
    if let Some(h) = explicit.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return flows::sanitize_host(h).ok();
    }
    let session_key = get_session_key(ctx);
    let session = global_browser_manager().get(&session_key).await;
    if let Some(session) = session {
        if let Ok(url) = session.current_url().await {
            let host = flows::host_from_url(&url);
            if !host.is_empty() {
                return Some(host);
            }
        }
    }
    None
}

/// app 解析结果
struct FlowApp {
    /// app 目录名（slug）
    name: String,
    /// 项目绝对路径（唯一键，可为空）
    path: String,
    /// 可供 Agent 指定的候选（当前项目 + 关联项目）
    candidates: Vec<String>,
}

/// 解析目标 app。
///
/// 规则（用户 2026-12-03 明确）：
/// 1. **默认 app = 当前主对话所属项目的 app**（取项目目录名）；
/// 2. 用户/Agent 显式指定其他 app 或关联项目时，落到该 app；
/// 3. 不同 app 的 host 允许重复，**不做任何跨 app 反查**，因此这里不读 host。
fn resolve_flow_app(ctx: &ToolCtx, explicit: Option<&str>) -> Result<FlowApp, String> {
    // 默认 app 候选：当前会话项目的 name/path
    let mut default_name: Option<String> = None;
    let mut default_path = String::new();
    let mut candidates: Vec<String> = Vec::new();

    if let Some(host) = ctx.host.as_ref() {
        let state = host.app.state::<crate::AppState>();
        let db = state.db.lock();
        if let Ok(Some(session)) = crate::store::get_session(&db, &host.session_id) {
            if let Some(pid) = session.project_id.as_deref() {
                if let Ok(Some(project)) = crate::store::get_project(&db, pid) {
                    // 项目路径优先：app 的唯一键与目录名都从它派生
                    let p = project.path.clone().unwrap_or_default();
                    if !p.trim().is_empty() {
                        if let Some(name) = flows::app_name_from_path(std::path::Path::new(&p)) {
                            default_name = Some(name);
                        }
                        default_path = p.clone();
                    } else if !project.name.trim().is_empty() {
                        default_name = flows::sanitize_app_name(&project.name).ok();
                    }
                    if let Some(n) = default_name.clone() {
                        candidates.push(n);
                    }
                }
                // 关联项目同样可作为显式 app 目标（用户要求支持）
                if let Ok(links) = crate::store::list_project_links(&db, pid) {
                    for l in links {
                        if let Some(name) = flows::app_name_from_path(std::path::Path::new(&l.path)) {
                            if !candidates.contains(&name) {
                                candidates.push(name);
                            }
                        }
                    }
                }
            }
        }
    }

    // 显式指定：先尝试在候选（项目 + 关联项目）中匹配，未命中则按名字直接用
    if let Some(raw) = explicit.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let clean = flows::sanitize_app_name(raw)?;
        // 若指定的是当前项目名或关联项目名，沿用其项目路径作为唯一键
        let path = if default_name.as_deref() == Some(clean.as_str()) {
            default_path.clone()
        } else {
            String::new()
        };
        return Ok(FlowApp {
            name: clean,
            path,
            candidates,
        });
    }

    // 默认：当前项目
    if let Some(name) = default_name {
        return Ok(FlowApp {
            name,
            path: default_path,
            candidates,
        });
    }

    // 会话未绑定项目：退化为工作区目录名
    let name = flows::app_name_from_path(&ctx.workspace).ok_or_else(|| {
        "无法确定目标 app：当前会话未绑定项目，且工作区目录名无法派生出合法 app 名。请显式传 `app`（如 \"harness_go-web\"）".to_string()
    })?;
    if !candidates.contains(&name) {
        candidates.push(name.clone());
    }
    Ok(FlowApp {
        name,
        path: ctx.workspace.to_string_lossy().to_string(),
        candidates,
    })
}

pub async fn save_browser_flow(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let flow = args
        .get("flow")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "缺少必需参数 `flow`（如 login / 新增机构）".to_string())?;

    let steps_val = args
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            "缺少必需参数 `steps`：请把本次**已验证跑通**的 browser_batch steps 数组原样传入"
                .to_string()
        })?;
    if steps_val.is_empty() {
        return Err("`steps` 不能为空数组".into());
    }

    let app = resolve_flow_app(ctx, args.get("app").and_then(|v| v.as_str()))?;
    let origin = resolve_flow_origin(ctx, args.get("host").and_then(|v| v.as_str()))
        .await
        .unwrap_or_default();

    let pitfalls: Vec<String> = args
        .get("pitfalls")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let info = flows::save_flow(
        &ctx.workspace,
        &app.name,
        &app.path,
        flow,
        &origin,
        args.get("goal").and_then(|v| v.as_str()).unwrap_or(""),
        args.get("url").and_then(|v| v.as_str()).unwrap_or(""),
        steps_val,
        &pitfalls,
        args.get("selectors"),
        args.get("notes").and_then(|v| v.as_str()).unwrap_or(""),
    )
    .await?;

    let mut out = format!(
        "### 调试流程已{}：`{}` @ app `{}`\n\
         - **落盘路径**: `{}`\n\
         - **本次访问地址**: {}\n\
         - **已登记地址**: {}\n\
         - **步骤数**: {}\n\
         - **累计成功次数**: {}\n\
         > 下次调试同一模块，先调 `load_browser_flow(flow=\"{}\")` 取回步骤直接回放，无需再探查控件类型。\n\
         > 同一 app 无论用哪个地址访问，都只有这一份流程文件（地址只记入 origins，不参与存储）。",
        if info.created { "创建" } else { "更新" },
        info.flow,
        info.app,
        info.rel_path,
        if info.origin.is_empty() { "-（未取到，未记录）" } else { &info.origin },
        if info.origins.is_empty() {
            "-".to_string()
        } else {
            info.origins.join("、")
        },
        info.steps_count,
        info.success_count,
        info.flow
    );
    if !info.warnings.is_empty() {
        out.push_str("\n\n⚠️ **注意**：\n");
        for w in &info.warnings {
            out.push_str(&format!("- {}\n", w));
        }
    }
    Ok(out)
}

pub async fn load_browser_flow(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let flow = args.get("flow").and_then(|v| v.as_str());
    let app = resolve_flow_app(ctx, args.get("app").and_then(|v| v.as_str()))?;

    let Some(flow) = flow.filter(|s| !s.trim().is_empty()) else {
        // 未指定 flow 时降级为索引，避免 Agent 靠猜名字
        let index = flows::list_flows(&ctx.workspace, Some(&app.name)).await?;
        return Ok(format!(
            "（未指定 flow，返回当前 app `{}` 的流程索引）\n\n{index}",
            app.name
        ));
    };

    let (meta, content) = flows::read_flow(&ctx.workspace, &app.name, flow).await?;

    // 反向校验：当前页面 host 不在该 flow 已验证的 origins 内时，提示风险但不阻断
    // （同 app 换地址访问是合法场景，只需让 Agent 知道可能因选择器差异而失败）
    let current_origin = resolve_flow_origin(ctx, args.get("host").and_then(|v| v.as_str())).await;
    let origin_warning = match current_origin.as_deref() {
        Some(h) if !meta.origins.is_empty() && !flows::origin_is_known(&meta.origins, h) => {
            format!(
                "\n> ⚠️ **地址未登记**：该流程来自 app `{}`，但当前页面地址 `{h}` 不在已验证列表（{}）内。\n\
                 > 同 app 换地址时选择器通常一致，但仍建议先用少量步骤试跑，失败再局部修正。\n",
                meta.app,
                meta.origins.join("、")
            )
        }
        _ => String::new(),
    };

    // 返回体组装交给纯函数 render_load_response（体积契约由单测守护）
    Ok(flows::render_load_response(
        &meta,
        &content,
        &app.name,
        &origin_warning,
    ))
}

pub async fn list_browser_flows(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    // 默认只看当前 app（用户明确：只在当前项目对应 app 内读写，无需在意其他 app）
    // 显式传 all=true 时才列全部（供人工总览）
    let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    if all {
        return flows::list_flows(&ctx.workspace, None).await;
    }
    let app = resolve_flow_app(ctx, args.get("app").and_then(|v| v.as_str()))?;
    flows::list_flows(&ctx.workspace, Some(&app.name)).await
}

/// 加密写入浏览器凭据（`${secret:KEY}` 背后的值）
///
/// 缺口背景：`credential::save_secret` 此前无任何生产调用点，`${secret:}` 链路是断的
/// ——文档与告警都推荐使用占位符，但 Agent 无处写入实际口令。
pub async fn browser_set_secret(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少必需参数 `key`（如 ADMIN_PWD 或 harness_go.ADMIN_PWD）".to_string())?;
    let value = args
        .get("value")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "缺少必需参数 `value`（明文只在内存中短暂存在，加密后立即落盘）".to_string())?;
    if value.is_empty() {
        return Err("`value` 不能为空字符串".to_string());
    }

    // 推荐 <app>.<KEY> 命名以避免多 app 撞车；未带前缀时按 app 自动补全
    let app = resolve_flow_app(ctx, args.get("app").and_then(|v| v.as_str()))?;
    let final_key = if key.contains('.') {
        key.to_string()
    } else {
        format!("{}.{key}", app.name)
    };

    let master_key: [u8; 32] = match ctx.host.as_ref() {
        Some(h) => {
            let state = h.app.state::<crate::AppState>();
            // 锁序统一为 db → master；此处 db 已释放，只取 master
            let k = *state.master_key.lock();
            k
        }
        None => {
            return Err(
                "缺少宿主上下文，无法取得主密钥（只能在 run 期间调用）".to_string(),
            )
        }
    };

    credential::save_secret(&ctx.workspace, &master_key, &final_key, value)?;

    Ok(format!(
        "### 凭据已加密保存\n\
         - **KEY**: `{final_key}`\n\
         - **明文长度**: {} 字符（已 AES-256-GCM 加密，落盘为密文，不会进入对话上下文）\n\
         > 在 `browser_batch` 的 steps 里用 `${{secret:{final_key}}}` 引用；\
         回执与日志中一律显示 `***`。",
        value.chars().count()
    ))
}

#[cfg(test)]
mod tests {
    use super::detector::detect_chromium_path;
    use super::dom_script::build_interact_script;

    #[test]
    fn test_detect_chromium() {
        let path = detect_chromium_path();
        assert!(path.is_ok(), "应当成功检测到本地安装的 Edge 或 Chrome: {:?}", path);
        let p = path.unwrap();
        assert!(p.exists());
    }

    #[test]
    fn test_build_interact_script() {
        let script = build_interact_script("type", "@e1", Some("zyt 123"));
        assert!(script.contains("data-harness-ref"));
        assert!(script.contains("@e1"));
        assert!(script.contains("zyt 123"));
        assert!(script.contains("dispatchEvent"));
    }

    #[test]
    fn test_build_scroll_script() {
        use super::dom_script::build_scroll_script;
        let s_down = build_scroll_script("down", Some(500.0), None);
        assert!(s_down.contains("scrollBy"));
        assert!(s_down.contains("500"));

        let s_target = build_scroll_script("down", None, Some("@e12"));
        assert!(s_target.contains("data-harness-ref"));
        assert!(s_target.contains("@e12"));
        assert!(s_target.contains("scrollIntoView"));

        let s_top = build_scroll_script("top", None, None);
        assert!(s_top.contains("scrollTo"));
    }

    #[tokio::test]
    async fn test_browser_daemon_and_context_lifecycle() {
        let daemon = super::transport::global_browser_daemon();
        let cdp = daemon.ensure_running().await;
        assert!(cdp.is_ok(), "Daemon 应能正常拉起 Chromium 并连接 CDP: {:?}", cdp.err());

        // 1. 测试创建隔离上下文
        let ctx = daemon.create_context().await;
        assert!(ctx.is_ok(), "应当成功创建独立的 BrowserContext: {:?}", ctx.err());
        let context_id = ctx.unwrap();

        // 2. 在该上下文中创建页面 Target
        let target = daemon.create_target_in_context(Some(&context_id), "about:blank").await;
        assert!(target.is_ok(), "应当成功在 Context 下创建 Target: {:?}", target.err());
        let target_id = target.unwrap();

        // 3. 挂载会话
        let session = daemon.attach_to_target(&target_id).await;
        assert!(session.is_ok(), "应当成功挂载至 Target 获得 sessionId: {:?}", session.err());

        // 4. 清理 Target 与 Context
        let _ = daemon.close_target(&target_id).await;
        let _ = daemon.dispose_context(&context_id).await;
        daemon.stop().await;
    }
}
