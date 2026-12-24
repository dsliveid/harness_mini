mod agent;
mod approval;
pub mod artifacts;
pub mod browser;
mod commands;
pub mod context;
/// 桌面应用 computer use：隐藏桌面隔离 + 抓图（Win32 底层地基）
pub mod desktop;
pub mod diagnostics;
mod diffutil;
mod growth;
pub mod images;
pub mod jev;
mod llm;
pub mod mcp;
pub mod memory;
mod models;
mod paths;
mod panic_guard;
pub mod plan;
pub mod policy;
pub mod protocol;
mod secrets;
pub mod server;
/// 会话运行取证与自动归因（run_diagnostics 的可读化层）
pub mod diag;
pub mod session_bundle;
pub mod single_instance;
/// 数据目录独占锁：崩溃未读对账的多实例防误判
pub mod instance_lock;
mod skills;
pub mod snapshot;
pub mod snapshot_fs;
pub mod snapshot_gc;
pub mod snapshot_revert;
mod sop;
pub mod sop_catalog;
mod store;
pub mod task;
mod temp;
pub mod text;
/// 未读标记的视觉出口（托盘红点 / 任务栏 overlay）与未读状态统一入口
pub mod tray_badge;
pub(crate) mod tools;

use agent::SessionHandle;
use approval::Decision;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;
use parking_lot::Mutex;
use tauri::Manager;
use tokio::sync::oneshot;

/// 等待用户审批的挂起请求
pub struct PendingApproval {
    pub session_id: String,
    /// 归属根会话 ID（侧栏过滤依据）
    pub owner_session_id: String,
    /// 完整请求，供 `list_sidebar_pending` 权威回放（前端错过事件后仍可自愈）
    pub req: crate::models::ApprovalRequest,
    /// true = 已自动通过（如步数 30s 超时），条目常驻等待用户确认
    pub settled: bool,
    /// settled 时的附加说明（如"已自动追加 50 步并继续运行"）
    pub settled_note: Option<String>,
    pub tx: oneshot::Sender<Decision>,
}

/// 等待用户确认的上下文自动压缩挂起请求
pub struct PendingCompaction {
    pub session_id: String,
    /// 归属根会话 ID（侧栏过滤依据）
    pub owner_session_id: String,
    /// 完整请求，供 `list_sidebar_pending` 权威回放
    pub req: crate::models::CompactionRequest,
    /// true = 已自动应用，条目常驻等待用户确认（"只有确认后才消失"）
    pub settled: bool,
    pub tx: oneshot::Sender<crate::models::CompactionDecision>,
    /// 暂停标志：置位后进入手动模式，永不自动超时（点「查看」时置位）
    pub pause_flag: std::sync::Arc<AtomicBool>,
}

/// 最大步数自动追加审批的护栏上限：同一会话累计自动通过达到该次数后转为纯人工等待。
/// 用户人工确认一次即把计数重置为 0，可再次享受自动额度。
pub const AUTO_STEP_EXT_LIMIT: u32 = 3;
/// 最大步数审批自动通过时默认追加的步数（与前端 StepApprovalCard 默认值保持一致）
pub const AUTO_STEP_EXT_EXTRA: u32 = 50;
/// 最大步数审批的自动通过倒计时（秒）
pub const STEP_EXT_AUTO_APPROVE_SECS: u64 = 30;

pub struct RunningCommand {
    pub session_id: String,
    pub pid: Option<u32>,
    pub tx: tokio::sync::oneshot::Sender<()>,
}


pub struct AppState {
    pub db: Mutex<rusqlite::Connection>,
    /// 生效的数据目录；None = 程序目录不可写，等待用户选择（DB 为内存哨兵库）。
    /// 切换数据目录时原地替换连接（热切换，进程不重启）。
    pub data_dir: Mutex<Option<PathBuf>>,
    pub data_pending: AtomicBool,
    /// 默认数据目录（程序同级 data\；用于设置页展示）
    pub default_data_dir: PathBuf,
    /// data_pending 时不可写目录的提示信息
    pub unwritable_path: Option<String>,
    /// 是否使用自定义数据目录（指针文件生效）
    pub is_custom_dir: AtomicBool,
    /// API Key 加密主密钥（data_pending 时为临时密钥，数据仅存内存、退出即失效；
    /// 切换数据目录时随库一起更换，锁序统一为 db → master）
    pub master_key: Mutex<[u8; 32]>,
    pub handles: Mutex<HashMap<String, SessionHandle>>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    pub compactions: Mutex<HashMap<String, PendingCompaction>>,
    /// 最大步数自动追加审批的会话级计数（key = session_id）。
    /// 达到 `AUTO_STEP_EXT_LIMIT` 后转为纯人工等待；人工确认一次即重置为 0。
    /// 会话级隔离：主会话与各子会话是不同的 key，主子互不影响。
    pub auto_step_ext_count: Mutex<HashMap<String, u32>>,
    pub running_commands: Mutex<HashMap<String, RunningCommand>>,
    /// 命令作业注册表：长命令作业化后，作业句柄（job_id）与累积输出在此跨 run 存活，
    /// 使「等待超时 → 转后台 → poll_command 续取」成为可能。会话结束时由 reap_session 清理。
    pub command_jobs: std::sync::Arc<crate::tools::command_job::JobRegistry>,
    pub app: OnceLock<tauri::AppHandle>,
    pub snapshot: snapshot::SnapshotStore,
    pub event_bus: tokio::sync::broadcast::Sender<(String, serde_json::Value)>,
    pub file_viewer_init_tab: Mutex<Option<serde_json::Value>>,
    pub session_pool: crate::session_bundle::SessionPool,
    pub message_session_cache: Mutex<HashMap<String, String>>,
    /// 按月轮转日志库写线程句柄（审计态：llm_requests / tool_call_logs）。
    /// 调用方仅入队，DB/文件 IO 全部在独立写线程内批量执行，不阻塞业务路径。
    pub log_writer: Mutex<crate::store::logs::LogWriter>,
    /// 存储模式开关（步骤14）：0=single（一律 catalog，回滚通路）| 1=hybrid（默认）| 2=split。
    /// 用原子量缓存，避免热路径 with_session_db 每次回查 settings 表；由 set_storage_mode 命令同步更新。
    pub storage_mode: std::sync::atomic::AtomicU8,
    /// 当前用户正在前台查看的会话 ID（None = 窗口失焦或无会话）。
    /// 用途：run 结束置未读前的「前台豁免」判定 —— 用户正盯着看的会话不该被点亮。
    /// 由前端 set_active_session 命令在切换会话 / 窗口 focus·blur 时上报。
    pub active_session: Mutex<Option<String>>,
}

impl AppState {
    /// 执行会话专属库操作。统一调度会话连接池与物理库隔离。
    /// storage.mode = single 时强制走 catalog（步骤14 回滚通路：切换后应用仍能读写未迁移数据）。
    pub fn with_session_db<F, R>(&self, session_id: &str, f: F) -> Result<R, String>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<R, String>,
    {
        let data_dir_opt = self.data_dir.lock().clone();
        if self.storage_mode.load(std::sync::atomic::Ordering::Relaxed) == crate::store::core::MODE_SINGLE {
            let catalog_db = self.db.lock();
            return f(&catalog_db);
        }
        if let Some(ref data_dir) = data_dir_opt {
            let bundle = crate::session_bundle::SessionBundle::new(session_id, data_dir);
            if bundle.is_archived() {
                if let Ok(conn) = bundle.open_db_readonly() {
                    return f(&conn);
                }
            }
            let conn_arc = self.session_pool.get_or_open(data_dir, session_id)?;
            let conn = conn_arc.lock();
            return f(&conn);
        }
        let catalog_db = self.db.lock();
        f(&catalog_db)
    }

    /// 【运行态单点真源】列出当前正在运行的会话，返回 (session_id, run_id)。
    ///
    /// 数据来源是进程内 `handles` 表：会话 spawn 时同步写入 `"starting"` 占位串，
    /// 建立 run 后换成真实 run_id，run 循环退出时置 None（见 agent/mod.rs）。
    /// 该路径不依赖事件送达、不受前端刷新（Webview reload）影响，是本进程最权威的活体状态。
    ///
    /// 🚨 死锁铁律：本函数【绝对不得】触碰 `self.db`。
    /// MODE_SINGLE 下 `with_session_db` 会再次加锁 catalog，若调用方已持 db 锁即死锁；
    /// 而 `list_running_sessions` 这类命令恰恰是最热的调用点。故此处只允许持
    /// `handles` 锁 + 单个 `SessionHandle.active_run` 锁。
    ///
    /// 注：返回值中的 run_id 可能为 `"starting"` 占位串，属合法值。
    pub fn running_sessions(&self) -> Vec<(String, String)> {
        let handles = self.handles.lock();
        handles
            .iter()
            .filter_map(|(session_id, h)| {
                let run = h.active_run.lock();
                run.as_ref().map(|run_id| (session_id.clone(), run_id.clone()))
            })
            .collect()
    }

    pub fn cache_message_session(&self, message_id: &str, session_id: &str) {
        let mut cache = self.message_session_cache.lock();
        cache.insert(message_id.to_string(), session_id.to_string());
    }

    /// 根据 task_id 定位长任务所属会话 ID（缓存 → 活跃连接池 → catalog → 物理分库扫描）。
    /// 缓存键复用 message_session_cache（"task:{id}" 前缀避免与消息 ID 冲突）。
    pub fn find_session_by_task_id(&self, task_id: &str) -> Option<String> {
        let cache_key = format!("task:{task_id}");
        {
            let cache = self.message_session_cache.lock();
            if let Some(sid) = cache.get(&cache_key) {
                return Some(sid.clone());
            }
        }

        let probe = |conn: &rusqlite::Connection| -> bool {
            conn.query_row(
                "SELECT 1 FROM long_tasks WHERE id = ?1",
                rusqlite::params![task_id],
                |_| Ok(true),
            )
            .unwrap_or(false)
        };

        // 活跃连接池中的会话库
        for sid in self.session_pool.active_session_ids() {
            if self.with_session_db(&sid, |conn| Ok(probe(conn))).unwrap_or(false) {
                self.cache_message_session(&cache_key, &sid);
                return Some(sid);
            }
        }

        // catalog 主库（未迁移的老数据）
        let cat: Option<String> = {
            let db = self.db.lock();
            db.query_row(
                "SELECT session_id FROM long_tasks WHERE id = ?1",
                rusqlite::params![task_id],
                |r| r.get(0),
            )
            .ok()
        };
        if let Some(ref sid) = cat {
            self.cache_message_session(&cache_key, sid);
            return cat;
        }

        // 扫描 sessions/ 物理分库
        let data_dir_opt = self.data_dir.lock().clone();
        if let Some(ref data_dir) = data_dir_opt {
            if let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) {
                for entry in entries.flatten() {
                    let sid = entry.file_name().to_string_lossy().to_string();
                    if self.with_session_db(&sid, |conn| Ok(probe(conn))).unwrap_or(false) {
                        self.cache_message_session(&cache_key, &sid);
                        return Some(sid);
                    }
                }
            }
        }
        None
    }

    /// 执行长任务专属库操作（步骤11）：按 task_id 定位会话后路由到其 session.db；
    /// 定位失败（未迁移/异常）回落 catalog 主库，保持 hybrid 兼容语义。
    pub fn with_task_db<F, R>(&self, task_id: &str, f: F) -> Result<R, String>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<R, String>,
    {
        if let Some(sid) = self.find_session_by_task_id(task_id) {
            return self.with_session_db(&sid, f);
        }
        let db = self.db.lock();
        f(&db)
    }

    /// 根据 message_id 定位其所属会话 ID（优先查缓存，再查活跃连接池，最后扫描物理分库）
    pub fn find_session_by_message_id(&self, message_id: &str) -> Option<String> {
        let cache = self.message_session_cache.lock();
        if let Some(sid) = cache.get(message_id) {
            return Some(sid.clone());
        }

        // 检查活跃连接池中的各会话库
        let active_sids = self.session_pool.active_session_ids();
        for sid in &active_sids {
            let res: Result<bool, _> = self.with_session_db(sid, |conn| {
                conn.query_row("SELECT 1 FROM messages WHERE id = ?1", rusqlite::params![message_id], |_| Ok(true)).map_err(|e| e.to_string())
            });
            if res.unwrap_or(false) {
                self.cache_message_session(message_id, sid);
                return Some(sid.clone());
            }
        }

        // 检查 catalog 主库（针对尚未迁移的旧数据或单表模式）
        let cat_res: Option<String> = {
            let db = self.db.lock();
            db.query_row("SELECT session_id FROM messages WHERE id = ?1", rusqlite::params![message_id], |r| r.get(0)).ok()
        };
        if let Some(ref sid) = cat_res {
            self.cache_message_session(message_id, sid);
            return cat_res;
        }

        // 扫描 sessions/ 目录
        let data_dir_opt = self.data_dir.lock().clone();
        if let Some(ref data_dir) = data_dir_opt {
            let sessions_dir = data_dir.join("sessions");
            if let Ok(entries) = std::fs::read_dir(sessions_dir) {
                for entry in entries.flatten() {
                    let sid = entry.file_name().to_string_lossy().to_string();
                    let res: Result<bool, _> = self.with_session_db(&sid, |conn| {
                        conn.query_row("SELECT 1 FROM messages WHERE id = ?1", rusqlite::params![message_id], |_| Ok(true)).map_err(|e| e.to_string())
                    });
                    if res.unwrap_or(false) {
                        self.cache_message_session(message_id, &sid);
                        return Some(sid);
                    }
                }
            }
        }
        None
    }

    /// 根据 tool_event_id 定位其所属会话 ID
    pub fn find_session_by_tool_event_id(&self, tool_event_id: &str) -> Option<String> {
        let active_sids = self.session_pool.active_session_ids();
        for sid in &active_sids {
            let res: Result<bool, _> = self.with_session_db(sid, |conn| {
                conn.query_row(
                    "SELECT 1 FROM tool_file_snapshots WHERE tool_event_id = ?1 UNION ALL SELECT 1 FROM tool_events WHERE id = ?1 LIMIT 1",
                    rusqlite::params![tool_event_id],
                    |_| Ok(true),
                ).map_err(|e| e.to_string())
            });
            if res.unwrap_or(false) {
                return Some(sid.clone());
            }
        }

        let cat_res: Option<String> = {
            let db = self.db.lock();
            db.query_row(
                "SELECT session_id FROM tool_file_snapshots WHERE tool_event_id = ?1 LIMIT 1",
                rusqlite::params![tool_event_id],
                |r| r.get(0),
            ).ok()
        };
        if cat_res.is_some() {
            return cat_res;
        }

        let data_dir_opt = self.data_dir.lock().clone();
        if let Some(ref data_dir) = data_dir_opt {
            let sessions_dir = data_dir.join("sessions");
            if let Ok(entries) = std::fs::read_dir(sessions_dir) {
                for entry in entries.flatten() {
                    let sid = entry.file_name().to_string_lossy().to_string();
                    let res: Result<bool, _> = self.with_session_db(&sid, |conn| {
                        conn.query_row(
                            "SELECT 1 FROM tool_file_snapshots WHERE tool_event_id = ?1 UNION ALL SELECT 1 FROM tool_events WHERE id = ?1 LIMIT 1",
                            rusqlite::params![tool_event_id],
                            |_| Ok(true),
                        ).map_err(|e| e.to_string())
                    });
                    if res.unwrap_or(false) {
                        return Some(sid);
                    }
                }
            }
        }

        None
    }

    pub fn emit(&self, event: &str, payload: &impl serde::Serialize) {
        if let Ok(val) = serde_json::to_value(payload) {
            self.update_snapshot(event, &val);
            let _ = self.event_bus.send((event.to_string(), val));
        }
        if let Some(app) = self.app.get() {
            let _ = tauri::Emitter::emit(app, event, payload);
        }
    }

    fn update_snapshot(&self, event: &str, payload: &serde_json::Value) {
        match event {
            "message:delta" => {
                if let (Some(sid), Some(delta)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("delta").and_then(|v| v.as_str()),
                ) {
                    let mid = payload.get("messageId").and_then(|v| v.as_str());
                    self.snapshot.append_content_delta(sid, delta, mid);
                }
            }
            "message:reasoning:delta" => {
                if let (Some(sid), Some(delta)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("delta").and_then(|v| v.as_str()),
                ) {
                    let mid = payload.get("messageId").and_then(|v| v.as_str());
                    self.snapshot.append_reasoning_delta(sid, delta, mid);
                }
            }
            "run:status" => {
                if let (Some(sid), Some(status)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("status").and_then(|v| v.as_str()),
                ) {
                    if status == "running" {
                        let run_id = payload.get("runId").and_then(|v| v.as_str()).unwrap_or("");
                        self.snapshot.start_run(sid, run_id);
                    } else {
                        self.snapshot.finish_run(sid);
                    }
                }
            }
            "tool:preparing" => {
                if let (Some(sid), Some(cid), Some(tname)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("callId").and_then(|v| v.as_str()),
                    payload.get("toolName").and_then(|v| v.as_str()),
                ) {
                    self.snapshot.start_tool_preparing(sid, cid, tname);
                }
            }
            "tool:preparing_delta" => {
                if let (Some(sid), Some(cid), Some(delta)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("callId").and_then(|v| v.as_str()),
                    payload.get("delta").and_then(|v| v.as_str()),
                ) {
                    self.snapshot.append_tool_args_delta(sid, cid, delta);
                }
            }
            "tool:update" => {
                if let (Some(sid), Some(ev_val)) = (
                    payload.get("sessionId").and_then(|v| v.as_str()),
                    payload.get("event"),
                ) {
                    if let Ok(ev) = serde_json::from_value::<crate::models::ToolEvent>(ev_val.clone()) {
                        if ev.status == "running" || ev.status == "pending_approval" {
                            self.snapshot.upsert_tool_event(sid, ev);
                        } else {
                            self.snapshot.remove_finished_tool_event(sid, &ev.id);
                        }
                    }
                }
            }
            "approval:request" => {
                if let Ok(req) = serde_json::from_value::<crate::models::ApprovalRequest>(payload.clone()) {
                    self.snapshot.set_pending_approval(&req.session_id.clone(), Some(req));
                }
            }
            "approval:resolved" => {
                if let Some(sid) = payload.get("sessionId").and_then(|v| v.as_str()) {
                    self.snapshot.set_pending_approval(sid, None);
                }
            }
            "compaction:request" => {
                if let Ok(req) = serde_json::from_value::<crate::models::CompactionRequest>(payload.clone()) {
                    self.snapshot.set_pending_compaction(&req.session_id.clone(), Some(req));
                }
            }
            "compaction:resolved" | "compaction:timeout" => {
                if let Some(sid) = payload.get("sessionId").and_then(|v| v.as_str()) {
                    self.snapshot.set_pending_compaction(sid, None);
                }
            }
            _ => {}
        }
    }
}

/// 统一事件派发入口：若已注入 AppState 则通过 AppState::emit 维护内存快照与事件总线，否则走原生 Tauri emit
pub fn emit_event(app: &tauri::AppHandle, event: &str, payload: &impl serde::Serialize) {
    if let Some(state) = app.try_state::<AppState>() {
        state.emit(event, payload);
    } else {
        let _ = tauri::Emitter::emit(app, event, payload);
    }
}

/// 崩溃未读对账：把「上次停在 running/pending」的顶层会话标记为中断待查看。
///
/// 为什么必须由启动时对账补记：进程被杀 / panic / 断电时，run 收尾代码根本没有执行机会，
/// 这些会话会永远停留在 running；下次启动它们必然不可能还活着。
///
/// 多实例保护：先抢数据目录独占锁，抢不到说明有活实例在用同一数据目录，
/// 此时那些 running 会话可能正是对方在跑的 → 必须整体跳过，绝不误标。
///
/// ⚠️ 锁纪律：本函数内部只做短锁（`db.lock()` 取候选 + 逐个 UPDATE），
/// 不得在持有 `st.db` 的代码块内调用 `mark_unread` 那类会取 `data_dir` 锁的函数。
fn reconcile_crash_unread(app: &tauri::AppHandle, data_dir: &std::path::Path) {
    let t0 = std::time::Instant::now();
    let Some((marked, total)) = crate::instance_lock::run_if_exclusive(data_dir, || {
        let state = app.state::<AppState>();
        // 1. 短锁取候选列表
        let candidates = {
            let db = state.db.lock();
            store::list_crash_candidates(&db)
        };
        if candidates.is_empty() {
            return (0usize, 0usize);
        }
        // 2. 逐个标记：先补 runs 表的 interrupted 兜底，再置未读
        let mut marked = 0usize;
        for sid in &candidates {
            // fail_open_runs 走会话分库（内部会取 data_dir 锁），必须先释放 catalog 锁
            let _ = state.with_session_db(sid, |conn| store::fail_open_runs(conn, sid));
            // 同步把 catalog 的 last_run_status 修正为 interrupted，避免前端一直显示「运行中」
            {
                let db = state.db.lock();
                let _ = store::set_session_last_run_status(&db, sid, "interrupted");
                if store::mark_session_unread(&db, sid, tray_badge::UNREAD_ABORTED).unwrap_or(false) {
                    marked += 1;
                }
            }
        }
        // 3. 历史脏数据纠正：`unread_kind='aborted'` 但 run 实际是 done 的会话 →
        //    说明是旧版「termination_cause 只写不删」遗留的误标，降级为 completed（蓝点）。
        //    只降不升：绝不把已完成会话改成中断，避免二次污染。
        let mut corrected = 0usize;
        {
            let to_fix = {
                let db = state.db.lock();
                store::list_aborted_but_done(&db)
            };
            for sid in &to_fix {
                let db = state.db.lock();
                if store::downgrade_aborted_unread(&db, sid).unwrap_or(false) {
                    corrected += 1;
                }
            }
        }
        if corrected > 0 {
            eprintln!("[Unread] 已纠正 {} 个误标为中断、实际已完成的会话（旧版归因残留）", corrected);
        }
        let db = state.db.lock();
        let total = store::count_unread(&db);
        (marked, total as usize)
    }) else {
        // 抢锁失败/判定失败：只做角标初始化（依据既有持久化状态），不对账
        tray_badge::init_badge(app);
        return;
    };
    if total == 0 && marked == 0 {
        eprintln!("[Unread] 崩溃对账: 无候选会话（{} ms）", t0.elapsed().as_millis());
    } else {
        eprintln!(
            "[Unread] 崩溃对账完成: {} 个会话标记为中断未读 | 当前未读总数 {} | 总计 {} ms",
            marked,
            total,
            t0.elapsed().as_millis()
        );
    }
    // 3. 依据最终状态点亮/熄灭托盘与任务栏红点
    tray_badge::init_badge(app);
    // 4. 广播一次让前端侧栏同步（含 persisted 的未读状态）
    let _ = tauri::Emitter::emit(app, "unread:changed", serde_json::json!({
        "sessionId": null,
        "unreadKind": null,
        "anyUnread": total > 0,
    }));
}

/// 显示并聚焦主窗口
pub fn show_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn mem_db() -> Result<rusqlite::Connection, String> {
    let conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    store::init_schema(&conn)?;
    Ok(conn)
}

/// 在确定可写的数据目录中完成旧库迁移、主密钥加载与数据库打开。
///
/// ⚠️ 本函数在**主窗口创建之前同步执行**，其中任何一步耗时都会直接体现为
/// 「双击图标后转圈/白屏」的首启卡顿。故各阶段均输出计时，便于复现时定位。
fn init_real_db(dir: &Path, legacy_dir: Option<&Path>) -> Result<([u8; 32], rusqlite::Connection), String> {
    let t_all = std::time::Instant::now();

    let t = std::time::Instant::now();
    paths::migrate_legacy_db(dir, legacy_dir)?;
    let migrate_ms = t.elapsed().as_millis();

    let t = std::time::Instant::now();
    let master = secrets::load_or_create_master_key(dir)?;
    let key_ms = t.elapsed().as_millis();

    let t = std::time::Instant::now();
    let db = store::open_db(&dir.join("harness_mini.db"))?;
    let open_ms = t.elapsed().as_millis();

    // 旧版本 keyring 凭据一次性迁入加密 secrets 表
    let t = std::time::Instant::now();
    let _ = store::migrate_secrets_from_keyring(&db, &master);
    let secrets_ms = t.elapsed().as_millis();

    // 启动时自适应校准临时空间路径至当前数据目录（支持程序/数据迁移后自动重定位）
    let t = std::time::Instant::now();
    let _ = temp::rebase_temp_storage(&db, dir);
    let temp_ms = t.elapsed().as_millis();

    // 启动时收敛上次崩溃或异常退出的残留状态（批量 UPDATE，纯 catalog 内操作）
    let t = std::time::Instant::now();
    let _ = store::startup_reconcile(&db);
    let reconcile_ms = t.elapsed().as_millis();

    // 启动时自愈清理可能残留的孤儿 Bundle 与附件。
    // 注意：这一步会对 sessions/ 与 attachments/ 下**每个**目录各做一次 catalog 查询，
    // 目录数（≈分库数）越多越慢，是首启卡顿的高嫌疑点，故单独计时。
    let t = std::time::Instant::now();
    let _ = session_bundle::reconcile_orphan_bundles(&db, dir);
    let orphan_ms = t.elapsed().as_millis();

    eprintln!(
        "[Core] 启动初始化完成 | 迁移旧库 {} ms / 主密钥 {} ms / 打开库 {} ms / \
         keyring 迁移 {} ms / 临时空间校准 {} ms / 启动状态收敛 {} ms / 孤儿清理 {} ms / 总计 {} ms",
        migrate_ms, key_ms, open_ms, secrets_ms, temp_ms, reconcile_ms, orphan_ms,
        t_all.elapsed().as_millis()
    );
    Ok((master, db))
}

/// 解析数据目录并打开数据库：自定义目录（指针文件）优先，其次默认目录（程序同级 data）。
/// 目录不可写或初始化失败时进入待选择状态：DB 用内存哨兵库顶替，等待用户在界面中选择数据目录。
fn resolve_and_open(
    legacy_dir: Option<&Path>,
    custom_dir: Option<&Path>,
    default_dir: &Path,
) -> Result<(Option<PathBuf>, [u8; 32], rusqlite::Connection, bool, Option<String>), String> {
    let chosen = custom_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| default_dir.to_path_buf());
    if paths::ensure_writable(&chosen) {
        match init_real_db(&chosen, legacy_dir) {
            Ok((master, db)) => return Ok((Some(chosen), master, db, false, None)),
            Err(e) => {
                return Ok((
                    None,
                    secrets::ephemeral_master_key(),
                    mem_db()?,
                    true,
                    Some(format!("{}（初始化失败：{e}）", chosen.display())),
                ))
            }
        }
    }
    Ok((
        None,
        secrets::ephemeral_master_key(),
        mem_db()?,
        true,
        Some(chosen.display().to_string()),
    ))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 0. 最先安装全局 panic hook：release 构建 strip+lto 后崩溃无任何痕迹，
    //    此处把 panic 位置/线程/消息落盘至数据目录 crash.log，将静默闪退转为可追溯事件。
    //    注意必须在任何业务代码之前安装，才能覆盖启动阶段的早期 panic。
    panic_guard::install();
    eprintln!("[Panic Guard] 已安装全局 panic 捕获钩子");

    // 启动诊断（精简版）：WebView2 缓存目录选择依赖 exe 所在目录，且受进程完整性级别
    // 影响；一旦异常会表现为「进程存活但窗口空白」，故保留一行关键上下文便于排查。
    let dir_hash = single_instance::get_app_dir_hash();
    let pipe_name = format!(r"\\.\pipe\harness_mini_{}", dir_hash);
    eprintln!(
        "[Startup] exe = {:?} | dir_hash = {dir_hash} | 继承的 WEBVIEW2_USER_DATA_FOLDER = {:?}",
        std::env::current_exe(),
        std::env::var("WEBVIEW2_USER_DATA_FOLDER")
    );

    // 1. 同目录单实例拦截：若已有实例正在运行，唤醒对方窗口并退出当前进程
    if single_instance::try_wakeup_existing_instance(&pipe_name) {
        std::process::exit(0);
    }

    // 2. 多目录实例隔离：为当前目录实例分配专属 WebView2 缓存目录，防止多开时白屏崩溃。
    //    目录选择改为「实测可写性 + 逐级回退」：受限环境（如进程完整性级别被降级）
    //    无法写 %LOCALAPPDATA% 时自动退到 exe 同级目录，避免 WebView2 静默失败导致空白窗口。
    let webview_dir = single_instance::setup_webview_isolation(&dir_hash);
    eprintln!("[Startup] WebView2 用户数据目录（实际生效）= {}", webview_dir.display());

    let pipe_name_for_listener = pipe_name.clone();
    let dir_hash_for_tray = dir_hash.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            // 3. 启动同目录单实例命名管道监听
            single_instance::start_pipe_listener(app.handle().clone(), pipe_name_for_listener);

            use tauri::{
                menu::{Menu, MenuItem},
                tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
            };
            let handle = app.handle();
            let legacy_dir = app.path().app_data_dir().ok();
            let custom_dir = paths::read_pointer(handle);
            let default_dir = paths::default_data_dir()
                .unwrap_or_else(|| std::env::temp_dir().join("harness_mini_data"));
            let (data_dir, master_key, db, pending, unwritable_path) =
                resolve_and_open(legacy_dir.as_deref(), custom_dir.as_deref(), &default_dir)?;
            // 启动诊断（精简版）：数据目录解析结果，仅在异常（内存库/不可写）时额外提示。
            eprintln!(
                "[Startup] 生效 data_dir = {:?} | 内存库 = {pending} | 不可写路径 = {:?}",
                data_dir, unwritable_path
            );
            // 存储模式随库启动加载（默认 hybrid）
            let storage_mode = store::core::get_storage_mode(&db);
            let (event_bus, _) = tokio::sync::broadcast::channel(2048);
            let state = AppState {
                db: Mutex::new(db),
                handles: Mutex::new(HashMap::new()),
                approvals: Mutex::new(HashMap::new()),
                compactions: Mutex::new(HashMap::new()),
                auto_step_ext_count: Mutex::new(HashMap::new()),
                running_commands: Mutex::new(HashMap::new()),
                command_jobs: std::sync::Arc::new(crate::tools::command_job::JobRegistry::new()),
                app: OnceLock::new(),
                data_dir: Mutex::new(data_dir.clone()),
                data_pending: AtomicBool::new(pending),
                default_data_dir: default_dir,
                unwritable_path,
                is_custom_dir: AtomicBool::new(custom_dir.is_some()),
                master_key: Mutex::new(master_key),
                snapshot: snapshot::SnapshotStore::new(),
                event_bus,
                file_viewer_init_tab: Mutex::new(None),
                session_pool: crate::session_bundle::SessionPool::new(),
                message_session_cache: Mutex::new(HashMap::new()),
                log_writer: Mutex::new(match data_dir.as_deref() {
                    Some(d) => store::logs::LogWriter::new(store::logs::logs_root(d)),
                    None => store::logs::LogWriter::disabled(),
                }),
                storage_mode: std::sync::atomic::AtomicU8::new(storage_mode),
                active_session: Mutex::new(None),
            };
            app.manage(state);
            let handle = app.handle().clone();
            let _ = app.state::<AppState>().app.set(handle);

            // 绑定 panic 日志落盘目录：此时才解析出真正生效的数据目录
            // （含自定义目录/不可写回退场景），据此把 crash.log 写到正确位置。
            {
                let st = app.state::<AppState>();
                let log_dir = st.default_data_dir.clone();
                let resolved = st.data_dir.lock().clone().unwrap_or(log_dir);
                crate::panic_guard::set_log_dir(&resolved);
                // 浏览器诊断日志同源落盘，便于排查「浏览器一直启动中」这类跨层静默失败
                crate::browser::diag::set_log_dir(&resolved);
                // 浏览器调试日志（Browser Journal）：独立 JSONL 落盘，默认关闭
                if let Err(e) = crate::browser::journal::init(&resolved) {
                    crate::browser::diag::log("journal.init", format!("初始化失败: {e}"));
                }
                crate::browser::diag::log(
                    "app.start",
                    format!("启动完成，数据目录={}", resolved.display()),
                );
            }

            // 自动无损分库迁移：若 Catalog 库中仍残留存量消息表数据，自动在启动时迁移至 sessions/{id}/session.db
            if let Some(ref d) = data_dir {
                let db_path = d.join("harness_mini.db");
                let state_ref = app.state::<AppState>();
                let should_migrate = {
                    let db = state_ref.db.lock();
                    let has_legacy_msgs: bool = db
                        .query_row("SELECT 1 FROM messages LIMIT 1", [], |_| Ok(true))
                        .unwrap_or(false);
                    has_legacy_msgs
                };
                if should_migrate {
                    let db = state_ref.db.lock();
                    if let Ok(report) = crate::session_bundle::migrate_all_sessions(&db, &db_path, d) {
                        eprintln!(
                            "[Startup Migration] 完成分库自动迁移: 总计 {} 会话，成功 {}，跳过 {}，错误数 {}",
                            report.total_sessions, report.migrated_sessions, report.skipped_sessions, report.errors.len()
                        );
                    }
                }
            }

            // 启动期清理异常退出残留（正常路径已有会话删除联动）。
            // 缓存层无长期保真义务：桌面截图按会话分目录，异常退出（崩溃/强杀）时会话删除联动
            // 不会执行，只能靠这里兜底；同时回收历史上直接落在共享目录里的散文件。
            // 配额语义是「每目录」，故 desktop 侧给 200（会话语义），browser legacy 目录给 10。
            tauri::async_runtime::spawn_blocking(|| {
                let _ = crate::paths::sweep_tmp_recursive(
                    &crate::paths::screenshot_dir("desktop"),
                    200,
                    24,
                );
                let _ = crate::paths::sweep_tmp_recursive(
                    &crate::paths::screenshot_dir("browser"),
                    10,
                    24,
                );
            });

            // 初始化并加载启用的 MCP Servers
            let mcp_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = mcp_app_handle.state::<AppState>();
                let servers = {
                    let db = state.db.lock();
                    store::list_mcp_servers(&db).unwrap_or_default()
                };
                mcp::global_mcp_manager().reload_from_db(servers).await;
            });

            // 启动本地守护服务（HTTP/WebSocket 网关，供多端连接与离线保活恢复）
            let app_handle = app.handle().clone();
            let data_dir_saved = data_dir.clone();
            tauri::async_runtime::spawn(async move {
                let (port_tx, port_rx) = tokio::sync::oneshot::channel();
                let srv_handle = app_handle.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = server::start_server(srv_handle, port_tx).await;
                });
                if let Ok(port) = port_rx.await {
                    if let Some(ref d) = data_dir_saved {
                        let _ = server::save_daemon_info(d, &server::DaemonInfo {
                            pid: std::process::id(),
                            port,
                            token: uuid::Uuid::new_v4().to_string(),
                            data_dir: d.to_string_lossy().to_string(),
                            started_at: chrono::Local::now().to_rfc3339(),
                        });
                    }
                }
            });

            // 后台惰性 CAS 垃圾回收（启动 10 秒后执行一次，清理超过 24 小时未引用的孤儿 Blob）
            let gc_data_dir = data_dir.clone();
            let app_handle_for_gc = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
                if let Some(data_dir) = gc_data_dir {
                    let active_hashes = {
                        let state = app_handle_for_gc.state::<AppState>();
                        let conn = state.db.lock();
                        store::collect_active_snapshot_hashes(&conn).unwrap_or_default()
                    };
                    let _ = snapshot_gc::gc_orphan_blobs(&data_dir, &active_hashes, std::time::Duration::from_secs(24 * 3600)).await;
                }
            });

            // 日志库 TTL 清理：启动 30 秒后执行一次，此后每 24 小时一次。
            // 清理在日志写线程内串行执行（避免与写线程在 Windows 上争抢文件句柄）；
            // 保留月数可经 settings 表 `logs.retention_months` 覆盖，默认 6。
            let ttl_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    let retention: u32 = {
                        let st = ttl_handle.state::<AppState>();
                        let db = st.db.lock();
                        db.query_row(
                            "SELECT value FROM settings WHERE key = 'logs.retention_months'",
                            [],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(6)
                    };
                    {
                        let st = ttl_handle.state::<AppState>();
                        st.log_writer.lock().request_cleanup(retention);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
                }
            });

            // 启动对账（步骤13 · 2026-12-04 治理）：以 session.db 为事实源修正 core.sessions
            // 结构性元数据（msg_count / tool_event_count / last_preview / last_message_at / bundle_bytes）。
            //
            // 关键改造（原实现会卡死 UI）：
            // - 原实现在遍历全部会话（实测 383 个分库/23.9s）期间**一直持有 `st.db` 与 `st.data_dir`**，
            //   而 `with_session_db` 首句即 `data_dir.lock()`、绝大多数 IPC 都要 `db.lock()`，
            //   导致打开会话时整个数据层阻塞 → 界面完全卡死，锁释放后内容一次性涌出。
            // - 现改为「无锁计算 + 短锁批量提交」：`compute_session_metadata_fix` 只读打开分库，
            //   `apply_session_metadata_fixes` 才短暂持锁落地。
            // - 启动阶段**不再全量扫描**，只定向修复「上次异常退出」的会话（预计个位数）；
            //   全量兜底降级为手动/空闲触发。
            let rec_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                let st = rec_handle.state::<AppState>();
                let t_start = std::time::Instant::now();
                // 只在极短时间内持有锁：取数据目录 + 待修会话 ID 列表，随后立刻释放。
                // 候选口径 =「上次运行没有干净收尾」的会话：双库两阶段提交一旦在
                // running/pending 中途崩溃，或以 interrupted/failed 收尾，catalog 的
                // msg_count / tool_event_count 就可能落后于 session.db 的真值。
                // 正常 done 的会话不参与（其增量维护已成功提交），因此候选通常是个位数。
                let t_query = std::time::Instant::now();
                let (data_dir_opt, stale_ids) = {
                    let data_dir = st.data_dir.lock().clone();
                    let db = st.db.lock();
                    let ids: Vec<String> = db
                        .prepare(
                            "SELECT id FROM sessions
                             WHERE last_run_status IN ('running', 'pending', 'interrupted', 'failed')
                                OR (last_run_status IS NULL AND last_message_at IS NOT NULL)",
                        )
                        .and_then(|mut stmt| {
                            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                            Ok(rows.filter_map(|r| r.ok()).collect::<Vec<String>>())
                        })
                        .unwrap_or_default();
                    (data_dir, ids)
                };
                // 含 data_dir.lock() + db.lock() 的等待时间
                let query_ms = t_query.elapsed().as_millis();

                let Some(data_dir) = data_dir_opt else { return };
                if stale_ids.is_empty() {
                    eprintln!("[Core] 启动对账: 无异常退出会话需修复（候选查询 {} ms）", query_ms);
                    // 即使无元数据需修复，也要补做崩溃未读对账与角标初始化
                    reconcile_crash_unread(&rec_handle, &data_dir);
                    return;
                }

                // 提交阶段内部再拆一层：等 db.lock() 的时间 vs 真正 UPDATE 的时间。
                // 累计值用原子量跨闭包回传（Fn 不可变捕获，故用 Cell 之外的原子）。
                let lock_wait_ms = std::sync::atomic::AtomicU64::new(0);
                let apply_ms = std::sync::atomic::AtomicU64::new(0);
                let lock_wait_ref = &lock_wait_ms;
                let apply_ref = &apply_ms;

                // 无锁计算 + 每批 20 个短锁提交；批间让出调度权，绝不长时间独占 DB
                let (ok, skip, timing) = store::core::reconcile_sessions_batch(
                    &data_dir,
                    &stale_ids,
                    20,
                    |fixes| {
                        let t_lock = std::time::Instant::now();
                        let db = st.db.lock();
                        let waited = t_lock.elapsed().as_millis() as u64;
                        let t_apply = std::time::Instant::now();
                        let r = store::core::apply_session_metadata_fixes(&db, fixes);
                        let applied = t_apply.elapsed().as_millis() as u64;
                        lock_wait_ref.fetch_add(waited, std::sync::atomic::Ordering::Relaxed);
                        apply_ref.fetch_add(applied, std::sync::atomic::Ordering::Relaxed);
                        r
                    },
                );
                eprintln!(
                    "[Core] 启动对账完成（定向异常退出修复）: {} 已核对, {} 跳过 | 候选 {} 个 | \
                     候选查询 {} ms / 分库计算 {} ms / 提交 {} ms（其中等锁 {} ms + UPDATE {} ms）/ 总计 {} ms",
                    ok,
                    skip,
                    stale_ids.len(),
                    query_ms,
                    timing.calc_ms,
                    timing.commit_ms,
                    lock_wait_ms.load(std::sync::atomic::Ordering::Relaxed),
                    apply_ms.load(std::sync::atomic::Ordering::Relaxed),
                    t_start.elapsed().as_millis()
                );
                // 元数据对账结束后补做崩溃未读对账（复用同一异步时机，不新起定时器）
                reconcile_crash_unread(&rec_handle, &data_dir);
            });

            // 启动 60s 后做一次静默 WAL 回收（2026-12-04 新增）。
            // 时机刻意排在首屏渲染与启动对账之后：checkpoint 会做一次页回写，越晚越不容易撞上用户交互。
            // 只 truncate WAL，不 VACUUM（后者代价极高，仅在用户手动触发 optimize_database 时执行）。
            //
            // ⚠️ 锁纪律：catalog 的 checkpoint 在短锁内完成；**会话分库的 checkpoint 不持 st.db**，
            // 否则等于重演刚修掉的那个「持锁扫 382 个分库」的卡死 bug。
            // 实测本机 session WAL 合计 245MB，回收收益显著。
            let ckpt_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let st = ckpt_handle.state::<AppState>();
                let t_all = std::time::Instant::now();
                let data_dir = st.data_dir.lock().clone();
                let t_catalog = std::time::Instant::now();
                {
                    let db = st.db.lock();
                    store::checkpoint_connection(&db);
                }
                let catalog_ms = t_catalog.elapsed().as_millis();
                // 分库回收：独立连接、不持 st.db；只做 WAL > 4MB 的库，最多占用 3 秒预算。
                // 收益最高的几个大库先截断，剩余留给下次启动，绝不长时间抢占 IO。
                if let Some(dir) = data_dir.as_deref() {
                    let t_sess = std::time::Instant::now();
                    let (ok, skip) = store::checkpoint_session_dbs(
                        dir,
                        4 * 1024 * 1024,
                        std::time::Duration::from_secs(3),
                    );
                    eprintln!(
                        "[Core] 启动 WAL 回收完成: 分库 {} 已截断, {} 跳过 | \
                         catalog {} ms / 分库 {} ms / 总计 {} ms",
                        ok,
                        skip,
                        catalog_ms,
                        t_sess.elapsed().as_millis(),
                        t_all.elapsed().as_millis()
                    );
                } else {
                    eprintln!("[Core] 启动 WAL 回收完成: 仅 catalog {} ms", catalog_ms);
                }
            });

            // 系统托盘：左键点击显示主窗口，右键弹出菜单（显示主窗口 / 退出）
            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&show_item, &quit_item])?;
            let tray_id = format!("main-tray-{}", dir_hash_for_tray);
            // 把实际托盘 ID 登记到 tray_badge 模块，供角标刷新时精确定位托盘图标
            let _ = tray_badge::TRAY_ID.set(tray_id.clone());
            TrayIconBuilder::with_id(tray_id)
                .icon(app.default_window_icon().expect("missing app icon").clone())
                .tooltip("harness_mini")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // 启动自检（精简版）：WebView2 环境创建失败时进程不会 panic，只是没有渲染进程、
            // 窗口内容为空；配合 transparent 配置肉眼完全不可见。此处在主窗口应已就绪的时间点
            // 探明一次可见性，异常时留下可定位的痕迹。
            {
                let probe_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    match probe_handle.get_webview_window("main") {
                        Some(w) => {
                            if !w.is_visible().unwrap_or(false) {
                                eprintln!(
                                    "[Startup][WARN] 5s 后主窗口仍不可见：检查上方 WebView2 用户数据目录是否可写（低完整性级别进程无法写 %LOCALAPPDATA%）"
                                );
                            }
                        }
                        None => {
                            eprintln!("[Startup][WARN] 5s 后仍取不到名为 main 的窗口（窗口创建失败）")
                        }
                    }
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 点击窗口关闭：默认隐藏到托盘继续运行，从托盘菜单“退出”才真正退出
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::set_settings,
            commands::list_tools,
            commands::test_provider,
            commands::list_provider_models,
            commands::test_jev,
            commands::evaluate_plan,
            commands::test_proxy_connection,
            commands::list_projects,
            commands::create_project,
            commands::remove_project,
            commands::set_project_pinned,
            commands::set_project_constraints,
            commands::set_project_plan_mode,
            commands::list_project_links,
            commands::add_project_link,
            commands::update_project_link,
            commands::delete_project_link,
            commands::list_sessions,
            commands::get_session,
            commands::list_archived,
            commands::rename_session,
            commands::delete_session,
            commands::archive_session,
            commands::unarchive_session,
            commands::set_session_mode,
            commands::set_session_context_limit,
            commands::set_session_max_steps,
            commands::set_session_workspace,
            commands::set_session_project,
            commands::get_messages,
            commands::get_session_turns,
            commands::create_session,
            commands::fork_session_at_message,
            commands::send_message,
            commands::save_attachment,
            commands::list_queued,
            commands::guide_message,
            commands::delete_queued_message,
            commands::stop_run,
            commands::retry_turn,
            commands::mark_session_read,
            commands::set_active_session,
            commands::continue_turn,
            commands::diagnose_session,
            commands::list_subagents,
            commands::list_collaborators,
            commands::list_subprocesses,
            commands::list_child_sessions,
            commands::create_collaborator,
            commands::update_collaborator,
            commands::set_session_models,
            commands::set_session_reasoning_effort,
            commands::set_collaborator_auto_report,
            commands::list_agent_sops,
            commands::report_collaborator_increment,
            commands::spawn_subagent,
            commands::stop_subagent,
            commands::restart_subagent,
            commands::restart_all_subagents,
            commands::delete_subagent,
            commands::report_subagent_to_parent,
            commands::kill_command,
            commands::list_running_sessions,
            commands::edit_and_resend,
            commands::respond_approval,
            commands::respond_compaction,
            commands::list_sidebar_pending,
            commands::pause_compaction,
            commands::acknowledge_settled,
            commands::trigger_compaction,
            commands::get_context_viewport,
            commands::respond_intent_intervention,
            commands::run_direct_decision,
            commands::list_session_compactions,
            commands::list_session_rules,
            commands::delete_session_rule,
            commands::get_session_todos,
            commands::alloc_temp_code,
            commands::get_temp_info,
            commands::list_temp_changes,
            commands::get_temp_change_diff,
            commands::merge_temp_space,
            commands::clear_temp_space,
            commands::open_dir,
            commands::inspect_path,
            commands::get_data_status,
            commands::set_data_dir,
            commands::reset_data_dir,
            commands::get_storage_mode,
            commands::set_storage_mode,
            commands::optimize_database,
            commands::get_database_stats,
            commands::exit_app,
            commands::list_growths,
            commands::update_growth_status,
            commands::update_growth_rule,
            commands::delete_growth,
            commands::trigger_growth_reflection,
            commands::list_project_skills,
            commands::save_project_skill,
            commands::delete_project_skill,
            commands::get_project_sop,
            commands::set_project_sop,
            commands::run_workspace_sop,
            commands::get_token_stats,
            commands::get_session_active_state,
            commands::read_file_base64,
            commands::get_current_board,
            commands::get_active_plan,
            commands::list_workspace_plans,
            commands::backfill_plan_sources,
            commands::switch_plan,
            commands::open_file_viewer,
            commands::get_file_viewer_init_tab,
            commands::open_browser_panel,
            commands::close_browser_panel,
            // ── 虚拟桌面调试面板（8 个工具 + 5 个前端命令 + 开关窗口）──
            commands::open_desktop_panel,
            commands::close_desktop_panel,
            // ── 设计器面板（独立弹窗 + 多 Tab + 只刷新激活 Tab）──
            commands::open_design_panel,
            commands::close_design_panel,
            commands::design_list_artifacts,
            commands::design_read_artifact,
            commands::design_init_skeleton,
            commands::desktop_probe,
            commands::desktop_list_sessions,
            // 元素快照：与 screenshot 是两条独立链路（关掉画面也要能看元素树）
            commands::desktop_snapshot,
            commands::desktop_screenshot,
            commands::desktop_click,
            commands::desktop_type,
            commands::desktop_key,
            commands::read_text_file,
            commands::save_text_file,
            commands::get_file_diff,
            commands::get_plan_detail,
            commands::open_in_external_editor,
            commands::update_plan_step_status,
            commands::get_file_outline,
            commands::revert_file_hunk,
            commands::start_long_task,
            commands::pause_long_task,
            commands::resume_long_task,
            commands::cancel_long_task,
            commands::complete_long_task,
            commands::get_active_task,
            commands::list_task_checkpoints,
            commands::rollback_to_checkpoint,
            commands::update_task_subtasks,
            commands::revert_to_message,
            commands::reapply_from_message,
            commands::purge_withdrawn_messages,
            commands::revert_message_turn,
            commands::reapply_message_turn,
            commands::revert_tool_event,
            commands::reapply_tool_event,
            commands::revert_turn_file,
            commands::reapply_turn_file,
            commands::get_turn_diff,
            commands::query_tool_logs,
            commands::get_llm_request_trace,
            commands::list_mcp_servers,
            commands::save_mcp_server,
            commands::delete_mcp_server,
            commands::test_mcp_server,
            commands::reload_mcp_servers,
            commands::get_browser_debug_state,
            commands::browser_navigate_url,
            commands::browser_user_interact,
            commands::browser_capture_screenshot,
            commands::close_browser_session,
            commands::browser_user_wheel,
            commands::browser_scroll_viewport,
            commands::browser_reload_page,
            commands::browser_open_devtools_window,
            commands::browser_journal_set_enabled,
            commands::browser_journal_query,
            commands::browser_journal_event,
            commands::browser_journal_text,
            commands::browser_journal_clear,
            commands::browser_journal_export,
            commands::browser_journal_stats,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
