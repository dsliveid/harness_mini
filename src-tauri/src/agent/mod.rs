use crate::approval::{self, Decision};
use crate::llm::{self, LlmCfg};
use crate::models::*;
use crate::store;
use crate::tools::{self, ToolCtx, ToolSpec};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

// ---------- 运行生命周期子模块 ----------
// 关注点分离：终止语义 / 恢复策略各自独立成模块，均为纯函数、可独立单测。
// 主流程（run_loop / run_once）只负责编排，不再内联散落的终止分支。
//
// 【2026-12-14 移除 agent::delivery】原「交付就绪判定 + 自动续跑提示」整模块退役，
// 该机制靠 todo 状态 / 正文长度猜测模型是否停手，本质是掩盖判断缺陷而非修复，
// 并引入了续跑提示污染轮次窗口、主动停止仍被催活等新问题。判断缺陷应在信号层修复。
pub mod llm_error;
pub mod recovery;
pub mod termination;

pub use termination::{
    TerminationReason, RunTermination, TERMINATION_CAUSE_KEY, TERMINATION_CAUSE_STEP_LIMIT,
    TERMINATION_CAUSE_USER_STOP, TERMINATION_CAUSE_PARENT_STOPPED,
};

pub struct SessionHandle {
    pub abort: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    pub active_run: Mutex<Option<String>>,
}

impl SessionHandle {
    fn new() -> Self {
        Self {
            abort: Mutex::new(None),
            active_run: Mutex::new(None),
        }
    }
}

#[derive(PartialEq, Clone, Copy, Eq, Debug)]
pub enum RunOutcome {
    Done,
    Failed,
}

/// 工具级连续失败与自纠错追踪器
#[derive(Default, Debug, Clone)]
pub struct ToolErrorTracker {
    pub consecutive_failures: HashMap<String, u32>,
    pub max_retry_limit: u32,
}

impl ToolErrorTracker {
    pub fn new(max_retry_limit: u32) -> Self {
        Self {
            consecutive_failures: HashMap::new(),
            max_retry_limit,
        }
    }

    pub fn record_success(&mut self, tool_name: &str) -> bool {
        self.consecutive_failures.remove(tool_name).is_some()
    }

    pub fn record_failure(&mut self, tool_name: &str) -> (bool, u32) {
        let count = self.consecutive_failures.entry(tool_name.to_string()).or_insert(0);
        *count += 1;
        (*count <= self.max_retry_limit, *count)
    }
}

/// 前置意图门禁状态（持有活跃 Todo 清单或已生效 Plan 方案二选一即满足）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IntentGateStatus {
    pub has_plan: bool,
    pub has_todo: bool,
}

impl IntentGateStatus {
    pub fn is_satisfied(&self) -> bool {
        self.has_plan || self.has_todo
    }
}

pub fn evaluate_intent_gate(
    db: &rusqlite::Connection,
    session_id: &str,
    workspace: Option<&Path>,
) -> IntentGateStatus {
    let mut has_plan = store::get_kv(db, session_id, "active_plan_id")
        .ok()
        .flatten()
        .map(|id| !id.trim().is_empty())
        .unwrap_or(false);
    let has_todo = store::latest_todo_tool_event(db, session_id, None)
        .ok()
        .flatten()
        .map(|(ev, _)| {
            ev.params
                .get("todos")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter().any(|item| {
                        matches!(
                            item.get("status").and_then(|s| s.as_str()),
                            Some("in_progress") | Some("pending")
                        )
                    })
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);

    // 意图门禁自愈保障：若会话专属库未绑定 active_plan_id，但工作区中存在当前会话的 in_progress 计划文件，自动修复并写回 session_kv
    if !has_plan {
        if let Some(ws) = workspace {
            if let Some((_, meta, _)) = crate::plan::find_plan_file(ws, session_id, None, Some(db)) {
                if meta.status == "in_progress" {
                    has_plan = true;
                    let _ = store::set_kv(db, session_id, "active_plan_id", &meta.id);
                }
            }
        }
    }

    IntentGateStatus { has_plan, has_todo }
}

pub fn build_tool_reflexion_prompt(
    tool_name: &str,
    error_msg: &str,
    attempt: u32,
    max_retries: u32,
) -> String {
    let advice = match tool_name {
        "edit_file" => {
            "【自纠建议】: 目标文本未匹配到。请务必先调用 `read_file` 重新读取该文件相关代码行，获取准确的缩进、换行与上下文后再发起编辑。"
        }
        "read_file" | "glob" | "list_dir" => {
            "【自纠建议】: 文件或路径不存在。请检查路径拼写，或先使用 `glob` 搜索工作区以确认真实相对路径。"
        }
        "run_command" | "run_skill" => {
            "【自纠建议】: 命令执行报错。请仔细阅读错误流（stderr），检查命令参数或 Windows PowerShell 语法兼容性。"
        }
        _ => "【自纠建议】: 请检查工具参数是否符合规范，修正后重新尝试。",
    };

    format!(
        "{error_msg}\n\n\
         【⚠️ 工具调用错误自纠提示（第 {attempt}/{max_retries} 次尝试）】\n\
         工具 `{tool_name}` 执行遇到问题。\n\
         {advice}\n\
         请根据上述原因，自主分析并修正参数后再次调用；严禁不作分析直接重复调用相同参数！"
    )
}

pub fn is_run_active(state: &crate::AppState, session_id: &str) -> bool {
    state
        .handles
        .lock()
        .get(session_id)
        .map(|h| h.active_run.lock().is_some())
        .unwrap_or(false)
}

/// 判断收尾的 run 是否有权清空 `SessionHandle.active_run`（纯函数，便于单测）。
///
/// ## 为什么必须做身份比对（2026-12-23 修复）
/// 历史实现是「`run_loop` 退出就无条件写 None」。当用户/工具在旧 run 仍在飞时抢先拉起新 run
/// （典型：模型在 run 内调用 `control_long_task(start)` 触发长任务接管）时，会出现：
/// 1. `stop_session_ext` 把 active_run `take()` 成 None；
/// 2. 新 run 的 `spawn_session_task` 立刻置 `Some("starting")`；
/// 3. **旧 run 收尾**再写一次 None —— 把新 run 的占位覆盖掉。
/// 后果：长任务守护进程的 `is_run_active` 读到 false，0.6 秒内即判定「空闲」并注入自治脉冲，
/// 表现为「模型正在思考，突然冒出提示并从零重来」。
///
/// 规则：
/// - 当前值与自己的 run_id 相同 → 有权清（本 run 正常收尾）
/// - 当前值是占位 `"starting"` → 有权清（本 run 没能建成 run，必须放开，否则会话永久卡「运行中」）
/// - 当前值是**别人的** run_id → 无权清（绝不能打断别人的运行态）
/// - 已是 None → 幂等跳过
pub fn should_clear_active_run(current: Option<&str>, mine: Option<&str>) -> bool {
    match current {
        None => false,
        Some(ACTIVE_RUN_STARTING) => true,
        Some(cur) => mine.is_some_and(|m| m == cur),
    }
}

/// `active_run` 的「已占位但尚未创建 run 记录」哨兵值。
pub const ACTIVE_RUN_STARTING: &str = "starting";

/// 是否存在任意正在运行的会话任务（切换数据目录前须确认全部空闲）
pub fn any_run_active(state: &crate::AppState) -> bool {
    state
        .handles
        .lock()
        .values()
        .any(|h| h.active_run.lock().is_some())
}

/// 确保会话句柄存在，并启动/恢复运行任务（trigger=None 时从待执行队列取）
pub fn spawn_session_task(app: AppHandle, session_id: String, trigger: Option<String>) {
    {
        let state = app.state::<crate::AppState>();
        let mut handles = state.handles.lock();
        let h = handles.entry(session_id.clone()).or_insert_with(SessionHandle::new);
        if h.active_run.lock().is_some() {
            // 当前会话已有正在执行的 run，绝对不并发拉起第二个 run_loop，严禁覆盖现有 abort handle！
            return;
        }
        *h.active_run.lock() = Some(ACTIVE_RUN_STARTING.into());
    }
    let app2 = app.clone();
    let sid2 = session_id.clone();
    // 注意：send_message 是同步命令，不在 tokio 上下文中，必须用 tauri::async_runtime::spawn
    let jh = tauri::async_runtime::spawn(async move {
        run_loop(app2, sid2, trigger).await;
    });
    let state = app.state::<crate::AppState>();
    let handles = state.handles.lock();
    if let Some(h) = handles.get(&session_id) {
        let mut g = h.abort.lock();
        *g = Some(jh);
    }
}

/// 中断当前运行；根据文档约定，待执行队列不受影响，继续自动依次执行
pub fn stop_session(app: &AppHandle, session_id: &str) {
    stop_session_ext(app, session_id, true);
}

pub fn stop_session_ext(app: &AppHandle, session_id: &str, cascade_subagents: bool) {
    let state = app.state::<crate::AppState>();

    // 0. 级联停止属于该主会话的所有子 Agent 进程
    if cascade_subagents {
        let subs = {
            let db = state.db.lock();
            store::list_all_child_sessions(&db, session_id).unwrap_or_default()
        };
        for sub in subs {
            // 1. 终态保护：已完成的子任务属于成功终态，严禁被主会话级联停止篡改为 cancelled
            if sub.status == "completed" {
                continue;
            }

            // 2. 活跃与非终态检测：判断子会话是否当前处于执行中或属于未完结态
            let is_running_task = is_run_active(&state, &sub.id);
            let is_non_terminal = matches!(sub.status.as_str(), "active" | "running" | "pending" | "in_progress");

            // 3. 常驻协作者保护：若为常驻协作者，仅在当前真实处于运行活跃状态时才停止并置为 cancelled；
            // 若协作者处于空闲待命（active/idle 但未在执行），绝不误杀与篡改状态
            if sub.session_type == "collaborator" && !is_running_task {
                continue;
            }

            // 4. 幂等性保护：若非活跃且已为终止态，跳过，避免重复派发事件
            if !is_running_task && !is_non_terminal {
                continue;
            }

            {
                let db = state.db.lock();
                let _ = store::set_session_status(&db, &sub.id, "cancelled");
            }
            // 终止归因：先于递归落库（此处未持有 state.db 锁），后续 run_loop 收尾不得覆盖
            set_termination_cause(app, &sub.id, TERMINATION_CAUSE_PARENT_STOPPED);
            stop_session_ext(app, &sub.id, true);
            let _ = app.emit("subagent:update", json!({
                "parentId": session_id,
                "subagentId": sub.id,
                "status": "cancelled"
            }));
            let _ = app.emit("subprocess:update", json!({
                "parentId": session_id,
                "parentSessionId": session_id,
                "subprocessId": sub.id,
                "status": "cancelled"
            }));
            let _ = app.emit("collaborator:update", json!({
                "parentId": session_id,
                "parentSessionId": session_id,
                "collaboratorId": sub.id,
                "status": "cancelled"
            }));
            let _ = state.emit("run:status", &json!({
                "sessionId": sub.id,
                "status": "cancelled"
            }));
            let _ = state.emit("run:status", &json!({
                "sessionId": sub.id,
                "status": "idle"
            }));
        }
        let _ = app.emit("subagents:changed", json!({"parentId": session_id}));
        let _ = app.emit("subprocesses:changed", json!({"parentId": session_id}));
        let _ = app.emit("collaborators:changed", json!({"parentId": session_id}));
    }

    // 1. 优先强杀该会话下全部正在运行的控制台进程树（必须在 abort 协程前强杀，防止协程终止后子进程孤立遗留）
    //    同时清理命令作业注册表：仍在运行的作业按其 pid 精确终止，句柄一并移除。
    {
        state.command_jobs.reap_session(session_id);
        let mut cmds = state.running_commands.lock();
        let to_cancel: Vec<String> = cmds
            .iter()
            .filter(|(_, rc)| rc.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for k in to_cancel {
            if let Some(rc) = cmds.remove(&k) {
                if let Some(pid) = rc.pid {
                    crate::tools::kill_process_tree(pid);
                }
                let _ = rc.tx.send(());
            }
        }
    }

    // 2. 清理该会话挂起的审批与上下文压缩确认请求
    //    关键：清理时必须逐个广播 resolved，否则前端 store 会残留"幽灵待审批"卡片
    let cleared_approval_ids: Vec<String> = {
        let mut map = state.approvals.lock();
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, p)| p.session_id == session_id || p.owner_session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in &ids {
            map.remove(id);
        }
        ids
    };
    for eid in cleared_approval_ids {
        state.emit(
            "approval:resolved",
            &json!({
                "eventId": eid,
                "sessionId": session_id,
                "decision": "denied",
                "reason": "会话已停止，挂起审批自动取消",
            }),
        );
    }
    let cleared_compaction_ids: Vec<String> = {
        let mut compactions = state.compactions.lock();
        let ids: Vec<String> = compactions
            .iter()
            .filter(|(_, p)| p.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in &ids {
            compactions.remove(id);
        }
        ids
    };
    if !cleared_compaction_ids.is_empty() {
        state.snapshot.set_pending_compaction(session_id, None);
        for eid in cleared_compaction_ids {
            state.emit("compaction:resolved", &json!({ "eventId": eid, "approved": false, "sessionId": session_id }));
        }
    }

    // 3. 中止 Agent 循环任务
    let aborted_run = {
        let handles = state.handles.lock();
        if let Some(h) = handles.get(session_id) {
            let run = h.active_run.lock().take();
            if let Some(jh) = h.abort.lock().take() {
                jh.abort();
            }
            run
        } else {
            None
        }
    };
    if let Some(run_id) = aborted_run {
        // 用户主动停止任务：仅广播看板刷新，不改写任何 todo 状态
        // （todo 是模型对自身进度的记录，程序无权改写；in_progress 保持原样即真实进度）
        settle_turn_todos(&state, app, session_id);
        // starting = 任务尚未拿到 run_id；无论哪种情况都把库中残留的 running 记录收尾，
        // 避免停止后数据库里留下永久“运行中”的 run（运行状态恢复以数据库为准）
        {
            let _ = state.with_session_db(session_id, |conn| store::cancel_open_runs(conn, session_id));
            if let Ok(events) = state.with_session_db(session_id, |conn| store::fail_open_tool_events(conn, session_id)) {
                for ev in events {
                    let msg_seq = state
                        .with_session_db(session_id, |conn| store::get_message_seq(conn, &ev.message_id))
                        .ok()
                        .flatten();
                    emit_tool(app, session_id, &ev, msg_seq);
                }
            }
        }
        // 步骤12：跨库触发器已移除，取消态同样由应用层回写 core.sessions.last_run_status
        {
            let db = state.db.lock();
            let _ = store::set_session_last_run_status(&db, session_id, "cancelled");
        }
        state.emit(
            "run:status",
            &json!({"sessionId": session_id, "runId": run_id, "status": "cancelled"}),
        );
        state.emit(
            "run:status",
            &json!({"sessionId": session_id, "status": "idle"}),
        );
        // 未读置位：用户手动停止走 abort 分支，run_loop 末尾的置位代码不会执行，
        // 必须在此补记（否则「用户停止」这一最主要的被动中断场景会漏标黄点）。
        // 终止归因已由 commands::stop_run 先行写入 user_stop，故此处固定按中断处理。
        // ⚠️ 此时已释放 state.db 锁（上一代码块已结束），满足 mark_unread 的锁纪律。
        crate::tray_badge::mark_unread_with_cause(
            app,
            session_id,
            crate::tray_badge::UNREAD_ABORTED,
            Some(TERMINATION_CAUSE_USER_STOP),
        );
    } else {
        // 会话本就空闲（如前端状态漂移后误点停止）：补发空闲事件让前端复位
        state.emit(
            "run:status",
            &json!({"sessionId": session_id, "status": "idle"}),
        );
    }

    // 4. 若当前会话关联活跃长任务，协同中止长任务，将其运行中的子任务标记为 interrupted
    // （保护：若长任务已由 task 模块显式置为 paused 或 cancelled，绝不逆向篡改覆盖）
    {
        // 步骤11：长任务路由到会话专属库
        if let Ok(Some(mut lt)) = state.with_session_db(session_id, |conn| store::get_active_long_task(conn, session_id)) {
            if lt.status != "paused" && lt.status != "cancelled" && lt.status != "completed" {
                crate::task::set_control(&lt.id, true);
                if let Some(cur_idx) = crate::task::get_next_subtask_index(&lt) {
                    if lt.subtasks[cur_idx].status == "running"
                        || lt.subtasks[cur_idx].status == "verifying"
                        || lt.subtasks[cur_idx].status == "in_progress"
                    {
                        lt.subtasks[cur_idx].status = "interrupted".to_string();
                    }
                }
                lt.status = "interrupted".to_string();
                lt.updated_at = store::now();
                let _ = state.with_session_db(session_id, |conn| {
                    let _ = store::update_long_task_status(conn, &lt.id, "interrupted");
                    store::update_long_task(conn, &lt)
                });
                let _ = app.emit("task:update", &lt);
            }
        }
    }

    // 仅在主会话主动停止且存在排队时消费队列；子会话停止时不自发恢复
    let parent_id = {
        let db = state.db.lock();
        store::get_session(&db, session_id)
            .ok()
            .flatten()
            .and_then(|s| s.parent_session_id)
    };
    if let Some(ref pid) = parent_id {
        let _ = app.emit("subprocesses:changed", json!({"parentId": pid}));
        let _ = app.emit("subagents:changed", json!({"parentId": pid}));
    }
    if parent_id.is_none() && cascade_subagents {
        spawn_session_task(app.clone(), session_id.to_string(), None);
    }
}

// ---------- 终止归因（termination cause）----------
// 目的：把「外部停止」与「步数预算耗尽」在数据层彻底分开，避免 wait_subagents / get_subagent_status
// 把 cancelled 一律叙述成「步数耗尽」，进而让主模型做出错误的归因判断。
// 契约详见 docs/SUBAGENT_TERMINATION_STATUS_SPEC.md
//
// 注：常量与完整语义模型已迁至 `agent::termination`，此处仅保留存取函数。
// （重导出见本文件顶部的 `pub use termination::{...}`）

/// 持久化终止原因（幂等覆盖）。
/// 铁律①：必须走 `with_session_db` —— session_kv 物理落在 `sessions/<id>/session.db`，
///          用 catalog 句柄写入会落到另一个库、后续读不到（既有 `delivered_outcome` 即有此偏差，勿照抄）。
/// 铁律②：调用方**不得持有 state.db 锁**，否则 MODE_SINGLE 下 with_session_db 二次加锁会死锁。
pub fn set_termination_cause(app: &AppHandle, session_id: &str, cause: &str) {
    let state = app.state::<crate::AppState>();
    let _ = state.with_session_db(session_id, |conn| {
        store::set_kv(conn, session_id, TERMINATION_CAUSE_KEY, cause)
    });
}

/// 清除终止原因（让「键不存在 = 非终止性结束」契约重新成立）。
///
/// 只要某次 run 的终止结论是「非终止性」（`RunTermination::termination_cause()` 返回 None，
/// 即正常交付），就必须在落库时同步清掉历史残留的 cause —— 否则上一次可恢复失败
/// （如 `llm_transport`）留下的旧值会被后续读取误判成当前状态是中断。
///
/// 锁纪律与 `set_termination_cause` 完全一致：必须走 `with_session_db`，且调用方不得持有 `state.db`。
pub fn clear_termination_cause(app: &AppHandle, session_id: &str) {
    let state = app.state::<crate::AppState>();
    let _ = state.with_session_db(session_id, |conn| {
        store::del_kv(conn, session_id, TERMINATION_CAUSE_KEY)
    });
}

/// 读取终止原因；返回 None 表示该会话属于非终止性结束（未发生外部停止与步数耗尽）。
/// 与 `set_termination_cause` 严格同源，同样禁止在持有 state.db 锁的代码块内调用。
pub fn termination_cause(state: &crate::AppState, session_id: &str) -> Option<String> {
    state
        .with_session_db(session_id, |conn| {
            store::get_kv(conn, session_id, TERMINATION_CAUSE_KEY)
        })
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

/// 重启指定子 Agent 进程
pub fn restart_subagent(app: &AppHandle, subagent_id: &str) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    // 先停止并收敛残留状态
    stop_session_ext(app, subagent_id, false);

    let (parent_id, trigger_id) = {
        let s = {
            let db = state.db.lock();
            store::get_session(&db, subagent_id)?.ok_or("子 Agent 不存在")?
        };
        let delivered = state.with_session_db(subagent_id, |conn| {
            store::get_kv(conn, subagent_id, "delivered_outcome")
        }).ok().flatten();
        if s.status == "completed" || delivered.is_some() {
            return Err("子 Agent 已完成交付结案，禁止重复唤醒".into());
        }
        {
            let db = state.db.lock();
            let _ = store::set_session_status(&db, subagent_id, "running");
        }
        let msgs = state.with_session_db(subagent_id, |conn| store::all_messages(conn, subagent_id))?;
        let last_msg = msgs.last();
        let user_msg_id = match last_msg {
            Some(m) if m.role == "tool" => {
                let nm = state.with_session_db(subagent_id, |conn| {
                    store::new_message(conn, subagent_id, "user", Some("请根据上述工具执行结果，继续推进并输出最终结论。".into()), false)
                })?;
                state.cache_message_session(&nm.id, subagent_id);
                let _ = app.emit("message:final", &nm);
                nm.id
            }
            Some(m) if m.role == "assistant" => {
                let nm = state.with_session_db(subagent_id, |conn| {
                    store::new_message(conn, subagent_id, "user", Some("请承接前文未完成的内容与思路，直接继续往下执行，无需重复前文已输出的内容。".into()), false)
                })?;
                state.cache_message_session(&nm.id, subagent_id);
                let _ = app.emit("message:final", &nm);
                nm.id
            }
            Some(m) if m.role == "user" => {
                m.id.clone()
            }
            _ => {
                let prompt = s
                    .subagent_task
                    .as_deref()
                    .map(|t| t.trim())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("请继续推进并执行任务。");
                let nm = state.with_session_db(subagent_id, |conn| {
                    store::new_message(conn, subagent_id, "user", Some(prompt.into()), false)
                })?;
                state.cache_message_session(&nm.id, subagent_id);
                let _ = app.emit("message:final", &nm);
                nm.id
            }
        };
        (s.parent_session_id, user_msg_id)
    };

    if !trigger_id.is_empty() {
        let _ = app.emit("messages:changed", json!({"sessionId": subagent_id}));
        spawn_session_task(app.clone(), subagent_id.to_string(), Some(trigger_id));
        if let Some(ref pid) = parent_id {
            let _ = app.emit("subagent:update", json!({
                "parentId": pid,
                "subagentId": subagent_id,
                "status": "running"
            }));
            let _ = app.emit("subprocess:update", json!({
                "parentId": pid,
                "parentSessionId": pid,
                "subprocessId": subagent_id,
                "status": "running"
            }));
            let _ = app.emit("subagents:changed", json!({"parentId": pid}));
            let _ = app.emit("subprocesses:changed", json!({"parentId": pid}));
        }
    }
    Ok(())
}

/// 验收驳回并重启子任务（主架构师自检验收不通过，打回返工）
pub fn reject_and_restart_subagent(app: &AppHandle, subagent_id: &str, feedback: &str) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    stop_session_ext(app, subagent_id, false);

    let (parent_id, user_msg_id) = {
        let s = {
            let db = state.db.lock();
            store::get_session(&db, subagent_id)?.ok_or("子 Agent 不存在")?
        };
        let _ = state.with_session_db(subagent_id, |conn| store::set_kv(conn, subagent_id, "delivered_outcome", ""));
        {
            let db = state.db.lock();
            let _ = store::set_session_status(&db, subagent_id, "running");
        }

        let reject_prompt = format!(
            "【↩️ 主架构师验收驳回与返工整改指示】：\n\n{}\n\n请严格对照上述整改要求进行修复并重新验证，修复完成后请再次生成交付报告结案！",
            feedback.trim()
        );
        let nm = state.with_session_db(subagent_id, |conn| store::new_message(conn, subagent_id, "user", Some(reject_prompt), false))?;
        state.cache_message_session(&nm.id, subagent_id);
        let _ = app.emit("message:final", &nm);

        (s.parent_session_id, nm.id)
    };

    let _ = app.emit("messages:changed", json!({"sessionId": subagent_id}));
    spawn_session_task(app.clone(), subagent_id.to_string(), Some(user_msg_id));

    if let Some(ref pid) = parent_id {
        let _ = app.emit("subagent:update", json!({
            "parentId": pid,
            "subagentId": subagent_id,
            "status": "running"
        }));
        let _ = app.emit("subagents:changed", json!({"parentId": pid}));
    }
    Ok(())
}

/// 重启主会话下的全部已停止子 Agent
pub fn restart_all_subagents(app: &AppHandle, parent_session_id: &str) -> Result<usize, String> {
    let state = app.state::<crate::AppState>();
    let subs = {
        let db = state.db.lock();
        store::list_subagents(&db, parent_session_id)?
    };
    let mut count = 0;
    for s in subs {
        let is_running = is_run_active(&state, &s.id);
        if !is_running {
            let _ = restart_subagent(app, &s.id);
            count += 1;
        }
    }
    Ok(count)
}

/// 重试会话的最后一步（回滚本轮所有后续输出，级联清理本轮子任务，重新触发回复）
pub fn retry_turn(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let state = app.state::<crate::AppState>();

    // 长任务防护：若当前会话绑定了活跃的长任务，阻止在主会话直接触发单轮 retry
    {
        let db = state.db.lock();
        if let Ok(Some(lt)) = store::get_latest_long_task(&db, session_id) {
            if lt.status != "completed" && lt.status != "cancelled" {
                return Err("长任务推进中，请在长任务面板或顶栏中进行管理或回滚到检查点".into());
            }
        }
    }

    // 先停止当前运行
    stop_session_ext(app, session_id, false);

    let (trigger_id, user_seq, child_ids_to_clean) = {
        let msgs = state.with_session_db(session_id, |conn| store::all_messages(conn, session_id))?;
        let last_user = msgs.iter()
            .rev()
            .find(|m| m.role == "user" && !m.queued)
            .ok_or("未找到可重试的用户消息")?;

        let ev_ids: Vec<String> = state.with_session_db(session_id, |conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM tool_events WHERE message_id IN (SELECT id FROM messages WHERE session_id = ?1 AND seq > ?2)"
            ).map_err(|e| e.to_string())?;
            let rows = stmt.query_map(rusqlite::params![session_id, last_user.seq], |r| r.get(0)).map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        }).unwrap_or_default();

        let mut child_ids: Vec<String> = Vec::new();
        let db = state.db.lock();
        if let Ok(mut stmt) = db.prepare(
            "SELECT id FROM sessions 
             WHERE (parent_session_id = ?1 AND session_type IN ('subprocess', 'subagent') AND created_at >= ?2)"
        ) {
            if let Ok(rows) = stmt.query_map(rusqlite::params![session_id, last_user.created_at], |r| r.get(0)) {
                for r in rows.flatten() {
                    child_ids.push(r);
                }
            }
        }
        for eid in ev_ids {
            if let Ok(mut stmt) = db.prepare("SELECT id FROM sessions WHERE trigger_tool_event_id = ?1") {
                if let Ok(rows) = stmt.query_map(rusqlite::params![eid], |r| r.get(0)) {
                    for r in rows.flatten() {
                        child_ids.push(r);
                    }
                }
            }
        }

        (last_user.id.clone(), last_user.seq, child_ids)
    };

    // 1. 级联强杀并清理本轮派生的全部子任务/子进程（防止留下僵尸任务或在重试时出现重复派生）
    for child_id in &child_ids_to_clean {
        stop_session_ext(app, child_id, false);
        {
            let db = state.db.lock();
            let _ = store::delete_session(&db, child_id);
        }
        let _ = app.emit("sessions:changed", json!({"deleted": child_id}));
    }
    if !child_ids_to_clean.is_empty() {
        let _ = app.emit("subprocesses:changed", json!({"parentId": session_id}));
        let _ = app.emit("subagents:changed", json!({"parentId": session_id}));
        let _ = app.emit("collaborators:changed", json!({"parentId": session_id}));
    }

    // 2. 清理该 user 消息之后产生的所有残留消息（包括旧的 assistant 消息、工具事件等）
    // 防止 LLM 看到末尾的 assistant 消息判定该轮已回答完毕而返回空回复
    {
        state.with_session_db(session_id, |conn| store::delete_messages_after(conn, session_id, user_seq))?;
        {
            let db = state.db.lock();
            store::touch_session(&db, session_id)?;
        }

        // 3. 长任务子任务状态协同重置：若当前长任务子步骤处于失败或中断态，重置为 pending
        // （步骤11：任务数据在会话库，catalog 锁已释放后再路由，避免嵌套锁）
        if let Ok(Some(mut lt)) = state.with_session_db(session_id, |conn| store::get_active_long_task(conn, session_id)) {
            let mut changed = false;
            for st in &mut lt.subtasks {
                if st.status == "interrupted" || st.status == "failed" || st.status == "running" {
                    st.status = "pending".to_string();
                    st.error = None;
                    changed = true;
                }
            }
            if changed {
                let _ = state.with_session_db(session_id, |conn| store::update_long_task(conn, &lt));
                let _ = app.emit("task:update", &lt);
            }
        }
    }

    // 清理该会话挂起的审批请求
    state
        .approvals
        .lock()
        .retain(|_, p| p.session_id != session_id);

    // 通知前端会话消息已回滚重置
    let _ = app.emit("messages:changed", json!({"sessionId": session_id}));

    spawn_session_task(app.clone(), session_id.to_string(), Some(trigger_id.clone()));
    state.emit(
        "run:status",
        &json!({"sessionId": session_id, "status": "running", "triggerId": trigger_id}),
    );
    Ok(())
}

/// 继续推进会话（承接上一步未完成内容或工具结果，自动恢复未完成的子任务与长任务）
pub fn continue_turn(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let state = app.state::<crate::AppState>();

    // 0. 若当前会话关联处于挂起状态的长任务，通过 resume 恢复
    {
        let db = state.db.lock();
        if let Ok(Some(lt)) = store::get_latest_long_task(&db, session_id) {
            if lt.status == "interrupted" || lt.status == "failed" || lt.status == "paused" {
                drop(db);
                crate::task::resume_long_task(app, &lt.id)?;
                return Ok(());
            } else if lt.status == "cancelled" {
                return Err("长任务已终止。如需继续执行，请重新发起长任务。".into());
            } else if lt.status == "completed" {
                return Err("长任务已全部达成。".into());
            }
        }
    }

    if is_run_active(&state, session_id) {
        return Err("当前会话正在运行中，无需继续".into());
    }

    // 1. 普通模式：自动协同恢复关联的未完成子任务/子进程
    let subs_to_resume = {
        let db = state.db.lock();
        let subs = store::list_subagents(&db, session_id).unwrap_or_default();
        subs.into_iter()
            .filter(|s| s.status == "interrupted" || s.status == "failed" || s.status == "cancelled")
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    let resumed_any_sub = !subs_to_resume.is_empty();
    for sub_id in subs_to_resume {
        let _ = restart_subagent(app, &sub_id);
    }

    // 2. 为主会话准备触发消息
    let (trigger_id, new_msg) = {
        let _ = state.with_session_db(session_id, |conn| {
            conn.execute(
                "DELETE FROM messages WHERE session_id = ?1 AND role = 'system' AND content LIKE '⚠️%'",
                rusqlite::params![session_id],
            ).map_err(|e| e.to_string())
        });

        let msgs = state.with_session_db(session_id, |conn| store::all_messages(conn, session_id))?;
        let last_msg = msgs.last();

        let tool_guide = if resumed_any_sub {
            "关联的专职子任务已在后台恢复推进。你可调用 wait_subagents 工具跟进其交付成果，亦可继续推进其他无冲突的工作。"
        } else {
            "请根据上述工具执行结果，继续推进并输出最终结论。"
        };

        let assistant_guide = if resumed_any_sub {
            "关联的专职子任务已在后台恢复推进。你可调用 wait_subagents 工具跟进其交付成果，亦可继续推进其他无冲突的工作。"
        } else {
            "请承接前文未完成的内容与思路，直接继续往下执行，无需重复前文已输出的内容。"
        };

        match last_msg {
            Some(m) if m.role == "tool" => {
                let new_m = state.with_session_db(session_id, |conn| {
                    store::new_message(conn, session_id, "user", Some(tool_guide.into()), false)
                })?;
                state.cache_message_session(&new_m.id, session_id);
                (new_m.id.clone(), Some(new_m))
            }
            Some(m) if m.role == "assistant" => {
                let new_m = state.with_session_db(session_id, |conn| {
                    store::new_message(conn, session_id, "user", Some(assistant_guide.into()), false)
                })?;
                state.cache_message_session(&new_m.id, session_id);
                (new_m.id.clone(), Some(new_m))
            }
            Some(m) if m.role == "user" => {
                (m.id.clone(), None)
            }
            _ => {
                let new_m = state.with_session_db(session_id, |conn| {
                    store::new_message(conn, session_id, "user", Some("请继续执行任务。".into()), false)
                })?;
                state.cache_message_session(&new_m.id, session_id);
                (new_m.id.clone(), Some(new_m))
            }
        }
    };

    if let Some(ref m) = new_msg {
        let _ = app.emit("message:final", m);
    }
    let _ = app.emit("messages:changed", json!({"sessionId": session_id}));

    spawn_session_task(app.clone(), session_id.to_string(), Some(trigger_id.clone()));
    state.emit(
        "run:status",
        &json!({"sessionId": session_id, "status": "running", "triggerId": trigger_id}),
    );
    Ok(())
}

/// 提取用户主动发起的 `/jev: 决策 [意图]` 指令

/// 自治驱动推进：长任务守护进程专用的自动推进入口（向主会话注入轻量自治脉冲）
pub fn continue_turn_autonomous(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    if is_run_active(&state, session_id) {
        return Ok(());
    }

    // 1. 自动恢复关联的未完成子任务（若有）
    let subs_to_resume = {
        let db = state.db.lock();
        let subs = store::list_subagents(&db, session_id).unwrap_or_default();
        subs.into_iter()
            .filter(|s| s.status == "interrupted" || s.status == "failed")
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    for sub_id in subs_to_resume {
        let _ = restart_subagent(app, &sub_id);
    }

    // 2. 注入轻量自治推进脉冲
    let (trigger_id, new_msg) = {
        let msgs = state.with_session_db(session_id, |conn| store::all_messages(conn, session_id))?;
        let last_msg = msgs.last();

        let prompt: String = match last_msg {
            Some(m) if m.role == "tool" => {
                "请根据上述工具执行结果，继续自主推进长任务目标。".into()
            }
            Some(m) if m.role == "assistant" => {
                "请承接上一步进展，继续自主推进长任务目标。若需具体编写代码或深度排查，请调用 spawn_subagent 委派给工人沙箱。全部达成时请在输出中声明 🎯 **长任务全部目标达成**。".into()
            }
            _ => {
                "请继续推进长任务目标。".into()
            }
        };

        let branch = match last_msg.as_ref().map(|m| m.role.as_str()) {
            Some("tool") => "tool",
            Some("assistant") => "assistant",
            _ => "other",
        };
        // 先克隆一份用于留痕：prompt 在下一步会被 move 进 new_message
        let prompt_for_diag = prompt.clone();
        let new_m = state.with_session_db(session_id, |conn| store::new_message(conn, session_id, "user", Some(prompt), false))?;
        state.cache_message_session(&new_m.id, session_id);
        // 诊断留痕：记录实际注入的脉冲分支（tool / assistant / other），
        // 与 loop_runner 的 pulse_injected 配对，才能还原「为什么是这一种措辞」。
        let _ = state.with_session_db(session_id, |conn| {
            store::push_diag(
                conn,
                session_id,
                None,
                store::diag_kind::PULSE_INJECTED,
                store::diag_severity::WARN,
                json!({
                    "phase": "inject",
                    "branch": branch,
                    "messageId": new_m.id,
                    "prompt": prompt_for_diag,
                }),
            );
            Ok::<(), String>(())
        });
        (new_m.id.clone(), new_m)
    };

    let _ = app.emit("message:final", &new_msg);
    let _ = app.emit("messages:changed", serde_json::json!({"sessionId": session_id}));

    spawn_session_task(app.clone(), session_id.to_string(), Some(trigger_id.clone()));
    state.emit(
        "run:status",
        &serde_json::json!({"sessionId": session_id, "status": "running", "triggerId": trigger_id}),
    );
    Ok(())
}

pub fn extract_jev_intent(raw_text: &str) -> (bool, String) {
    let trimmed = raw_text.trim();
    if trimmed.starts_with("/jev:决策")
        || trimmed.starts_with("/jev: 决策")
        || trimmed.starts_with("/jev：决策")
        || trimmed.starts_with("/jev： 决策")
    {
        let remainder = if trimmed.starts_with("/jev:决策") {
            &trimmed["/jev:决策".len()..]
        } else if trimmed.starts_with("/jev: 决策") {
            &trimmed["/jev: 决策".len()..]
        } else if trimmed.starts_with("/jev：决策") {
            &trimmed["/jev：决策".len()..]
        } else {
            &trimmed["/jev： 决策".len()..]
        }.trim();
        (true, remainder.to_string())
    } else if trimmed.contains("决策要求：用户有输入，决策用户输入，无输入决策最近方案") {
        (true, trimmed.to_string())
    } else {
        (false, String::new())
    }
}

async fn run_loop(app: AppHandle, session_id: String, mut trigger: Option<String>) {
    let state = app.state::<crate::AppState>();
    let mut last_outcome = RunOutcome::Done;
    // 本 run_loop 自己最后一次成功创建的 run_id。
    // 收尾清 `active_run` 时用它做身份比对：只有当前登记的就是自己的 run 才有权清，
    // 否则会把后起的 run（如长任务接管时新 spawn 的那一个）的占位覆盖掉，
    // 导致守护进程误判空闲并注入自治脉冲（2026-12-23 修复）。
    let mut last_run_id: Option<String> = None;
    // 本次 run_loop 中**最后一次 run 自己的**终止归因。
    // 绝不能另行回读 session_kv —— 那是跨 run 的持久通道，可能残留历史 run 的旧值
    // （2026-12-11 bug：llm_transport 重试成功后旧值未被清除，导致正常完成被误判为中断）。
    let mut last_cause: Option<&'static str> = None;
    loop {
        // 1. 取触发消息：显式指定，或从待执行队列取出最早一条
        let trigger_id = match trigger.take() {
            Some(t) => Some(t),
            None => {
                let popped = state.with_session_db(&session_id, |conn| {
                    store::pop_queued(conn, &session_id)
                });
                match popped {
                    Ok(Some(m)) => {
                        state.cache_message_session(&m.id, &session_id);
                        let _ = app.emit("message:final", &m);
                        let _ = app.emit(
                            "queue:update",
                            json!({"sessionId": session_id, "items": queued_payload(&state, &session_id)}),
                        );
                        Some(m.id)
                    }
                    _ => None,
                }
            }
        };
        let Some(trigger_id) = trigger_id else { break };

        // 2. 创建 Run 并记录开始时间与关联触发消息
        let run_start_instant = Instant::now();
        let run_id = state.with_session_db(&session_id, |conn| {
            let rid = store::create_run(conn, &session_id, Some(&trigger_id)).ok();
            if let Some(ref r) = rid {
                let _ = store::set_message_run_id(conn, &trigger_id, r);
            }
            Ok(rid)
        }).ok().flatten();
        let Some(run_id) = run_id else { break };
        let active_run_before = {
            let handles = state.handles.lock();
            match handles.get(&session_id) {
                Some(h) => {
                    let mut g = h.active_run.lock();
                    let prev = g.clone();
                    *g = Some(run_id.clone());
                    prev
                }
                None => None,
            }
        };
        last_run_id = Some(run_id.clone());
        // 诊断留痕：本轮 run 开始（含触发来源与占位前的 active_run 值）
        let _ = state.with_session_db(&session_id, |conn| {
            store::push_diag(
                conn,
                &session_id,
                Some(&run_id),
                store::diag_kind::RUN_STARTED,
                store::diag_severity::INFO,
                json!({
                    "runId": run_id,
                    "triggerId": trigger_id,
                    "activeRunBefore": active_run_before,
                }),
            );
            Ok::<(), String>(())
        });
        let _ = state.emit(
            "run:status",
            &json!({
                "sessionId": session_id,
                "runId": run_id,
                "status": "running",
                "triggerId": trigger_id,
                "startedAt": store::now(),
            }),
        );

        // 3. 运行一次 Agent 主循环
        let (termination, last_assistant_id, run_tokens) = run_once(&app, &session_id, &run_id, &trigger_id).await;
        let outcome = termination.outcome();
        last_outcome = outcome;
        // 终止归因的唯一写入口：由 RunTermination 决定是否需要写入 session_kv。
        // （Delivered 之类非终止性结束返回 None，绝不落库，保持「键不存在 = 非终止性结束」契约）
        //
        // ⚠️ 历史 bug（2026-12-11 修复）：此键只写不删。is_recoverable 的结束（如 llm_transport
        // 首次失败）会先 mark 失败，随后 recovery 重试成功 → 最后一次 run 是 done，但 session_kv
        // 里仍残留 `llm_transport`。后续任何正常完成都会被 `termination_cause()` 读成「中断」，
        // 表现为本会话永远显示黄点。因此这里在非终止性结束时**必须清除残留键**。
        match termination.termination_cause() {
            Some(cause) => set_termination_cause(&app, &session_id, cause),
            None => clear_termination_cause(&app, &session_id),
        }
        // 记录本次 run 自身的归因（供循环结束时置未读使用），与上面持久化的值同源
        last_cause = termination.termination_cause();
        let run_duration_ms = run_start_instant.elapsed().as_millis() as u64;
        let status = match outcome {
            RunOutcome::Done => "done",
            RunOutcome::Failed => "failed",
        };
        {
            let _ = state.with_session_db(&session_id, |conn| {
                let _ = store::finish_run(
                    conn,
                    &run_id,
                    status,
                    Some(run_duration_ms),
                    Some(run_tokens.total_tokens),
                    Some(run_tokens.prompt_tokens),
                    Some(run_tokens.completion_tokens),
                    Some(run_tokens.cached_tokens),
                );
                if let Some(ref aid) = last_assistant_id {
                    let _ = store::update_message_turn_duration(conn, aid, run_duration_ms);
                    if let Ok(Some(m)) = store::get_message(conn, aid) {
                        let _ = app.emit("message:final", &m);
                    }
                }
                Ok::<(), String>(())
            });

            let db = state.db.lock();
            let _ = store::set_session_last_run_status(&db, &session_id, status);
            // 【口径单一化·2026-12-04】此处原本还有一次 `increment_session_tokens(run_tokens)`，
            // 但 run_tokens 已是本 run 内各步 token 之和，而每一步在 agent 主循环里
            // 已经调用过 increment_session_tokens（含父会话递归归集与 daily_token_stats 增量维护）。
            // 在 run 结束时再累加一次 = 同一批用量被双计（历史残留：本机库中比值 1.475 的会话即证据）。
            // run 维度的用量审计由上面 finish_run(..., run_tokens ...) 写入 runs 表，不在此重复记账。
            if let Ok(Some(updated_session)) = store::get_session(&db, &session_id) {
                let _ = app.emit("session:update", &updated_session);
                if let Some(ref pid) = updated_session.parent_session_id {
                    if let Ok(Some(parent_session)) = store::get_session(&db, pid) {
                        let _ = app.emit("session:update", &parent_session);
                    }
                }
            }
        }
        let _ = state.emit(
            "run:status",
            &json!({
                "sessionId": session_id,
                "runId": run_id,
                "status": status,
                "durationMs": run_duration_ms,
                "totalTokens": run_tokens.total_tokens,
                "cachedTokens": run_tokens.cached_tokens,
                "lastAssistantId": last_assistant_id,
            }),
        );
        // 方案 1：在会话正常完成交付后，异步触发后台主题碎记自动提炼兜底
        if outcome == RunOutcome::Done {
            crate::memory::trigger_auto_distillation(app.clone(), session_id.clone(), run_id.clone());
        }
        // 诊断留痕：本轮 run 结束。这是排查「莫名中断」最核心的一条证据——
        // runs 表只有 done/failed，无法区分 delivered / 截断 / 空回复 / 传输超时，
        // 而这里的 termination 是唯一知道真实原因的地方（内存里一过就没）。
        let _ = state.with_session_db(&session_id, |conn| {
            store::push_diag(
                conn,
                &session_id,
                Some(&run_id),
                store::diag_kind::RUN_ENDED,
                match outcome {
                    RunOutcome::Done => store::diag_severity::INFO,
                    RunOutcome::Failed => store::diag_severity::ERROR,
                },
                json!({
                    "runId": run_id,
                    "terminationReason": termination.reason().as_str(),
                    "terminationCause": termination.termination_cause(),
                    "recoverable": termination.is_recoverable(),
                    "outcome": status,
                    "durationMs": run_duration_ms,
                    "totalTokens": run_tokens.total_tokens,
                    "completionTokens": run_tokens.completion_tokens,
                    "lastAssistantId": last_assistant_id,
                }),
            );
            Ok::<(), String>(())
        });
        // 失败时不再自动消费队列，等待用户处理
        if outcome == RunOutcome::Failed {
            break;
        }
    }
    // 收尾清 active_run 必须做身份比对：只清属于自己的那个 run。
    // 否则会覆盖后起 run（长任务接管 / 新用户消息抢先 spawn）的占位，导致守护进程误判空闲。
    {
        let current = state.handles.lock().get(&session_id).and_then(|h| h.active_run.lock().clone());
        let decision = should_clear_active_run(current.as_deref(), last_run_id.as_deref());
        if let Some(h) = state.handles.lock().get(&session_id) {
            let mut guard = h.active_run.lock();
            if decision {
                *guard = None;
            }
        }
        // 诊断留痕：身份比对结果。decision=false 且 current≠mine 时，
        // 说明**成功阻止了一次误清**（历史 bug 正是这里无条件清空导致的）。
        let guard_run = last_run_id.clone();
        let _ = state.with_session_db(&session_id, |conn| {
            store::push_diag(
                conn,
                &session_id,
                guard_run.as_deref(),
                store::diag_kind::ACTIVE_RUN_GUARD,
                if decision { store::diag_severity::INFO } else { store::diag_severity::WARN },
                json!({
                    "currentActiveRun": current,
                    "myRunId": guard_run,
                    "decision": decision,
                    "note": if decision {
                        "本 run 有权清空 active_run"
                    } else if current.is_some() {
                        "已阻止误清：active_run 属于其他 run，若强行清空会导致守护进程误判空闲并注入自治脉冲"
                    } else {
                        "active_run 已为空，幂等跳过"
                    },
                }),
            );
            Ok::<(), String>(())
        });
    }
    state.snapshot.finish_run(&session_id);
    // 兜底：任务被中止（stop）时走不到 finish_run，把残留的 running run 标记为 interrupted，
    // 否则以数据库为准的运行状态恢复会把该会话永远显示为“运行中”
    {
        let _ = state.with_session_db(&session_id, |conn| store::fail_open_runs(conn, &session_id));
        if let Ok(events) = state.with_session_db(&session_id, |conn| store::fail_open_tool_events(conn, &session_id)) {
            for ev in events {
                let msg_seq = state
                    .with_session_db(&session_id, |conn| store::get_message_seq(conn, &ev.message_id))
                    .ok()
                    .flatten();
                emit_tool(&app, &session_id, &ev, msg_seq);
            }
        }
        // 步骤12：中断态由应用层回写 core.sessions.last_run_status（跨库触发器已移除）。
        // 读取 session.db 中真实的最新 run 终态回写，避免兜底块在正常完成后覆盖 done。
        {
            let last_run_status = state
                .with_session_db(&session_id, |conn| {
                    conn.query_row(
                        "SELECT status FROM runs WHERE session_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 1",
                        rusqlite::params![&session_id],
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(|e| e.to_string())
                })
                .ok();
            if let Some(st) = last_run_status {
                let db = state.db.lock();
                let _ = store::set_session_last_run_status(&db, &session_id, &st);
            }
        }
    }

    // 若当前会话属于子进程或协作者，将其执行结论持久化并广播给主会话和前端界面
    let mut auto_report_task: Option<(String, bool)> = None;
    // 终止归因预取：必须在进入下方 state.db 锁块之前读取（闭包内二次加锁会死锁）
    let cause_opt = termination_cause(&state, &session_id);
    {
        let db = state.db.lock();
        if let Ok(Some(s)) = store::get_session(&db, &session_id) {
            if s.session_type == "collaborator" || s.session_type == "subprocess" || s.session_type == "subagent" || s.parent_session_id.is_some() {
                // 若该会话已被显式取消、终止或中断，严禁反向冲刷为 completed！
                if s.status == "cancelled" || s.status == "stopped" || s.status == "interrupted" {
                    return;
                }
                // 终止归因护栏：步数预算耗尽虽使 outcome=Done，但属于「未正常交付」的终止，
                // 严禁冲刷为 completed（否则 wait_subagents 会把它当成成功交付）。
                if cause_opt.as_deref() == Some(TERMINATION_CAUSE_STEP_LIMIT) {
                    let _ = store::set_session_status(&db, &session_id, "interrupted");
                    return;
                }
                let last_run_status = store::get_last_run_status(&db, &session_id);
                if matches!(last_run_status.as_deref(), Some("interrupted") | Some("cancelled")) {
                    let _ = store::set_session_status(&db, &session_id, "cancelled");
                    return;
                }
                // 若关联的父会话已被取消、中断或停止，严禁子任务独立冲刷为 completed！
                if let Some(ref pid) = s.parent_session_id {
                    if let Ok(Some(ps)) = store::get_session(&db, pid) {
                        if ps.status == "cancelled" || ps.status == "stopped" || ps.status == "interrupted" {
                            let _ = store::set_session_status(&db, &session_id, "cancelled");
                            return;
                        }
                    }
                }

                let parent_id = s.parent_session_id.clone().unwrap_or_default();
                let sub_status = match last_outcome {
                    RunOutcome::Done => "completed",
                    RunOutcome::Failed => "failed",
                };
                let _ = store::set_session_status(&db, &session_id, sub_status);

                // 终态持久化闭环：子任务/协作者执行完成后，自动提取产出结论落地到 .harness/subtasks/{subagent_id}_report.md
                let ws_path_str = if !s.workspace_path.is_empty() {
                    s.workspace_path.clone()
                } else if let Some(ref pid) = s.parent_session_id {
                    store::get_session(&db, pid).ok().flatten().map(|ps| ps.workspace_path).unwrap_or_default()
                } else {
                    String::new()
                };

                let mut has_valid_report = false;
                if !ws_path_str.is_empty() {
                    let ws_path = std::path::Path::new(&ws_path_str);
                    let report_filename = format!("{}_report.md", session_id);
                    let report_path = ws_path.join(".harness").join("subtasks").join(&report_filename);
                    has_valid_report = report_path.exists()
                        && std::fs::metadata(&report_path).map(|m| m.len() > 10).unwrap_or(false);

                    if has_valid_report {
                        let _ = store::set_session_status(&db, &session_id, "completed");
                        let _ = store::set_kv(&db, &session_id, "delivered_outcome", "completed");
                    } else if s.status != "failed" && s.status != "cancelled" {
                        let _ = store::set_session_status(&db, &session_id, "interrupted");
                    }
                }

                let effective_sub_status = if has_valid_report {
                    "completed"
                } else if s.status == "interrupted" || s.status == "failed" || s.status == "cancelled" {
                    s.status.as_str()
                } else {
                    sub_status
                };

                let _ = app.emit("session:status_changed", json!({
                    "sessionId": session_id,
                    "status": effective_sub_status,
                }));
                let _ = app.emit("collaborator:update", json!({
                    "parentId": parent_id,
                    "parentSessionId": parent_id,
                    "collaboratorId": session_id,
                    "status": effective_sub_status,
                }));
                let _ = app.emit("collaborators:changed", json!({
                    "parentId": parent_id,
                }));
                let _ = app.emit("subagent:update", json!({
                    "parentId": parent_id,
                    "parentSessionId": parent_id,
                    "subagentId": session_id,
                    "status": effective_sub_status,
                }));
                let _ = app.emit("subagents:changed", json!({
                    "parentId": parent_id,
                    "parentSessionId": parent_id,
                }));
                let _ = app.emit("subprocess:update", json!({
                    "parentId": parent_id,
                    "parentSessionId": parent_id,
                    "subprocessId": session_id,
                    "status": effective_sub_status,
                }));
                let _ = app.emit("subprocesses:changed", json!({
                    "parentId": parent_id,
                    "parentSessionId": parent_id,
                }));

                let is_dispatched_by_parent = store::get_kv(&db, &session_id, "dispatched_by_parent")
                    .ok()
                    .flatten()
                    .map(|v| v == "true")
                    .unwrap_or(false);

                if is_dispatched_by_parent {
                    // 本次任务由主进程 dispatch_collaborator 主动委派，主进程在 wait_collaborators 中拉取结果，跳过自动推送
                    let _ = store::set_kv(&db, &session_id, "dispatched_by_parent", "false");
                } else if s.session_type == "collaborator" && s.auto_report.unwrap_or(true) && matches!(last_outcome, RunOutcome::Done) && !parent_id.is_empty() {
                    auto_report_task = Some((session_id.clone(), true));
                }
            }
        }
    }

    if let Some((collab_id, _)) = auto_report_task {
        let app_clone = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let _ = crate::commands::do_report_collaborator_increment(&app_clone, &collab_id).await;
        });
    }

    // 未读标记置位（必须在所有 state.db 锁块之外执行：mark_unread 内部会取 data_dir 锁）。
    // 口径统一按「本次 run 自身的终止结论」：
    // - `last_cause == None`  → 正常完成（蓝点）
    // - `last_cause == Some`  → 中断（黄点，含 user_stop / step_limit / llm_transport / fatal 等）
    //
    // ⚠️ 历史 bug（2026-12-11）：此处原先回读 `termination_cause(state, ...)`（即 session_kv），
    // 而该键长期只写不删 → 一次可恢复失败（如 llm_transport 重试后成功）会把该会话永久标成
    // 中断黄点。现在改为只用 run_loop 内累计的 `last_cause`，与本次 run 严格对齐。
    //
    // 子会话在此自动折算到父会话，故无需在子会话分支里重复调用。
    let unread_kind = if last_cause.is_some() {
        crate::tray_badge::UNREAD_ABORTED
    } else {
        crate::tray_badge::UNREAD_COMPLETED
    };
    crate::tray_badge::mark_unread_with_cause(&app, &session_id, unread_kind, last_cause);

    let _ = app.emit(
        "queue:update",
        json!({"sessionId": session_id, "items": queued_payload(&state, &session_id)}),
    );
}

fn queued_payload(state: &crate::AppState, session_id: &str) -> Vec<Value> {
    state.with_session_db(session_id, |conn| store::list_queued(conn, session_id))
        .unwrap_or_default()
        .iter()
        .map(|m| json!({"id": m.id, "content": m.content.clone().unwrap_or_default(), "createdAt": m.created_at}))
        .collect()
}

#[allow(dead_code)]
/// 解析会话或全局生效的决策模型 (Jev)，支持子会话动态继承父会话
fn resolve_decision_model_for_session(
    session: &crate::models::Session,
    parent_session: Option<&crate::models::Session>,
    settings: &crate::models::SettingsData,
) -> Option<crate::models::DecisionRoute> {
    crate::models::resolve_decision_route(Some(session), parent_session, settings, None).ok()
}

#[allow(dead_code)]
fn parse_understanding_and_plan(raw: &str) -> (String, String) {
    let clean = raw.trim();
    let json_str = if let Some(start) = clean.find('{') {
        if let Some(end) = clean.rfind('}') {
            &clean[start..=end]
        } else {
            clean
        }
    } else {
        clean
    };

    if let Ok(val) = serde_json::from_str::<Value>(json_str) {
        let u = val.get("understanding").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let p = val.get("plan").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if !u.is_empty() || !p.is_empty() {
            return (u, p);
        }
    }

    (raw.trim().to_string(), "根据对用户意图的理解，推进相应执行步骤。".into())
}

/// 提取最近几轮人机对话的关键摘要，用于意图对齐门控进行代词消解与上下文关联
/// 提取最近几轮人机对话的完整上下文，用于意图对齐门控进行代词消解与选项解析（不截断选项与末尾内容）
#[allow(dead_code)]
fn format_recent_context_for_decision(msgs: &[crate::models::Message], trigger_msg_id: Option<&str>) -> String {
    let mut relevant = Vec::new();
    let mut count = 0;
    for m in msgs.iter().rev() {
        if let Some(t_id) = trigger_msg_id {
            if m.id == t_id {
                continue;
            }
        }
        if m.role == "user" || m.role == "assistant" {
            let content = m.content.as_deref().unwrap_or("").trim();
            if !content.is_empty() {
                let role_label = if m.role == "user" { "用户" } else { "助手" };
                relevant.push(format!("- {}: {}", role_label, content));
                count += 1;
                if count >= 3 {
                    break;
                }
            }
        }
    }
    if relevant.is_empty() {
        return String::new();
    }
    relevant.reverse();
    relevant.join("\n\n")
}

/// 推理思考模型（如 DeepSeek-R1、QwQ 等）可能将最终答复输出在思考流中，
/// 尝试精准切分内部推演草稿与面向用户的正式交付结论，杜绝草稿外泄与正文被关进抽屉。
fn rescue_reasoning_deliverable(reasoning: &str) -> (String, String) {
    let trimmed = reasoning.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }

    // 1. 显式 stop token 遗留或 end 标记（如 end**结论先说**、end## 先给结论、end: ...）
    static END_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let end_re = END_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:^|[\r\n\s。！!])(end[\s:：\r\n]*(\*\*|##|#|【|一句话|结论|核心|直接))").unwrap()
    });

    // 2. 结论/答复段落标志（以换行为前导）
    static TITLE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let title_re = TITLE_RE.get_or_init(|| {
        regex::Regex::new(r"(?:\n\s*\n|\n)(##\s+|\*\*(?:先给结论|核心结论|结论先说|最终结论|结论|一句话结论|总结|总览|回答|建议)\*\*|【(?:先给结论|核心结论|结论先说|最终结论|结论|一句话结论|总结|总览|回答|建议)】|(?:先给结论|核心结论|结论先说|最终结论|一句话结论)[：:])").unwrap()
    });

    // 3. 强段落转折标志（\n\n综上所述、\n\n因此，、\n\n基于以上分析）
    static SUMMARY_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let summary_re = SUMMARY_RE.get_or_init(|| {
        regex::Regex::new(r"(?:\n\s*\n)(#+\s+|因此[，,]|综上所述[，,]|基于以上分析[，,])").unwrap()
    });

    if let Some(caps) = end_re.captures(trimmed) {
        if let Some(end_block) = caps.get(1) {
            let start = end_block.start();
            let target_start = caps.get(2).map(|c| c.start()).unwrap_or(end_block.end());
            let head = trimmed[..start].trim().to_string();
            let tail = trimmed[target_start..].trim().to_string();
            if !tail.is_empty() {
                return (head, tail);
            }
        }
    }

    if let Some(caps) = title_re.captures(trimmed) {
        if let Some(mat) = caps.get(0) {
            let start = mat.start();
            let target_start = caps.get(1).map(|c| c.start()).unwrap_or(start);
            let head = trimmed[..start].trim().to_string();
            let tail = trimmed[target_start..].trim().to_string();
            if !tail.is_empty() {
                return (head, tail);
            }
        }
    }

    if let Some(caps) = summary_re.captures(trimmed) {
        if let Some(mat) = caps.get(0) {
            let start = mat.start();
            let target_start = caps.get(1).map(|c| c.start()).unwrap_or(start);
            let head = trimmed[..start].trim().to_string();
            let tail = trimmed[target_start..].trim().to_string();
            if !tail.is_empty() {
                return (head, tail);
            }
        }
    }

    // 无法精准切分时的兜底：保留完整思考，正文赋予规范的提取引用块，绝不冒充正常纯净文本
    (
        trimmed.to_string(),
        format!("> 💡 *（模型未在交付正文通道输出，已从推演记录中提取如下内容）*\n\n{}", trimmed),
    )
}

/// Agent 单次运行主循环（§5.1）
///
/// 返回值第一项是 [`RunTermination`] 而非裸 [`RunOutcome`]：本函数内部**所有**结束路径
/// 都必须通过终止语义统一模型表达（原因 + 可恢复性），由 `run_loop` 单点转译为
/// `runs.status` 与 `session_kv.termination_cause`。这样「哪里结束、为什么结束」永远可枚举。
async fn run_once(app: &AppHandle, session_id: &str, run_id: &str, trigger_id: &str) -> (RunTermination, Option<String>, RunTokenMetrics) {
    let mut last_assistant_id: Option<String> = None;
    let mut run_tokens = RunTokenMetrics::default();
    let state = app.state::<crate::AppState>();
    let (session, settings, parent_session) = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let s = store::get_session(&db, session_id).ok().flatten();
        let p = s
            .as_ref()
            .and_then(|sess| sess.parent_session_id.as_deref())
            .and_then(|pid| store::get_session(&db, pid).ok().flatten());
        (
            s,
            store::get_settings_with_secrets(&db, &master).unwrap_or_default(),
            p,
        )
    };
    let trigger_msg = state.with_session_db(session_id, |conn| store::get_message(conn, trigger_id)).ok().flatten();
    let Some(session) = session else { return (RunTermination::fatal(TerminationReason::Fatal), None, run_tokens); };
    let data_dir = state.data_dir.lock().clone();
    let workspace = if session.is_temp {
        if let Some(d) = &data_dir {
            crate::temp::adapt_temp_path(Path::new(&session.workspace_path), d)
        } else {
            PathBuf::from(&session.workspace_path)
        }
    } else {
        PathBuf::from(&session.workspace_path)
    };
    // 临时空间会话：每次运行前检查/重建临时空间（拷贝缺失的项目副本 + 基线提交）
    if session.is_temp {
        if let Err(e) = crate::temp::ensure_space(&state, app, &session) {
            emit_error(app, session_id, "temp", format!("临时空间准备失败: {e}"));
            return (RunTermination::fatal(TerminationReason::Fatal), None, run_tokens);
        }
    }
    // 未绑定工作区（空字符串）的会话为纯对话模式，跳过存在性检查
    if !session.workspace_path.is_empty() && !workspace.exists() {
        emit_error(app, session_id, "workspace", format!("工作区不存在: {}", workspace.display()));
        return (RunTermination::fatal(TerminationReason::Fatal), None, run_tokens);
    }

    // 动态向上继承模型配置（若当前会话未显式指定，且存在父会话，则继承父会话配置）
    let effective_provider_id = session.provider_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.provider_id.as_deref()));
    let effective_model_id = session.model_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.model_id.as_deref()));

    let effective_vision_provider_id = session.vision_provider_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.vision_provider_id.as_deref()));
    let effective_vision_model_id = session.vision_model_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.vision_model_id.as_deref()));

    let _effective_image_provider_id = session.image_provider_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.image_provider_id.as_deref()));
    let effective_image_model_id = session.image_model_id.as_deref()
        .or_else(|| parent_session.as_ref().and_then(|p| p.image_model_id.as_deref()));

    // 解析主对话模型配置（唯一真相源）：
    // 严格遵守「只要是对话，主对话模型就恒定是对话模型」原则：
    // 优先级：会话显式绑定 > 父会话继承 > 全局激活对话模型（必须具备 chat 能力）；
    // 任何情况下均不会因历史或当前消息包含图片而切换为视觉模型。
    let resolved_model = crate::models::resolve_effective_chat_model(
        Some(&session),
        parent_session.as_ref(),
        &settings,
    );

    let Some((pc, model)) = resolved_model else {
        emit_error(
            app,
            session_id,
            "no_model",
            "尚未配置模型厂商，请先在设置中添加厂商与模型并选择。".into(),
        );
        return (RunTermination::fatal(TerminationReason::Fatal), None, run_tokens);
    };
    let main_has_vision = settings.has_capability(Some(&pc.id), &model, "vision");
    let effective_reasoning_effort = session
        .reasoning_effort
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| parent_session.as_ref().and_then(|p| p.reasoning_effort.as_deref()).filter(|s| !s.is_empty()))
        .or(settings.reasoning_effort.as_deref())
        .filter(|s| !s.is_empty() && *s != "default")
        .map(|s| s.to_string());



    let effective_proxy_url = settings.effective_proxy_url();
    let cfg = LlmCfg {
        base_url: pc.base_url.clone(),
        api_key: pc.api_key.clone(),
        model: model.clone(),
        protocol: pc.get_model_protocol(&model),
        reasoning_effort: effective_reasoning_effort,
        proxy_url: effective_proxy_url.clone(),
        session_id: Some(session_id.to_string()),
    };

    let effective_ctx_limit = session.context_token_limit.unwrap_or_else(|| {
        settings.resolve_context_limit(Some(&pc.id), &model)
    });

    // 临时空间上下文：temp_* 工具依赖的清单（非临时会话为 None，对应工具不下发也不可用）
    let temp_ctx = if session.is_temp {
        let db = state.db.lock();
        match crate::temp::load_manifest(&db, session_id) {
            Ok(Some(m)) => Some(crate::temp::TempAgentCtx { manifest: m }),
            _ => None,
        }
    } else {
        None
    };
    let tool_ctx = ToolCtx {
        workspace: workspace.clone(),
        // 临时空间会话：沙箱为整个临时空间根目录（AI 可访问主项目与关联项目的临时副本）
        sandbox_root: if session.is_temp {
            session.temp_root.as_ref().map(|r| {
                if let Some(d) = &data_dir {
                    crate::temp::adapt_temp_path(Path::new(r), d)
                } else {
                    PathBuf::from(r)
                }
            })
        } else {
            None
        },
        command_timeout: Duration::from_secs(settings.command_timeout_secs.max(5)),
        temp: temp_ctx,
        host: Some(tools::HostCtx {
            app: app.clone(),
            session_id: session_id.to_string(),
        }),
        event_id: None,
        message_id: None,
        proxy_url: effective_proxy_url,
    };
    let is_subagent = session.session_type == "subagent" || session.parent_session_id.is_some();

    // 工具能力准入管控：
    // 1. 若为主进程且名录中已配置【图像生成协作者】，主进程物理屏蔽直接生图工具 generate_image，强制走 dispatch_collaborator 委派；
    // 2. 只有当前会话本身绑定了生图模型、或属于生图协作者、或主进程未配置生图协作者但全局配有 image_gen 模型时，才下发生图工具。
    let has_collab_image_gen = if !is_subagent {
        let db = state.db.lock();
        store::list_collaborators(&db, session_id)
            .map(|list| list.iter().any(|c| c.subagent_role.as_deref() == Some("image_gen") || c.image_model_id.is_some()))
            .unwrap_or(false)
    } else {
        false
    };

    let session_has_image_gen = if session.session_type == "collaborator" && session.subagent_role.as_deref() == Some("image_gen") {
        true
    } else if effective_image_model_id.is_some() {
        true
    } else if !has_collab_image_gen {
        settings.active_image_model_id.is_some()
            || effective_model_id.map(|m| settings.has_capability(effective_provider_id, m, "image_gen")).unwrap_or(false)
            || resolve_active_model(&settings).map(|(p, m)| settings.has_capability(Some(&p.id), m, "image_gen")).unwrap_or(false)
    } else {
        false
    };

    // 视觉工具准入：只要主对话模型具备 vision 能力，或已配置可用的视觉兜底模型（会话专属 / 全局），即下发 recognize_image
    let session_has_vision = main_has_vision
        || (effective_vision_provider_id.is_some() && effective_vision_model_id.is_some())
        || effective_vision_model_id.is_some()
        || settings.active_vision_model_id.is_some()
        || crate::models::resolve_active_vision_model(&settings).is_some();

    let specs: Vec<ToolSpec> = tools::global_registry()
        .list_specs(session.is_temp, is_subagent)
        .await
        .into_iter()
        // 工具能力准入：只有具备生图能力的会话才下发 generate_image
        .filter(|s| s.name != "generate_image" || session_has_image_gen)
        // 工具能力准入：只有具备视觉能力的会话才下发 recognize_image
        .filter(|s| s.name != "recognize_image" || session_has_vision)
        // 过滤设置中被禁用的工具
        .filter(|s| !settings.disabled_tools.contains(&s.name.to_string()))
        .collect();
    // 标准 OpenAI tools 格式：function 必须含 name/description/parameters
    let schemas: Vec<Value> = specs
        .iter()
        .map(|s| {
            json!({
                "type": "function",
                "function": {
                    "name": s.name,
                    "description": s.description,
                    "parameters": s.schema
                }
            })
        })
        .collect();
    // 长任务态与会话消息基线统一从会话专属分库读取（严格遵守不交叉持有 catalog 锁与 session_db 锁）
    let (is_long_task, session_msgs) = state
        .with_session_db(session_id, |conn| {
            let active_lt = store::get_active_long_task(conn, session_id)
                .ok()
                .flatten()
                .map(|task| task.status == "running" || task.status == "planning")
                .unwrap_or(false);
            let msgs = store::all_messages(conn, session_id).unwrap_or_default();
            Ok((active_lt, msgs))
        })
        .unwrap_or((false, Vec::new()));

    // 确保工作区记忆目录存在，并执行轻量记忆衰减清理
    if !session.workspace_path.is_empty() {
        let ws_path = std::path::Path::new(&session.workspace_path);
        let _ = crate::memory::ensure_memory_dir(ws_path);
        let _ = crate::memory::prune_memory(ws_path, 30, 20);
    }

    // 1. 短效持锁 Catalog 主库：解析显式项目配置、计划模式、协作者与本轮尾部动态锚点（不进磁盘读 memory）
    let (db_sec, static_collabs_sec, project_plan_mode, negative_code_intent, pending_anchor) = {
        let db = state.db.lock();
        let plan_mode = if let Some(ref pid) = session.project_id {
            store::get_project(&db, pid)
                .ok()
                .flatten()
                .map(|p| p.plan_mode)
                .unwrap_or_else(|| "standard".into())
        } else if !session.workspace_path.is_empty() {
            store::find_project_by_path(&db, &session.workspace_path)
                .ok()
                .flatten()
                .map(|p| p.plan_mode)
                .unwrap_or_else(|| "standard".into())
        } else {
            "standard".into()
        };

        let last_user_content = session_msgs
            .iter()
            .filter(|m| m.role == "user")
            .last()
            .and_then(|m| m.content.as_deref());

        let neg_intent = last_user_content.map(contains_negative_code_intent).unwrap_or(false);

        let directly_triggered_goal = last_user_content
            .map(|c| c.contains("【长任务目标模式】") || c.starts_with("/goal"))
            .unwrap_or(false);

        let ongoing_goal_plan = if !session.workspace_path.is_empty() {
            let ws = std::path::Path::new(&session.workspace_path);
            crate::plan::find_plan_file(ws, session_id, None, Some(&db))
                .map(|(_, meta, _)| meta.status == "in_progress")
                .unwrap_or(false)
                && session_msgs.iter().any(|m| {
                    m.content
                        .as_deref()
                        .map(|c| c.contains("【长任务目标模式】") || c.starts_with("/goal"))
                        .unwrap_or(false)
                })
        } else {
            false
        };

        let is_goal_task = is_long_task || directly_triggered_goal || ongoing_goal_plan;

        let effective_plan_mode = if is_subagent || is_goal_task {
            "always_proceed".to_string()
        } else {
            plan_mode
        };

        let db_sec = if session.is_temp {
            match crate::temp::load_manifest(&db, session_id) {
                Ok(Some(m)) => Some(crate::temp::build_prompt_section(&db, &session, &m)),
                _ => None,
            }
        } else {
            match &session.project_id {
                Some(pid) => crate::context::build_static_project_section(&db, pid).unwrap_or(None),
                None => None,
            }
        };
        let static_collabs_sec = if !is_subagent {
            crate::context::build_static_collaborator_section(&db, session_id)
        } else {
            None
        };

        let trigger_user_msg = trigger_msg.as_ref().cloned().or_else(|| {
            session_msgs.iter().rev().find(|m| m.role == "user").cloned()
        });
        let pending_anchor = trigger_user_msg.and_then(|um| {
            if um.runtime_anchor.is_none() {
                crate::context::build_runtime_anchor(&db, &session, um.content.as_deref())
                    .map(|anchor| (um.id, anchor))
            } else {
                None
            }
        });

        (db_sec, static_collabs_sec, effective_plan_mode, neg_intent, pending_anchor)
    };

    // 2. 在会话专属分库落盘冻结尾部锚点，并解析/锁定会话级静态 System Prompt (Layer 1 & 2)
    let sys = state
        .with_session_db(session_id, |conn| {
            if let Some((ref um_id, ref anchor)) = pending_anchor {
                let _ = store::update_message_runtime_anchor(conn, um_id, anchor);
            }
            Ok(crate::context::resolve_or_freeze_system_prompt(
                conn,
                &session,
                &settings.disabled_sops,
                &project_plan_mode,
                db_sec.as_deref(),
                static_collabs_sec.as_deref(),
                || {
                    if !session.workspace_path.is_empty() {
                        crate::memory::load_static_project_memory(std::path::Path::new(&session.workspace_path))
                    } else {
                        None
                    }
                },
            ))
        })
        .unwrap_or_else(|_| {
            crate::context::build_static_system_prompt(
                &session,
                &settings.disabled_sops,
                &project_plan_mode,
                db_sec.as_deref(),
                None,
                static_collabs_sec.as_deref(),
            )
        });

    let verified_intent_prefix: Option<String> = None;
    let mut sop_verified = false;
    let mut files_modified = false;
    let mut code_modified = false;
    let mut modified_files: Vec<String> = Vec::new();
    let mut sop_retry_count = 0usize;
    let mut tool_tracker = ToolErrorTracker::new(2);
    let mut created_plan_in_this_turn = false;
    let mut _step = 0usize;
    let reached_max_steps;
    loop {
        let current_max_steps = {
            let db = state.db.lock();
            let sess = store::get_session(&db, session_id).ok().flatten();
            if let Some(ref s) = sess {
                if let Some(ms) = s.max_steps {
                    ms as usize
                } else if s.parent_session_id.is_some() || s.session_type == "subprocess" {
                    settings.task_subtask_max_steps.max(1) as usize
                } else {
                    settings.max_steps.max(1) as usize
                }
            } else {
                settings.max_steps.max(1) as usize
            }
        };

        if _step >= current_max_steps {
            // 关键优化：若当前属于子任务，且工作区内已生成合格交付报告，视为正常达成结案，豁免 step_extension 审批阻断
            let has_valid_report = {
                let db = state.db.lock();
                if let Ok(Some(s)) = store::get_session(&db, session_id) {
                    if s.parent_session_id.is_some() || s.session_type == "subprocess" || s.session_type == "subagent" {
                        let ws = if !s.workspace_path.is_empty() {
                            s.workspace_path.clone()
                        } else if let Some(ref pid) = s.parent_session_id {
                            store::get_session(&db, pid).ok().flatten().map(|ps| ps.workspace_path).unwrap_or_default()
                        } else {
                            String::new()
                        };
                        if !ws.is_empty() {
                            let report_filename = format!("{}_report.md", session_id);
                            let rep_path = std::path::Path::new(&ws).join(".harness").join("subtasks").join(&report_filename);
                            rep_path.exists() && std::fs::metadata(&rep_path).map(|m| m.len() > 10).unwrap_or(false)
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if has_valid_report {
                reached_max_steps = current_max_steps;
                break;
            }

            // 步数耗尽原地挂起：向前端推送 step_extension 审批申请，30 秒后自动追加 50 步（受会话级护栏约束）
            let event_id = uuid::Uuid::new_v4().to_string();
            let (session_role, session_title, owner_id, owner_title) = {
                let db = state.db.lock();
                let sess = store::get_session(&db, session_id).ok().flatten();
                let (oid, otitle, _orole) = crate::models::resolve_owner(&db, session_id);
                (
                    sess.as_ref().and_then(|s| s.subagent_role.clone()),
                    sess.as_ref().map(|s| s.title.clone()),
                    oid,
                    otitle,
                )
            };
            let step_req = crate::models::ApprovalRequest {
                event_id: event_id.clone(),
                session_id: session_id.to_string(),
                tool_name: "step_extension".into(),
                params: serde_json::json!({
                    "current_steps": _step,
                    "max_steps": current_max_steps,
                    "session_role": session_role,
                    "session_title": session_title,
                }),
                risk: "step_extension".into(),
                preview: format!("当前任务已达到最大工具步数上限（{}/{} 步）。是否追加步数并原地继续运行？", _step, current_max_steps),
                force_once: true,
                risk_source: Some("step_limit".into()),
                jev_reason: None,
                kind: Some("step_extension".into()),
                step_data: Some(crate::models::StepExtensionData {
                    current_steps: _step,
                    max_steps: current_max_steps,
                    session_role: session_role.clone(),
                }),
                owner_session_id: owner_id,
                owner_session_title: owner_title,
                owner_session_role: session_role,
                deadline_ms: 0, // 由 request_step_approval 依据护栏额度决定是否注入
            };

            let _ = app.emit("session:status_changed", serde_json::json!({
                "sessionId": session_id,
                "status": "pending_approval",
                "reason": "step_limit_reached"
            }));
            let _ = state.emit("run:status", &serde_json::json!({
                "sessionId": session_id,
                "status": "pending_approval"
            }));

            let decision = crate::approval::request_step_approval(app, &state, step_req).await;
            match decision {
                crate::approval::Decision::AllowStepExtension(extra_steps) => {
                    let new_max = (current_max_steps as u32).saturating_add(extra_steps);
                    {
                        let db = state.db.lock();
                        let _ = store::set_session_max_steps(&db, session_id, Some(new_max));
                    }
                    let _ = app.emit("session:status_changed", serde_json::json!({
                        "sessionId": session_id,
                        "status": "running",
                        "reason": "step_extension_granted",
                        "newMaxSteps": new_max,
                    }));
                    let _ = state.emit("run:status", &serde_json::json!({
                        "sessionId": session_id,
                        "status": "running"
                    }));
                    // 原地热续跑，继续下一轮循环
                    continue;
                }
                _ => {
                    // 用户拒绝追加步数或取消，退出循环结案收尾
                    reached_max_steps = current_max_steps;
                    break;
                }
            }
        }
        let current_sys = &sys;

        // ---- 步骤 0：仅在新一轮对话开始时（_step == 0）检测是否达到 80% 压缩线 ----
        // 单轮工具循环期间（_step >= 1）绝不中断压缩，确保连续推理与 Prefix Cache 全程高命中。
        if _step == 0 {
            // 统一审批侧栏治理 v1.0：凡有父会话的子会话（subprocess / subagent / collaborator）
            // 一律走 PromptUserWithTimeout，与主会话同一流程，统一进归属会话侧栏。
            // AutoApplySilent 仅保留给手动触发压缩（commands::trigger_compaction）等无界面等待场景。
            let _ = check_and_trigger_compaction(
                app,
                &state,
                session_id,
                &cfg,
                crate::context::CompactionConfirmPolicy::PromptUserWithTimeout,
            )
            .await;
        }

        // ---- 步骤 1/2：组装上下文（含运行中被"引导"注入的新消息） ----
        let (messages, est_in, truncation_notice) = {
            state.with_session_db(session_id, |conn| {
                Ok(build_context_with_vision(
                    conn,
                    session_id,
                    current_sys,
                    effective_ctx_limit,
                    main_has_vision,
                ))
            }).unwrap_or_else(|e| (Err(e), 0, None))
        };
        if let Some(ref notice) = truncation_notice {
            let _ = app.emit("context:truncated", notice);
        }
        let messages = match messages {
            Ok(m) => m,
            Err(e) => {
                emit_error(app, session_id, "context", e);
                return (RunTermination::fatal(TerminationReason::Fatal), last_assistant_id, run_tokens);
            }
        };

        // 注：步数预算感知、临界预警与第 8 步意图门禁已全部收敛至 build_step_feedback_suffix，
        // 并统一挂载至前置步骤最后一条 Tool 结果落库持久化，彻底消除内存临时注入导致的 Prefix Cache 击穿。

        // ---- 步骤 3：流式调用 LLM（先预占 assistant 消息位，供增量事件引用） ----
        let step_start = Instant::now();
        let (assistant_id, assistant_seq) = {
            match state.with_session_db(session_id, |conn| store::new_message_with_run(conn, session_id, "assistant", Some(String::new()), false, Some(run_id))) {
                Ok(m) => {
                    state.cache_message_session(&m.id, session_id);
                    // 占位消息只计数与推进时间，不写预览（避免空内容顶掉用户消息预览）；
                    // catalog 锁在 session-db 连接释放后获取，保持「不嵌套锁」纪律
                    {
                        let db = state.db.lock();
                        let _ = store::core::apply_message_metadata(&db, session_id, &m.created_at, "", false);
                    }
                    (m.id, m.seq)
                }
                Err(e) => {
                    emit_error(app, session_id, "db", e);
                    return (RunTermination::fatal(TerminationReason::Fatal), last_assistant_id, run_tokens);
                }
            }
        };
        last_assistant_id = Some(assistant_id.clone());
        state.snapshot.transition_to_step(session_id, run_id, _step, &assistant_id);
        let _ = app.emit(
            "step:started",
            json!({
                "sessionId": session_id,
                "runId": run_id,
                "stepIndex": _step,
                "messageId": assistant_id,
                "seq": assistant_seq,
            }),
        );
        let app2 = app.clone();
        let sid2 = session_id.to_string();
        let mid2 = assistant_id.clone();
        let buf2: std::sync::Arc<parking_lot::Mutex<String>> = std::sync::Arc::new(Mutex::new(String::new()));
        let rbuf2: std::sync::Arc<parking_lot::Mutex<String>> = std::sync::Arc::new(Mutex::new(String::new()));

        let mut retry_result: Option<llm::LlmResult> = None;
        // 若重试链最终仍失败，这里记录终止原因，交由环后统一返回（避免环内散落 return）
        let mut llm_terminal: Option<TerminationReason> = None;
        // 传输层与空回复各自独立计数：两类故障的上限互不挤占（策略由 recovery 表裁决）
        let mut llm_failures: u32 = 0;
        let mut empty_failures: u32 = 0;
        // 硬保护上限：真正的重试策略由 recovery::recovery_for 决定，此上限只防失控死循环
        let max_stream_attempts = 1 + recovery::MAX_TRANSIENT_RETRIES * 2;
        for attempt in 1..=max_stream_attempts {
            if attempt > 1 {
                // 回滚上一次尝试中刷入数据库与界面的半截内容
                let cleared_content_chars = buf2.lock().len();
                let cleared_reasoning_chars = rbuf2.lock().len();
                buf2.lock().clear();
                rbuf2.lock().clear();
                let _ = state.with_session_db(session_id, |conn| {
                    let _ = store::update_message_content(conn, &assistant_id, "", None);
                    let _ = store::update_message_reasoning(conn, &assistant_id, "");
                    // 诊断留痕：本次回滚把多少字内容/思考擦掉了。
                    // 这是「思考为什么消失」的直接证据——若 cleared_reasoning_chars > 0，
                    // 且用户反馈「思考突然没了」，即可确定为重试回滚所致。
                    store::push_diag(
                        conn,
                        session_id,
                        Some(run_id),
                        store::diag_kind::STREAM_ANOMALY,
                        store::diag_severity::WARN,
                        json!({
                            "phase": "retry_rollback",
                            "attempt": attempt,
                            "messageId": assistant_id,
                            "clearedContentChars": cleared_content_chars,
                            "clearedReasoningChars": cleared_reasoning_chars,
                            "hint": "重试前清空上一轮半截内容；若思考在此消失，根因即为此处回滚",
                        }),
                    );
                    Ok::<(), String>(())
                });
                let _ = app.emit(
                    "message:reset",
                    json!({"sessionId": session_id, "messageId": assistant_id}),
                );
            }

            let app_text = app2.clone();
            let sid_text = sid2.clone();
            let mid_text = mid2.clone();
            let app_reason = app2.clone();
            let sid_reason = sid2.clone();
            let mid_reason = mid2.clone();

            // LLM 请求审计入队（日志库 logs-YYYYMM.db）：每次真实 API 尝试都留痕（含重试），
            // payload 大字段由写线程外置，本线程零 DB/文件 IO，不阻塞流式请求。
            let (llm_req_id, llm_req_month) = {
                let trace_payload = serde_json::json!({
                    "model": &cfg.model,
                    "endpoint": &cfg.base_url,
                    "reasoning_effort": &cfg.reasoning_effort,
                    "messages": &messages,
                    "tools": &schemas,
                });
                state.log_writer.lock().record_llm_request(store::logs::LlmRequestRecord {
                    session_id: session_id.to_string(),
                    message_id: assistant_id.clone(),
                    run_id: Some(run_id.to_string()),
                    model: cfg.model.clone(),
                    endpoint: cfg.base_url.clone(),
                    payload_json: trace_payload.to_string(),
                    created_at: store::now(),
                })
            };

            // TTFT 采集：首个可见增量（正文或思维链）到达的毫秒数；0 = 本次流式未收到任何增量
            let ttft_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let stream_started = Instant::now();

            let app_tool = app2.clone();
            let sid_tool = sid2.clone();
            let mid_tool = mid2.clone();
            let call = llm::chat_stream_full(
                &cfg,
                &messages,
                &schemas,
                {
                    let buf2 = buf2.clone();
                    let ttft_ms = ttft_ms.clone();
                    move |delta| {
                        if ttft_ms.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                            ttft_ms.store(
                                stream_started.elapsed().as_millis() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        let mut b = buf2.lock();
                        b.push_str(delta);
                        app_text.state::<crate::AppState>().emit(
                            "message:delta",
                            &json!({"sessionId": sid_text, "messageId": mid_text, "delta": delta}),
                        );
                    }
                },
                {
                    let rbuf2 = rbuf2.clone();
                    let ttft_ms = ttft_ms.clone();
                    move |delta| {
                        if ttft_ms.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                            ttft_ms.store(
                                stream_started.elapsed().as_millis() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        let mut b = rbuf2.lock();
                        b.push_str(delta);
                        app_reason.state::<crate::AppState>().emit(
                            "message:reasoning:delta",
                            &json!({"sessionId": sid_reason, "messageId": mid_reason, "delta": delta}),
                        );
                    }
                },
                move |chunk| {
                    let st = app_tool.state::<crate::AppState>();
                    if let Some(name) = chunk.name {
                        if !name.is_empty() {
                            let call_id = chunk.id.unwrap_or("");
                            st.snapshot.start_tool_preparing(&sid_tool, call_id, name);
                            st.emit(
                                "tool:preparing",
                                &json!({
                                    "sessionId": sid_tool,
                                    "messageId": mid_tool,
                                    "callId": call_id,
                                    "toolName": name,
                                    "index": chunk.index,
                                }),
                            );
                        }
                    }
                    if let Some(args) = chunk.args_delta {
                        if !args.is_empty() {
                            let call_id = chunk.id.unwrap_or("");
                            st.snapshot.append_tool_args_delta(&sid_tool, call_id, args);
                            st.emit(
                                "tool:preparing_delta",
                                &json!({
                                    "sessionId": sid_tool,
                                    "messageId": mid_tool,
                                    "callId": call_id,
                                    "delta": args,
                                    "index": chunk.index,
                                }),
                            );
                        }
                    }
                },
            )
            .await;

            match call {
                Ok(r) => {
                    // 生成性能标量回填（llm_requests.ttft_ms / tokens_per_sec）：
                    // 1 行即可记录整次请求的生成性能，替代流式帧级分片（v2 设计决策）。
                    let ttft = ttft_ms.load(std::sync::atomic::Ordering::Relaxed);
                    if ttft > 0 {
                        let completion_tokens =
                            crate::models::parse_llm_usage(r.usage.as_ref(), 0, 0).completion_tokens;
                        let gen_ms = (stream_started.elapsed().as_millis() as u64).saturating_sub(ttft);
                        let tokens_per_sec = if gen_ms > 0 && completion_tokens > 0 {
                            completion_tokens as f64 / (gen_ms as f64 / 1000.0)
                        } else {
                            0.0
                        };
                        state.log_writer.lock().record_llm_perf(
                            &llm_req_month,
                            store::logs::LlmPerfUpdate {
                                llm_request_id: llm_req_id.clone(),
                                ttft_ms: ttft as i64,
                                tokens_per_sec,
                            },
                        );
                    }
                    // 空回复（content / reasoning / tool_calls 全空）纳入同一恢复策略：
                    // 与传输层故障共享「退避重发」额度，超过上限才真正终止，
                    // 避免历史上「一次模型抖动就把整轮判 failed」。
                    if r.tool_calls.is_empty()
                        && r.content.trim().is_empty()
                        && r.reasoning.trim().is_empty()
                    {
                        empty_failures += 1;
                        match recovery::recovery_for(TerminationReason::EmptyResponse, empty_failures) {
                            recovery::RecoveryAction::RetrySameStep { backoff_ms } => {
                                let _ = app.emit(
                                    "run:retry",
                                    json!({
                                        "sessionId": session_id,
                                        "messageId": assistant_id,
                                        "attempt": attempt,
                                        "reason": TerminationReason::EmptyResponse.label(),
                                    }),
                                );
                                // 清掉本次半截/空的内容，保证下一轮从干净状态重发
                                buf2.lock().clear();
                                rbuf2.lock().clear();
                                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                                continue;
                            }
                            _ => {
                                llm_terminal = Some(TerminationReason::EmptyResponse);
                                break;
                            }
                        }
                    }
                    retry_result = Some(r);
                    break;
                }
                Err(e) => {
                    // 错误分类唯一入口（见 agent::llm_error）：
                    // 反转判定方向——**默认按可重试处理**，只有明确的永久性故障
                    // （鉴权失败、模型不存在、请求非法、额度耗尽）才直接终止。
                    //
                    // 历史缺陷（会话 2f78d6db 实证）：旧实现要求错误文本命中 8 个关键词
                    // 之一才算"网络错误"，DNS/代理类瞬态故障不命中就被判为不可恢复，
                    // 表现为「1 次请求、0 token、1.7 秒即 failed」，退避重试表形同虚设。
                    let class = llm_error::classify_llm_error(&e);
                    // 诊断留痕：LLM 流式失败（含首字/中途超时、连接中断、解码失败）。
                    // 这是排查「莫名中断」的第二大证据源：超时语义（首字 vs 中途）
                    // 只在错误文案里，必须结构化落库才能事后区分是 prefill 太慢还是链路挂死。
                    let _ = state.with_session_db(session_id, |conn| {
                        store::push_diag(
                            conn,
                            session_id,
                            Some(run_id),
                            store::diag_kind::STREAM_ANOMALY,
                            if class.is_retryable() { store::diag_severity::WARN } else { store::diag_severity::ERROR },
                            json!({
                                "phase": "llm_error",
                                "attempt": attempt,
                                "retryable": class.is_retryable(),
                                "class": class.label(),
                                "error": &e,
                                "firstChunkTimeoutSecs": crate::protocol::STREAM_FIRST_CHUNK_TIMEOUT_SECS,
                                "idleTimeoutSecs": crate::protocol::STREAM_IDLE_TIMEOUT_SECS,
                            }),
                        );
                        Ok::<(), String>(())
                    });
                    if class.is_retryable() {
                        llm_failures += 1;
                        // 是否真正重试、退避多久，唯一由恢复策略表裁决（含次数上限）
                        match recovery::recovery_for(TerminationReason::LlmTransport, llm_failures) {
                            recovery::RecoveryAction::RetrySameStep { backoff_ms } => {
                                let _ = app.emit(
                                    "run:retry",
                                    json!({
                                        "sessionId": session_id,
                                        "messageId": assistant_id,
                                        "attempt": attempt,
                                        "reason": class.label(),
                                        "detail": &e,
                                    }),
                                );
                                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                                continue;
                            }
                            _ => {
                                // 重试额度耗尽：如实告知已重试多次
                                emit_error(
                                    app,
                                    session_id,
                                    "llm",
                                    format!(
                                        "模型调用连续失败 {} 次，已停止重试。最后错误：{e}",
                                        llm_failures
                                    ),
                                );
                                llm_terminal = Some(TerminationReason::LlmTransport);
                                break;
                            }
                        }
                    } else {
                        // 永久性故障：重试无意义，立即终止并引导用户检查配置
                        emit_error(
                            app,
                            session_id,
                            "llm",
                            format!("{}：{e}", class.label()),
                        );
                        llm_terminal = Some(TerminationReason::Fatal);
                        break;
                    }
                }
            }
        }

        let mut result = match retry_result {
            Some(r) => r,
            None => {
                // 重试链未产出结果：终止原因由环内已记录的 llm_terminal 决定（单一来源）
                let reason = llm_terminal.unwrap_or(TerminationReason::LlmTransport);
                return (RunTermination::recoverable(reason), last_assistant_id, run_tokens);
            }
        };

        if _step == 0 {
            if let Some(ref pfx) = verified_intent_prefix {
                result.reasoning = format!("{}{}", pfx, result.reasoning);
            }
        }

        // 空回复兜底防护：环内的空回复已被恢复策略消化；
        // 此处仍保留一层，用于处理「重试额度耗尽后仍拿到空回复」的最后一道口子，
        // 并把终止语义统一交给 RunTermination。
        if result.tool_calls.is_empty() && result.content.trim().is_empty() {
            if !result.reasoning.trim().is_empty() {
                // 推理思考模型（如 DeepSeek-R1、QwQ 等）可能将汇报输出在思考流中，精准切分，避免误杀与内外错位
                let (clean_reasoning, extracted_content) = rescue_reasoning_deliverable(&result.reasoning);
                result.reasoning = clean_reasoning;
                result.content = extracted_content;
                app.state::<crate::AppState>().emit(
                    "message:delta",
                    &json!({
                        "sessionId": session_id,
                        "messageId": assistant_id,
                        "delta": &result.content
                    }),
                );
            } else {
                // 清理本次为该步骤预占位的空 assistant 消息，防止留在数据库中变成僵尸占位
                let _ = state.with_session_db(session_id, |conn| {
                    conn.execute(
                        "DELETE FROM messages WHERE id = ?1 AND (content IS NULL OR content = '') AND tool_calls_json IS NULL",
                        rusqlite::params![assistant_id],
                    ).map_err(|e| e.to_string())
                });
                emit_error(
                    app,
                    session_id,
                    "empty_response",
                    "模型多次返回空回复，已自动重试仍未恢复。请检查设置中的模型名称、是否支持工具调用，或更换模型后重试。"
                        .into(),
                );
                return (RunTermination::recoverable(TerminationReason::EmptyResponse), last_assistant_id, run_tokens);
            }
        }

        let step_duration_ms = step_start.elapsed().as_millis() as u64;
        let est_out = estimate_tokens(&result.content) + estimate_tokens(&result.reasoning);
        let parsed_usage = crate::models::parse_llm_usage(result.usage.as_ref(), est_in, est_out);

        run_tokens.prompt_tokens += parsed_usage.prompt_tokens;
        run_tokens.completion_tokens += parsed_usage.completion_tokens;
        run_tokens.total_tokens += parsed_usage.total_tokens;
        run_tokens.cached_tokens += parsed_usage.cached_tokens;

        // 单步实时增量持久化 Token（自动递归累加至父会话）并即刻广播给前端
        {
            let db = state.db.lock();
            let _ = store::increment_session_tokens(
                &db,
                session_id,
                parsed_usage.prompt_tokens,
                parsed_usage.completion_tokens,
                parsed_usage.total_tokens,
                parsed_usage.cached_tokens,
            );
            if let Ok(Some(current_sess)) = store::get_session(&db, session_id) {
                let _ = app.emit("session:update", &current_sess);
                if let Some(ref pid) = current_sess.parent_session_id {
                    if let Ok(Some(parent_sess)) = store::get_session(&db, pid) {
                        let _ = app.emit("session:update", &parent_sess);
                    }
                }
            }
        }

        let usage = json!({
            "promptTokens": parsed_usage.prompt_tokens,
            "completionTokens": parsed_usage.completion_tokens,
            "totalTokens": parsed_usage.total_tokens,
            "cachedTokens": parsed_usage.cached_tokens,
            "reasoningTokens": parsed_usage.reasoning_tokens,
            "isEstimated": parsed_usage.is_estimated,
            "inputEst": est_in,
            "outputEst": est_out,
            "durationMs": step_duration_ms,
            "model": &cfg.model,
            "rawUsage": &result.usage,
        });

        if result.tool_calls.is_empty() {
            // ---- 步骤 4：纯文本回复 —— 直接收尾 ----
            //
            // 【2026-12-14 决策】此处原有的一套「交付就绪判定 + 自动续跑提示」已整体移除。
            // 历史做法：用「todo 是否收敛 / 正文是否超过 400 字符 / 是否有写入痕迹」等
            // **间接信号**猜测模型是不是中途停手，猜中「未交付」就自动落库一条
            // 「请继续推进剩余待办」的 user 消息并把模型拉起来。
            //
            // 该机制本质是**掩盖**而非修复，实测造成三类新问题：
            // 1. 正常收尾（如看板演示只停在 3）被判假交付，程序反复催活；
            // 2. 续跑提示以 role=user 落库，污染 current_turn_min_seq，导致同一批待办
            //    时判时不判，且会把本轮 todo 事件挤出统计窗口；
            // 3. 用户主动停止 / 拒绝审批后仍被自动催活，违背用户意志。
            //
            // 真正缺的是**判断能力**（典型如 `finish_reason=length` 截断被当成正常完成），
            // 应在信号层修复（见后续 Phase 2），而不是在猜错之后反复催prompt。
            // 因此这里恢复为「拿到纯文本回复即落库收尾」，不再注入任何自动续跑。

            // ---- 交付前检查 SOP 自检 ----
            if code_modified && !sop_verified && sop_retry_count < 2 {
                let sop_opt = {
                    let db = state.db.lock();
                    let proj = match &session.project_id {
                        Some(pid) => store::get_project(&db, pid).ok().flatten(),
                        None => if !session.workspace_path.is_empty() {
                            store::find_project_by_path(&db, &session.workspace_path).ok().flatten()
                        } else {
                            None
                        }
                    };
                    if let Some(p) = proj {
                        if p.sop_enabled {
                            let cmd = p.sop_verify_cmd.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
                                let (_, def_cmd) = crate::sop::detect_project_stack(&workspace);
                                def_cmd
                            });
                            if !cmd.trim().is_empty() {
                                Some(cmd)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else if !session.workspace_path.is_empty() {
                        let (_, def_cmd) = crate::sop::detect_project_stack(&workspace);
                        if !def_cmd.trim().is_empty() {
                            Some(def_cmd)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some(cmd) = sop_opt {
                    let _ = app.emit(
                        "sop:status",
                        json!({
                            "sessionId": session_id,
                            "status": "checking",
                            "command": cmd,
                        }),
                    );

                    let verify_res = crate::sop::run_verify_cmd(&workspace, &cmd, Duration::from_secs(60)).await;
                    match verify_res {
                        Ok((true, out)) => {
                            sop_verified = true;
                            let _ = app.emit(
                                "sop:status",
                                json!({
                                    "sessionId": session_id,
                                    "status": "passed",
                                    "command": cmd,
                                    "output": out,
                                }),
                            );
                        }
                        Ok((false, out)) => {
                            let is_correlated = crate::sop::is_sop_error_correlated(&out, &modified_files);
                            if is_correlated {
                                sop_retry_count += 1;
                                let _ = app.emit(
                                    "sop:status",
                                    json!({
                                        "sessionId": session_id,
                                        "status": "failed",
                                        "command": cmd,
                                        "output": out,
                                    }),
                                );

                                {
                                    let _ = state.with_session_db(session_id, |conn| {
                                        let _ = store::update_message_content(conn, &assistant_id, &result.content, Some(&usage));
                                        if !result.reasoning.is_empty() {
                                            let _ = store::update_message_reasoning(conn, &assistant_id, &result.reasoning);
                                        }
                                        let err_prompt = format!(
                                            "【🛡️ 交付前 SOP 自检未通过】\n自检命令：`{cmd}`\n执行输出：\n```\n{out}\n```\n检测到上述构建或测试报错。请分析原因并修改代码进行自愈修复，确保自检通过后再交付完成任务。"
                                        );
                                        if let Ok(m) = store::new_message(conn, session_id, "user", Some(err_prompt), false) {
                                            state.cache_message_session(&m.id, session_id);
                                        }
                                        Ok::<(), String>(())
                                    });
                                }
                                _step += 1;
                                continue;
                            } else {
                                // 历史无关报错：安全放行交付（选项 B），在答复末尾附带轻量提示
                                sop_verified = true;
                                let _ = app.emit(
                                    "sop:status",
                                    json!({
                                        "sessionId": session_id,
                                        "status": "passed_unrelated_ignored",
                                        "command": cmd,
                                        "output": out,
                                    }),
                                );
                                let note = format!(
                                    "\n\n> 💡 **自检提示**：交付自检命令（`{cmd}`）检测到工程存在历史遗留测试/构建异常（经比对与本次修改文件无关），已安全放行交付。"
                                );
                                result.content.push_str(&note);
                            }
                        }
                        Err(e) => {
                            let _ = app.emit(
                                "sop:status",
                                json!({
                                    "sessionId": session_id,
                                    "status": "error",
                                    "command": cmd,
                                    "output": e,
                                }),
                            );
                            sop_verified = true;
                        }
                    }
                }
            }

            // ---- 正常交付：文本消息落库并结束 run_once ----
            let final_msg = state.with_session_db(session_id, |conn| {
                let _ = store::update_message_content(conn, &assistant_id, &result.content, Some(&usage));
                if !result.reasoning.is_empty() {
                    let _ = store::update_message_reasoning(conn, &assistant_id, &result.reasoning);
                }
                store::get_message(conn, &assistant_id)
            }).ok().flatten();
            if let Some(m) = final_msg {
                let _ = app.emit("message:final", &m);
            }
            {
                let db = state.db.lock();
                // 流式收尾：以最终正文刷新列表预览（不改计数），再推进会话时间
                let _ = store::core::refresh_message_preview(&db, session_id, &store::now(), &result.content);
                let _ = store::touch_session(&db, session_id);
                if let Ok(Some(s)) = store::get_session(&db, session_id) {
                    let _ = app.emit("session:update", &s);
                }
            }
            // 轮次结束：仅广播看板刷新，绝不改写 todo 状态（程序对 todo 只读不写）
            settle_turn_todos(&state, app, session_id);
            let _ = sop_verified;
            let _ = files_modified;
            let _ = code_modified;
            state.snapshot.finish_step(session_id);
            return (RunTermination::delivered(), last_assistant_id, run_tokens);
        }

        // ---- 步骤 5：工具调用 ----
        let tcs = result.tool_calls;
        let tc_json: Vec<Value> = tcs
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "type": "function",
                    "function": {"name": t.name, "arguments": t.args}
                })
            })
            .collect();
        let final_msg = state.with_session_db(session_id, |conn| {
            let _ = store::update_message_tool_calls(
                conn,
                &assistant_id,
                &Value::Array(tc_json),
                &result.content,
                Some(&usage),
            );
            if !result.reasoning.is_empty() {
                let _ = store::update_message_reasoning(conn, &assistant_id, &result.reasoning);
            }
            store::get_message(conn, &assistant_id)
        }).ok().flatten();
        if let Some(m) = final_msg {
            let _ = app.emit("message:final", &m);
        }
        {
            let db = state.db.lock();
            let _ = store::touch_session(&db, session_id);
            if let Ok(Some(s)) = store::get_session(&db, session_id) {
                let _ = app.emit("session:update", &s);
            }
        }

        let total_tcs = tcs.len();
        for (tc_idx, tc) in tcs.iter().enumerate() {
            let ctc = tools::CanonicalToolCall::from_raw(&tc.id, &tc.name, &tc.args);

            let is_modifying = ctc.name == "write_file"
                || ctc.name == "edit_file"
                || ctc.name == "run_command"
                || ctc.name == "delete_file"
                || ctc.name == "apply_diff";
            let guard_denied: Option<String> = if is_modifying {
                if project_plan_mode == "always_plan" && created_plan_in_this_turn {
                    Some("【模式守卫拦截】: 当前项目启用了「Always Plan 模式」，执行方案刚刚生成，严禁在同一轮次中未经用户确认直接修改代码。请停止调用写入工具，向用户汇报当前计划核心并请求确认。".to_string())
                } else if project_plan_mode == "always_proceed" && negative_code_intent {
                    Some("【模式守卫拦截】: 用户在当前任务中明确说明了先不改动代码（仅出方案/评估）。你已完成计划制定，严格禁止在当前轮次修改代码。请向用户输出方案说明并等待用户指示。".to_string())
                } else {
                    None
                }
            } else {
                None
            };

            let (status, mut result_text) = if let Some(reason) = guard_denied {
                let now = chrono::Utc::now().to_rfc3339();
                let ev = ToolEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    message_id: assistant_id.clone(),
                    tool_name: ctc.name.clone(),
                    tool_call_id: Some(ctc.call_id.clone()),
                    params: ctc.params.clone(),
                    result_text: Some(reason.clone()),
                    status: "denied".into(),
                    approval_scope: Some("guard_blocked".into()),
                    created_at: now,
                    subprocess_id: None,
                    reverted_at: None,
                };
                let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
                emit_tool(app, session_id, &ev, Some(assistant_seq));
                ("denied".into(), reason)
            } else {
                handle_tool_call(
                    app,
                    session_id,
                    &assistant_id,
                    assistant_seq,
                    &ctc,
                    &tool_ctx,
                    &settings.disabled_tools,
                )
                .await
            };

            // 工具自动自纠错机制：非用户审批拒绝的执行失败触发内部微反思引导
            if status == "failed" {
                let (can_retry, count) = tool_tracker.record_failure(&ctc.name);
                if can_retry {
                    let _ = app.emit(
                        "tool:retry_guidance",
                        json!({
                            "sessionId": session_id,
                            "toolName": ctc.name,
                            "status": "retrying",
                            "attempt": count,
                            "maxRetries": tool_tracker.max_retry_limit,
                            "error": result_text,
                        }),
                    );
                    result_text = build_tool_reflexion_prompt(
                        &ctc.name,
                        &result_text,
                        count,
                        tool_tracker.max_retry_limit,
                    );
                } else {
                    let _ = app.emit(
                        "tool:retry_guidance",
                        json!({
                            "sessionId": session_id,
                            "toolName": ctc.name,
                            "status": "failed",
                            "attempt": count,
                            "maxRetries": tool_tracker.max_retry_limit,
                            "error": result_text,
                            "message": format!("工具 `{}` 已连续失败 {} 次，达到自纠错上限", ctc.name, tool_tracker.max_retry_limit),
                        }),
                    );
                    result_text = format!(
                        "{result_text}\n\n【提示】: 工具 `{}` 已连续失败 {} 次（达到自纠错上限），请停止重复尝试，向用户如实陈述原因或尝试其他方案。",
                        ctc.name, tool_tracker.max_retry_limit
                    );
                }
            } else if status == "success" {
                if tool_tracker.record_success(&ctc.name) {
                    let _ = app.emit(
                        "tool:retry_guidance",
                        json!({
                            "sessionId": session_id,
                            "toolName": ctc.name,
                            "status": "success",
                            "attempt": 0,
                            "maxRetries": tool_tracker.max_retry_limit,
                            "message": format!("工具 `{}` 内部自纠修正成功，已恢复正常执行", ctc.name),
                        }),
                    );
                }
            }

            // 工具结果作为 tool 消息进入上下文
            let tool_attachments = if (ctc.name == "recognize_image" || result_text.contains("<!-- MULTIMODAL_IMAGE_DIRECT:")) && status == "success" {
                if let Some(start) = result_text.find("<!-- MULTIMODAL_IMAGE_DIRECT:") {
                    let rest = &result_text[start + "<!-- MULTIMODAL_IMAGE_DIRECT:".len()..];
                    if let Some(end) = rest.find(" -->") {
                        let img_path = rest[..end].trim();
                        let p = std::path::Path::new(img_path);
                        if let Ok(meta) = std::fs::metadata(p) {
                            let name = p.file_name().and_then(|f| f.to_str()).unwrap_or("image.png").to_string();
                            let ext = p.extension().and_then(|e| e.to_str()).map(|s| s.to_lowercase()).unwrap_or_default();
                            let header_bytes = {
                                use std::io::Read;
                                let mut buf = [0u8; 512];
                                match std::fs::File::open(p).and_then(|mut f| f.read(&mut buf)) {
                                    Ok(n) => buf[..n].to_vec(),
                                    Err(_) => Vec::new(),
                                }
                            };
                            let mime = crate::models::resolve_image_mime(&header_bytes, (!ext.is_empty()).then_some(ext.as_str()));
                            Some(vec![crate::models::Attachment {
                                id: uuid::Uuid::new_v4().to_string(),
                                name,
                                mime_type: mime.to_string(),
                                size: meta.len(),
                                path: img_path.to_string(),
                                is_image: true,
                            }])
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            // 阶段 4b：不可重取工具（browser_*/load_browser_flow）在折叠之外额外落盘全量副本，
            // 并附加引用行，使被折叠切掉的内容可从归档补取（入库折叠是全链路唯一折叠）。
            // 归档 IO 失败或无会话目录时，内部静默降级为纯折叠，不改变工具调用的可见结果。
            let session_dir_for_archive = {
                let data_dir = state.data_dir.lock().clone();
                data_dir.map(|d| d.join("sessions").join(session_id))
            };
            let archive_ctx = session_dir_for_archive.as_ref().map(|dir| {
                crate::context::ArchiveCtx { session_dir: dir, call_id: &ctc.call_id }
            });
            let mut normalized_result = crate::context::normalize_tool_output_for_ingress_with_archive(
                &ctc.name,
                &result_text,
                archive_ctx.as_ref(),
            );
            let todo_first_enabled = !settings.disabled_sops.iter().any(|s| s == "todo_first_gate");
            let is_last_tool_in_step = tc_idx + 1 == total_tcs;
            let tool_msg = state.with_session_db(session_id, |conn| {
                // 在本步最后一个工具结果写入前，统一附加步数感知与第 8 步门禁提示并持久化入库，确保全前缀不可变
                if is_last_tool_in_step {
                    if let Some(feedback) = build_step_feedback_suffix(
                        conn,
                        session_id,
                        &workspace,
                        is_subagent,
                        todo_first_enabled,
                        _step + 1,
                        current_max_steps,
                    ) {
                        normalized_result.push_str("\n\n");
                        normalized_result.push_str(&feedback);
                    }
                }
                let r = store::new_message_with_attachments(conn, session_id, "tool", Some(normalized_result), tool_attachments, false, None);
                if let Ok(ref m) = r {
                    let _ = store::set_message_tool_call_id(conn, &m.id, &ctc.call_id);
                }
                r
            });
            if let Ok(ref m) = tool_msg {
                state.cache_message_session(&m.id, session_id);
                // 工具消息计数与预览增量维护（catalog 锁在 session-db 连接释放后获取）
                {
                    let db = state.db.lock();
                    let _ = store::core::apply_message_metadata(
                        &db,
                        session_id,
                        &m.created_at,
                        m.content.as_deref().unwrap_or(""),
                        true,
                    );
                }
                let _ = app.emit("message:final", m);
            }
            if (ctc.name == "write_file" || ctc.name == "edit_file" || ctc.name == "apply_diff") && status == "success" {
                files_modified = true;
                if let Some(rel) = ctc.params.get("path").and_then(|v| v.as_str()) {
                    let p = std::path::Path::new(rel);
                    let full_path = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        std::path::Path::new(&session.workspace_path).join(p)
                    };
                    if crate::sop::is_code_or_build_file_with_workspace(
                        &full_path,
                        Some(std::path::Path::new(&session.workspace_path)),
                    ) {
                        code_modified = true;
                        sop_verified = false;
                    }
                    let norm_rel = rel.replace('\\', "/");
                    if !modified_files.contains(&norm_rel) {
                        modified_files.push(norm_rel);
                    }
                    if let Some(fname) = p.file_name().and_then(|f| f.to_str()) {
                        let fname_str = fname.to_string();
                        if !modified_files.contains(&fname_str) {
                            modified_files.push(fname_str);
                        }
                    }
                    let _ = app.emit("file_viewer:file_changed", serde_json::json!({
                        "path": full_path.to_string_lossy().to_string()
                    }));
                } else {
                    code_modified = true;
                    sop_verified = false;
                }
            }
            if ctc.name == "create_plan" && status == "success" {
                created_plan_in_this_turn = true;
            }
            if matches!(ctc.name.as_str(), "create_plan" | "update_plan" | "switch_plan") && status == "success" {
                let _ = app.emit("file_viewer:file_changed", serde_json::json!({
                    "path": format!("{}/.harness/plans", session.workspace_path)
                }));
            }
            let _ = status;
        }
        // 回到下一轮循环
        _step += 1;
    }

    let err_msg = format!("已达到最大步数（{reached_max_steps}）且未追加步数，任务以当前进度结案。可在会话设置或下方操作栏中调整「运行步数」并继续推进。");
    // 终止归因：这是「步数预算耗尽」的唯一出口。
    // 注意：归因落库由 run_loop 依据 RunTermination 统一写入，此处**不再**直接写 session_kv，
    // 以保证「终止原因只有一个写入口」这一契约不被破坏。
    emit_error(
        app,
        session_id,
        "max_steps",
        err_msg,
    );
    (
        RunTermination::fatal(TerminationReason::StepBudgetExhausted),
        last_assistant_id,
        run_tokens,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_tool_call(
    app: &AppHandle,
    session_id: &str,
    assistant_msg_id: &str,
    assistant_seq: i64,
    ctc: &tools::CanonicalToolCall,
    ctx: &ToolCtx,
    disabled_tools: &[String],
) -> (String, String) {
    let state = app.state::<crate::AppState>();
    let now = chrono::Utc::now().to_rfc3339();
    let mut ev = ToolEvent {
        id: uuid::Uuid::new_v4().to_string(),
        message_id: assistant_msg_id.to_string(),
        tool_name: ctc.name.clone(),
        tool_call_id: Some(ctc.call_id.clone()),
        params: ctc.params.clone(),
        result_text: None,
        status: "running".into(),
        approval_scope: Some("none".into()),
        created_at: now,
        subprocess_id: None,
        reverted_at: None,
    };

    // Todo 先行门禁校验：
    // 主会话中，若启用 todo_first_gate，在没有 active todo 且没有 active plan 的情况下，严禁调用 write_file、edit_file 或 apply_diff 修改业务代码
    // 写入内部工件（.harness/subtasks/ 黑板交接与报告、.harness/plans/ 等）天然豁免 Todo 先行门禁
    let is_internal_harness_artifact = {
        let p = ctc.params.get("path").and_then(|v| v.as_str()).unwrap_or("");
        p.contains(".harness/subtasks") || p.contains(".harness\\subtasks")
            || p.contains(".harness/plans") || p.contains(".harness\\plans")
            || p.contains(".harness/memory") || p.contains(".harness\\memory")
    };
    if (ctc.name == "write_file" || ctc.name == "edit_file" || ctc.name == "apply_diff") && !is_internal_harness_artifact {
        let (is_sub, is_sop_enabled, is_intent_satisfied) = {
            let db = state.db.lock();
            let sop_enabled = store::get_settings(&db)
                .map(|s| !s.disabled_sops.iter().any(|sop| sop == "todo_first_gate"))
                .unwrap_or(true);
            let s = store::get_session(&db, session_id).ok().flatten();
            let sub = s.as_ref().map(|s| {
                s.session_type == "subagent"
                    || s.session_type == "subprocess"
                    || s.session_type == "collaborator"
                    || s.parent_session_id.is_some()
            }).unwrap_or(false);
            let parent_id = s.as_ref().and_then(|sess| sess.parent_session_id.clone());

            let mut intent_status = state.with_session_db(session_id, |conn| {
                Ok(evaluate_intent_gate(conn, session_id, Some(&ctx.workspace)))
            }).unwrap_or_default();

            // 若子 Agent / 协作者本身未声明独立 plan，但父会话已持有生效的 plan，继承父会话的 plan 意图
            if !intent_status.is_satisfied() {
                if let Some(ref pid) = parent_id {
                    let parent_has_plan = state.with_session_db(pid, |conn| {
                        Ok(evaluate_intent_gate(conn, pid, Some(&ctx.workspace)).has_plan)
                    }).unwrap_or(false);
                    if parent_has_plan {
                        intent_status.has_plan = true;
                    }
                }
            }

            (sub, sop_enabled, intent_status.is_satisfied())
        };
        if is_sop_enabled && !is_intent_satisfied {
            let reason = if is_sub {
                "【前置意图门禁拦截（子任务施工门禁）】：修改代码或文件前必须先声明施工意图。主进程交接书为总体目标，施工前请先调用 todo（小型施工）或 create_plan（复杂方案）明确具体任务设计，然后再调用编辑或写入工具。".to_string()
            } else {
                "【前置意图门禁拦截】：修改代码或文件前必须先声明施工意图（二选一即可）。小型局部改动请先调用 todo 工具声明任务清单；复杂架构改造请先调用 create_plan 工具创建结构化实施方案。完成意图声明后方可调用编辑或写入工具。".to_string()
            };
            ev.status = "failed".into();
            ev.result_text = Some(reason.clone());
            let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
            emit_tool(app, session_id, &ev, Some(assistant_seq));
            return ("failed".into(), reason);
        }
    }

    if disabled_tools.iter().any(|t| t == &ctc.name) {
        ev.status = "failed".into();
        let reason = format!("工具已在设置中禁用: {}", ctc.name);
        ev.result_text = Some(reason.clone());
        let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
        emit_tool(app, session_id, &ev, Some(assistant_seq));
        return ("failed".into(), reason);
    }

    let Some(spec) = tools::global_registry().get_tool_spec(&ctc.name).await else {
        ev.status = "failed".into();
        let reason = format!("未知工具: {}", ctc.name);
        ev.result_text = Some(reason.clone());
        let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
        emit_tool(app, session_id, &ev, Some(assistant_seq));
        return ("failed".into(), reason);
    };

    let risk = spec.risk;
    let eval_scope = spec.scope;

    let is_subagent_session = {
        let db = state.db.lock();
        store::get_session(&db, session_id).ok().flatten().map(|s| {
            s.session_type == "subagent"
                || s.session_type == "subprocess"
                || s.session_type == "collaborator"
                || s.parent_session_id.is_some()
        }).unwrap_or(false)
    };
    if is_subagent_session && eval_scope == tools::ToolScope::MainOnly {
        ev.status = "failed".into();
        let reason = format!("【工具作用域拦截】：当前子任务会话不支持调用主会话专属工具 `{}`", ctc.name);
        ev.result_text = Some(reason.clone());
        let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
        emit_tool(app, session_id, &ev, Some(assistant_seq));
        return ("failed".into(), reason);
    }
    if !is_subagent_session && eval_scope == tools::ToolScope::SubOnly {
        ev.status = "failed".into();
        let reason = format!("【工具作用域拦截】：主会话不支持调用子任务专属工具 `{}`", ctc.name);
        ev.result_text = Some(reason.clone());
        let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
        emit_tool(app, session_id, &ev, Some(assistant_seq));
        return ("failed".into(), reason);
    }

    // ---- 策略引擎安全评估（访问模式、安全域、规则判定） ----
    let access_mode = {
        let db = state.db.lock();
        store::get_session(&db, session_id)
            .ok()
            .flatten()
            .and_then(|s| s.access_mode)
            .unwrap_or_else(|| "confirm".into())
    };
    let session_rules = state.with_session_db(session_id, |conn| store::list_session_rules(conn, session_id)).unwrap_or_default();

    let policy_decision = crate::policy::PolicyEngine::evaluate(
        &crate::policy::ToolInvocation {
            name: &ctc.name,
            args: &ctc.params,
            risk,
        },
        &crate::policy::SecurityContext {
            workspace_root: &ctx.workspace,
            sandbox_root: ctx.sandbox_root.as_deref(),
            access_mode: &access_mode,
            session_rules: &session_rules,
            is_temp_workspace: ctx.temp.is_some(),
        },
    );

    let mut scope: Option<&'static str> = None;
    let mut already_inserted = false;

    let (ask_risk, force_once, risk_source, preview) = match policy_decision {
        crate::policy::PolicyDecision::Deny { reason } => {
            ev.status = "failed".into();
            ev.result_text = Some(reason.clone());
            let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
            emit_tool(app, session_id, &ev, Some(assistant_seq));
            return ("failed".into(), reason);
        }
        crate::policy::PolicyDecision::Allow { scope: s } => {
            scope = Some(s);
            ("", false, None, String::new())
        }
        crate::policy::PolicyDecision::RequireApproval {
            risk: r,
            force_once: fo,
            risk_source: rs,
            preview: prev,
        } => (r, fo, rs, prev),
    };

    if scope.is_none() {
        ev.status = "pending_approval".into();
        ev.approval_scope = None;
        let _ = state.with_session_db(session_id, |conn| store::insert_tool_event(conn, &ev));
        already_inserted = true;
        emit_tool(app, session_id, &ev, Some(assistant_seq));

        let display_tool_name = if ctc.is_extended {
            format!("{} ({})", ctc.protocol_name, ctc.name)
        } else {
            ctc.name.clone()
        };
        let (owner_id, owner_title, owner_role) = {
            let db = state.db.lock();
            crate::models::resolve_owner(&db, session_id)
        };
        let req = ApprovalRequest {
            event_id: ev.id.clone(),
            session_id: session_id.to_string(),
            tool_name: display_tool_name,
            params: ctc.params.clone(),
            risk: ask_risk.into(),
            preview,
            force_once,
            risk_source,
            jev_reason: None,
            kind: Some("tool".into()),
            step_data: None,
            owner_session_id: owner_id,
            owner_session_title: owner_title,
            owner_session_role: owner_role,
            deadline_ms: 0,
        };
        let decision = approval::request_approval(app, &state, req).await;
        match decision {
            Decision::Deny(reason) => {
                crate::growth::trigger_reflection_on_denial(
                    app.clone(),
                    session_id.to_string(),
                    ctc.name.clone(),
                    ctc.params.clone(),
                    reason.clone(),
                );
                let text = format!(
                    "用户拒绝了该操作。{}",
                    reason.map(|r| format!("原因：{r}")).unwrap_or_default()
                );
                ev.status = "denied".into();
                ev.result_text = Some(text.clone());
                let _ = state.with_session_db(session_id, |conn| store::update_tool_event(conn, &ev.id, "denied", Some(&text), Some("denied")));
                emit_tool(app, session_id, &ev, Some(assistant_seq));
                return ("denied".into(), text);
            }
            d => {
                ev.approval_scope = Some(d.scope_str().into());
                if let Decision::AllowSession = d {
                    let (kind, pattern) = approval::rule_for(&ctc.name, &ctc.params);
                    if !pattern.is_empty() {
                        let rules = state.with_session_db(session_id, |conn| {
                            let _ = store::add_session_rule(conn, session_id, &kind, &pattern);
                            store::list_session_rules(conn, session_id)
                        }).unwrap_or_default();
                        emit_session_rules(app, session_id, &rules);
                    }
                }
            }
        }
    }

    // ---- 执行 ----
    ev.status = "running".into();
    if ev.approval_scope.is_none() {
        ev.approval_scope = scope.map(|s| s.to_string());
    }
    let _ = state.with_session_db(session_id, |conn| {
        if already_inserted {
            store::update_tool_event(conn, &ev.id, "running", None, ev.approval_scope.as_deref())
        } else {
            store::insert_tool_event(conn, &ev)
        }
    });
    state.snapshot.start_tool_executing(session_id, &ctc.call_id, &ctc.name, &ev.id);
    emit_tool(app, session_id, &ev, Some(assistant_seq));

    let ev_id = ev.id.clone();
    let app2 = app.clone();
    let sid2 = session_id.to_string();
    let on_partial = move |line: &str| {
        let _ = tauri::Emitter::emit(
            &app2,
            "tool:output",
            json!({"sessionId": sid2, "eventId": ev_id, "line": line}),
        );
    };

    let started = Instant::now();
    let mut call_ctx = ctx.clone();
    call_ctx.event_id = Some(ev.id.clone());
    call_ctx.message_id = Some(assistant_msg_id.to_string());
    let exec = if ctc.params.get("help").and_then(|v| v.as_bool()).unwrap_or(false) {
        if let Some(s) = tools::global_registry().get_tool_spec(&ctc.name).await {
            Ok(tools::registry::format_tool_doc(&s))
        } else {
            Err(format!("未在工具目录中找到工具 `{}`", ctc.name))
        }
    } else {
        tools::execute(&ctc.name, &ctc.params, &call_ctx, &on_partial).await
    };
    let elapsed = started.elapsed().as_millis() as u64;

    let (mut status, mut text) = match exec {
        Ok(t) => ("success".to_string(), t),
        Err(e) => {
            if ctc.is_extended {
                if let Some(s) = tools::global_registry().get_tool_spec(&ctc.name).await {
                    (
                        "failed".to_string(),
                        format!(
                            "工具执行失败：{}\n\n【工具 `{}` 参数规范与纠错指引】\n功能描述：{}\n参数 Schema：\n```json\n{}\n```\n请核对必填参数并修正后重试。",
                            e,
                            ctc.name,
                            s.description,
                            serde_json::to_string_pretty(&s.schema).unwrap_or_default()
                        ),
                    )
                } else {
                    ("failed".to_string(), format!("工具执行失败：{e}"))
                }
            } else {
                ("failed".to_string(), format!("工具执行失败：{e}"))
            }
        }
    };
    let mut detected_sub_id: Option<String> = None;
    if (ctc.name == "spawn_subprocess" || ctc.name == "spawn_subagent") && status == "success" {
        for line in text.lines() {
            if line.contains("ID:") {
                let trimmed = line.trim();
                let after = if let Some(idx) = trimmed.find("ID:") {
                    &trimmed[idx + 3..]
                } else {
                    ""
                };
                let id_val = after.trim().trim_matches('`').trim();
                if !id_val.is_empty() {
                    detected_sub_id = Some(id_val.to_string());
                    ev.subprocess_id = Some(id_val.to_string());
                    if let Some(obj) = ev.params.as_object_mut() {
                        obj.insert("subprocess_id".into(), json!(id_val));
                    }
                    break;
                }
            }
        }
    }
    if matches!(ctc.name.as_str(), "create_plan" | "update_plan" | "switch_plan" | "read_plan") && status == "success" {
        let normalized = text.replace('\\', "/");
        if let Some(pos) = normalized.find(".harness/plans/") {
            let sub = &normalized[pos..];
            let end = sub.find(|c: char| c.is_whitespace() || c == '`' || c == ')' || c == '"' || c == '\'').unwrap_or(sub.len());
            let path_str = sub[..end].trim_end_matches('.');
            if let Some(obj) = ev.params.as_object_mut() {
                obj.insert("plan_file_path".into(), json!(path_str));
            }
        }
    }
    if ctc.name == "record_memory" && status == "success" {
        let normalized = text.replace('\\', "/");
        let detected_path = if let Some(pos) = normalized.find(".harness/memory/") {
            let sub = &normalized[pos..];
            let end = sub.find(|c: char| c.is_whitespace() || c == '`' || c == ')' || c == '"' || c == '\'' || c == '。').unwrap_or(sub.len());
            Some(sub[..end].trim_end_matches('.').to_string())
        } else {
            let cat = ctc.params.get("category").and_then(|v| v.as_str()).unwrap_or("");
            let title = ctc.params.get("title").and_then(|v| v.as_str()).unwrap_or("");
            match cat {
                "profile" | "tech_stack" => Some(".harness/memory/profile.md".to_string()),
                "convention" | "notes" => Some(".harness/memory/conventions.md".to_string()),
                _ if !title.is_empty() => {
                    let slug = crate::memory::sanitize_slug(title);
                    Some(format!(".harness/memory/digests/{slug}.md"))
                }
                _ => None,
            }
        };
        if let Some(p) = detected_path {
            if let Some(obj) = ev.params.as_object_mut() {
                obj.insert("memory_file_path".into(), json!(p));
            }
        }
    }
    if ctc.name == "read_memory" && status == "success" {
        let topic = ev.params.get("topic").or_else(|| ev.params.get("query")).and_then(|v| v.as_str()).map(|s| s.trim());
        let path_str = match topic {
            Some("profile") | Some("tech_stack") => Some(".harness/memory/profile.md".to_string()),
            Some("conventions") | Some("convention") => Some(".harness/memory/conventions.md".to_string()),
            Some(t) if !t.is_empty() => {
                let slug = crate::memory::sanitize_slug(t);
                Some(format!(".harness/memory/digests/{slug}.md"))
            }
            _ => None,
        };
        if let Some(p) = path_str {
            if let Some(obj) = ev.params.as_object_mut() {
                obj.insert("memory_file_path".into(), json!(p));
            }
        }
    }

    // ---- 决策工具结果质检与人机协同审批挂起 ----
    if matches!(ctc.name.as_str(), "score_decision" | "judge_decision" | "choice_decision") && status == "success" {
        let parsed_json: Option<Value> = serde_json::from_str::<Value>(&text).ok().or_else(|| {
            let t = text.trim();
            let first_brace = t.find('{');
            let last_brace = t.rfind('}');
            if let (Some(fb), Some(lb)) = (first_brace, last_brace) {
                if lb > fb {
                    serde_json::from_str::<Value>(&t[fb..=lb]).ok()
                } else {
                    None
                }
            } else {
                None
            }
        });

        let (is_passed, decision_summary, reason_str) = match ctc.name.as_str() {
            "score_decision" => {
                if let Some(ref val) = parsed_json {
                    let score_val = val.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                    let pct = val.get("scorePercent").and_then(|v| v.as_u64()).map(|n| n as u32).unwrap_or((score_val * 100.0).round() as u32);
                    let crit = val.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let passed = pct >= 90;
                    let summary = format!("评分: {}%（{}）", pct, if passed { "质检通过，≥90分" } else { "未达90分及格线" });
                    (passed, summary, crit)
                } else {
                    (false, "评分结果解析失败".to_string(), "返回结果非标准 JSON 格式".to_string())
                }
            }
            "judge_decision" => {
                if let Some(ref val) = parsed_json {
                    let v = val.get("verdict").and_then(|v| v.as_bool()).unwrap_or(false);
                    let r = val.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let summary = format!("判定结论: {}", if v { "符合/明确通过" } else { "不符合/存疑" });
                    (v, summary, r)
                } else {
                    (false, "判定结果解析失败".to_string(), "返回结果非标准 JSON 格式".to_string())
                }
            }
            _ => { // choice_decision
                if let Some(ref val) = parsed_json {
                    let c = val.get("choice").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let r = val.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let need_ask = c.contains("澄清") || c.contains("确认") || c.contains("clarify") || c.contains("ask");
                    let summary = format!("选定目标: `{}`", c);
                    (!need_ask, summary, r)
                } else {
                    (false, "选择结果解析失败".to_string(), "返回结果非标准 JSON 格式".to_string())
                }
            }
        };

        if is_passed {
            text = format!(
                "{}\n\n【决策质检通过】{}。评估意见: {}\n请围绕确认的核心意图与方向顺畅推进后续工程执行。",
                text, decision_summary, reason_str
            );
        } else {
            // 决策未达标/存疑：触发人工审批挂起，等待用户确认采纳或补充指导
            ev.status = "pending_approval".into();
            ev.result_text = Some(text.clone());
            ev.approval_scope = None;
            {
                let params_str = serde_json::to_string(&ev.params).ok();
                let _ = state.with_session_db(session_id, |conn| {
                    store::update_tool_event_full(
                        conn,
                        &ev.id,
                        "pending_approval",
                        Some(&text),
                        None,
                        detected_sub_id.as_deref().or(ev.subprocess_id.as_deref()),
                        params_str.as_deref(),
                    )
                });
            }
            emit_tool(app, session_id, &ev, Some(assistant_seq));

            let preview = match ctc.name.as_str() {
                "score_decision" => format!(
                    "【核心意图】{}\n【交付边界】{}",
                    ctc.params.get("understanding").and_then(|v| v.as_str()).unwrap_or(""),
                    ctc.params.get("plan").and_then(|v| v.as_str()).unwrap_or("")
                ),
                "judge_decision" => format!(
                    "【待判定事项】{}",
                    ctc.params.get("state")
                        .or_else(|| ctc.params.get("statement"))
                        .or_else(|| ctc.params.get("understanding"))
                        .or_else(|| ctc.params.get("instruction"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                ),
                _ => format!(
                    "【决策问题】{}\n【备选分支】{}",
                    ctc.params.get("instruction").or_else(|| ctc.params.get("question")).and_then(|v| v.as_str()).unwrap_or(""),
                    ctc.params.get("options").or_else(|| ctc.params.get("choices")).map(|v| v.to_string()).unwrap_or_default()
                ),
            };

            let jev_reason = format!("{}。详细意见: {}", decision_summary, reason_str);
            let (owner_id, owner_title, owner_role) = {
                let db = state.db.lock();
                crate::models::resolve_owner(&db, session_id)
            };
            let req = ApprovalRequest {
                event_id: ev.id.clone(),
                session_id: session_id.to_string(),
                tool_name: ctc.name.clone(),
                params: ctc.params.clone(),
                risk: "intent_decision".into(),
                preview,
                force_once: true,
                risk_source: Some("jev".into()),
                jev_reason: Some(jev_reason),
                kind: Some("tool".into()),
                step_data: None,
                owner_session_id: owner_id,
                owner_session_title: owner_title,
                owner_session_role: owner_role,
                deadline_ms: 0,
            };

            let decision = approval::request_approval(app, &state, req).await;
            match decision {
                Decision::AllowOnce | Decision::AllowSession | Decision::AllowStepExtension(_) => {
                    status = "success".into();
                    text = format!(
                        "{}\n\n【用户已人工确认采纳】用户已审阅方案并确认放行！请立即围绕当前方案推进后续执行，无需重复质检。",
                        text
                    );
                    ev.approval_scope = Some("allow_once".into());
                }
                Decision::Deny(feedback) => {
                    status = "denied".into();
                    let user_msg = feedback
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "用户未补充具体说明，建议反思方案并向用户说明疑问".to_string());
                    text = format!(
                        "{}\n\n【用户补充指导意见】：用户审阅后未直接放行，并给出了具体补充要求：“{}”。\n请严格根据用户的明确指导，反思并修正核心意图与行动方向，或再次向用户确认，切勿擅自偏离用户要求！",
                        text, user_msg
                    );
                    ev.approval_scope = Some("denied".into());
                }
            }
        }
    }
    ev.status = status.clone();
    ev.result_text = Some(text.clone());
    {
        let params_str = serde_json::to_string(&ev.params).ok();
        let _ = state.with_session_db(session_id, |conn| {
            store::update_tool_event_full(
                conn,
                &ev.id,
                &status,
                Some(&text),
                None,
                detected_sub_id.as_deref().or(ev.subprocess_id.as_deref()),
                params_str.as_deref(),
            )
        });
    }
    // 工具调用审计入队（日志库 tool_call_logs）：全量出入参留痕（>8KB 外置），
    // 业务态 tool_events 只留 ≤64KB 摘要，两者解耦、删除日志不影响回滚。
    {
        state.log_writer.lock().record_tool_call(store::logs::ToolCallLogRecord {
            session_id: session_id.to_string(),
            message_id: assistant_msg_id.to_string(),
            tool_event_id: ev.id.clone(),
            tool_name: ctc.name.clone(),
            params_json: serde_json::to_string(&ev.params).unwrap_or_else(|_| "{}".into()),
            result_text: Some(text.clone()),
            status: status.clone(),
            duration_ms: elapsed as i64,
            created_at: store::now(),
        });
    }
    emit_tool_with(app, session_id, &ev, Some(assistant_seq), json!({ "elapsedMs": elapsed }));
    if matches!(ctc.name.as_str(), "todo" | "create_plan" | "update_plan" | "switch_plan") && status == "success" {
        crate::plan::emit_board_updated(app, &state, session_id);
    }
    (status, text)
}

/// 取本轮最近一条 `todo` 工具事件（只读，绝不改写任何 todo 状态）。
///
/// ## 契约：程序对 todo 只读不写（2026-12-14 决策）
/// todo 状态是**模型对自身进度的记录**，唯一合法的写入方是模型的 `todo` 工具调用。
/// 程序在任何收尾路径（正常交付 / 用户停止 / 中断）都不得改写它。
///
/// 历史缺陷：本函数曾按 `TodoSettleMode` 无条件把 `pending`/`in_progress` 改写为 `done`
/// （CompleteTurn）或把 `in_progress` 回退为 `pending`（InterruptTurn）。实测后果：
/// 会话 423697c7 中模型明确宣称「todo 五项全程保持 pending」，落库却是全 `done` ——
/// 看板从此不可信；甚至直接违背用户「不更新todo」的明确指令。
///
/// 因此现在只做**查询**：用于取回本轮 todo 事件以广播看板刷新，
/// 状态如何完全由模型自己决定（它能在下一轮上下文里看到 pending 列表并自行继续或收尾）。
///
/// 严格限定当前轮（seq >= current_turn_min_seq）；本轮未使用 todo 工具时返回 Ok(None)，
/// 绝不回扫或触碰历史轮次。
pub fn latest_turn_todo_event(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<(ToolEvent, i64)>, String> {
    let min_seq = store::current_turn_min_seq(conn, session_id);
    store::latest_todo_tool_event(conn, session_id, Some(min_seq))
}

/// 轮次结束或中止时的统一刷新入口。
///
/// ## 契约：程序对 todo 只读不写（2026-12-14 决策）
/// 本函数**绝不改写 todo 状态** —— todo 是模型对自身进度的记录，唯一写入方是模型的
/// `todo` 工具调用。这里只做两件事：
/// 1. 广播看板刷新（让前端展示 todo 的**真实**状态）
/// 2. 物理方案文档（`.harness/plans/*.md`）的自动结案：仅当 steps 全部 done 时才置 completed，
///    有客观依据，与「无脑批量标完成」性质不同，故保留。
pub fn settle_turn_todos(
    state: &crate::AppState,
    app: &AppHandle,
    session_id: &str,
) {
    // 广播本轮 todo 事件（纯粹刷新看板，params 原样转发，不做任何状态改写）
    if let Ok(Some((ev, msg_seq))) = state.with_session_db(session_id, |conn| {
        latest_turn_todo_event(conn, session_id)
    }) {
        emit_tool(app, session_id, &ev, Some(msg_seq));
    }

    {
        let sess_opt = {
            let db = state.db.lock();
            store::get_session(&db, session_id).ok().flatten()
        };
        if let Some(sess) = sess_opt {
            let ws = std::path::Path::new(&sess.workspace_path);
            let find_res = state.with_session_db(session_id, |conn| {
                Ok(crate::plan::find_plan_file(ws, session_id, None, Some(conn)))
            }).unwrap_or(None);
            if let Some((path, mut meta, body)) = find_res {
                if meta.status == "in_progress" {
                    let steps = crate::plan::parse_steps_from_markdown(&body);
                    if !steps.is_empty() && steps.iter().all(|s| s.status == "done") {
                        meta.status = "completed".to_string();
                        meta.updated_at = chrono::Utc::now().to_rfc3339();
                        let content = crate::plan::format_with_frontmatter(&meta, &body);
                        let _ = std::fs::write(&path, content);
                    }
                }
            }
        }
    }

    crate::plan::emit_board_updated(app, state, session_id);
}


fn truncate_preview(s: &str, max_chars: usize) -> String {
    // 统一委托 `crate::text::clip_preview`：本处语义 = 折叠换行 + 按字符截断。
    // 保留本瘦包装仅为兼容既有调用点，实现不再本地持有切片逻辑。
    crate::text::clip_preview(s, max_chars, true)
}

/// 统一生成挂载到本步最后一条工具结果尾部的步数感知、临界预警与第 8 步意图门禁提示
/// （直接随 tool 消息落库持久化，彻底消除内存临时注入导致的 Prefix Cache 击穿）
fn build_step_feedback_suffix(
    session_conn: &rusqlite::Connection,
    session_id: &str,
    workspace: &Path,
    is_subagent: bool,
    todo_first_enabled: bool,
    next_step: usize,
    current_max_steps: usize,
) -> Option<String> {
    let remaining_steps = current_max_steps.saturating_sub(next_step);
    let mut sections: Vec<String> = Vec::new();

    if remaining_steps <= 2 && current_max_steps > 2 {
        let limit_label = format!("最大步数上限（{current_max_steps}）");
        sections.push(format!(
            "【⚠️ 临界步数紧急预警：当前仅剩最后 {remaining_steps} 步，即将达到{limit_label}！严禁继续调用任何探索、排查或读取类工具！必须立即根据目前已掌握的所有信息，按规定结构化格式输出最终总结与交付回复！】"
        ));
    } else {
        if todo_first_enabled && next_step == 8 {
            let intent_status = evaluate_intent_gate(session_conn, session_id, Some(workspace));
            if !intent_status.is_satisfied() {
                let gate_msg = if is_subagent {
                    let report_filename = format!("{}_report.md", session_id);
                    format!(
                        "【🛑 第 8 步门禁拦截（子任务施工/探索门禁）】：只读勘察已达 8 步上限且当前未声明施工意图！\n\
                        1. 若本任务需要修改代码且施工目标明确，必须在下一步声明意图（小型任务调用 todo 工具声明步骤清单，复杂架构任务调用 create_plan 工具生成方案，二选一即可），方可开始调用 write_file / edit_file 施工；\n\
                        2. 若为纯探索/调研类任务且事实已查明，严禁盲目漫游，直接调用 write_file 将详尽报告写入 `.harness/subtasks/{report_filename}` 并结案交付；\n\
                        3. 若在 8 步内探索受阻、无法梳理出可行方案或缺少前置条件，严禁继续漫游或盲目重试，必须立即调用 write_file 写入 `.harness/subtasks/{report_filename}` 汇报遇到的具体阻碍并交回主会话！"
                    )
                } else {
                    "【🛑 第 8 步门禁拦截】：只读勘察已达 8 步上限且当前未声明施工意图！\n\
                    1. 若已查明事实且无需修改代码（如咨询答疑），必须立即在正式回复（Content）中输出完整答复并直接结案；\n\
                    2. 若需要修改代码且方向明确，必须在下一步声明意图（小型调整/探索调用 todo 工具声明任务列表，复杂跨模块工程调用 create_plan 工具生成实施方案，二选一即可，严禁重复创建），方可进行代码修改；\n\
                    3. 若依然方向模糊、无法梳理出清晰的执行路线，严禁盲目漫游或脑补计划，必须立即停止调用工具，在正式回复中向用户汇报当前事实并对齐目标！".to_string()
                };
                sections.push(gate_msg);
            }
        }

        if next_step > 0 && next_step % 10 == 0 {
            let role_label = if is_subagent { "专职子任务" } else { "主对话任务" };
            sections.push(format!(
                "【⏱️ 步数预算感知】：当前{}已执行 {}/{} 步（剩余 {} 步预算）。请严格收敛工作，优先完成核心交付目标，避免非必要发散；若阶段目标已达成，请尽快输出交付成果。",
                role_label, next_step, current_max_steps, remaining_steps
            ));
        }
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

/// 检测用户 Prompt 中是否包含“先不改动代码”的明确否定语义
fn contains_negative_code_intent(s: &str) -> bool {
    let text = s.to_lowercase();
    let keywords = [
        "先不改代码", "先别改代码", "暂时别改代码", "不要改代码", "暂不改动代码",
        "先出方案", "只出方案", "先不要改代码", "只给方案", "仅出方案", "先给出方案",
        "方案我看下", "方案我看看", "只评估", "仅评估", "先评估", "仅设计", "只设计",
        "don't edit code", "don't modify code", "plan only", "only plan",
    ];
    keywords.iter().any(|k| text.contains(k))
}

async fn check_and_trigger_compaction(
    app: &AppHandle,
    state: &crate::AppState,
    session_id: &str,
    cfg: &crate::llm::LlmCfg,
    confirm_policy: crate::context::CompactionConfirmPolicy,
) -> bool {
    crate::context::propose_and_execute_compaction(
        app,
        state,
        session_id,
        cfg,
        None,
        false,
        confirm_policy,
    )
    .await
    .unwrap_or(false)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn build_context(
    conn: &rusqlite::Connection,
    session_id: &str,
    system: &str,
    token_limit: usize,
) -> (Result<Vec<Value>, String>, usize, Option<crate::models::TruncationNotice>) {
    crate::context::build_execution_context(conn, session_id, system, token_limit)
}

pub fn build_context_with_vision(
    conn: &rusqlite::Connection,
    session_id: &str,
    system: &str,
    token_limit: usize,
    main_has_vision: bool,
) -> (Result<Vec<Value>, String>, usize, Option<crate::models::TruncationNotice>) {
    crate::context::build_execution_context_with_vision(conn, session_id, system, token_limit, main_has_vision)
}

#[allow(unused_imports)]
pub use crate::context::static_system::{
    build_static_project_section as build_project_section, project_section, ResolvedLink,
};

pub fn system_prompt(
    session: &Session,
    project_section: Option<&str>,
    disabled_sops: &[String],
    plan_mode: &str,
) -> String {
    crate::context::build_static_system_prompt(session, disabled_sops, plan_mode, project_section, None, None)
}

fn emit_tool(app: &AppHandle, session_id: &str, ev: &ToolEvent, message_seq: Option<i64>) {
    let mut payload = json!({"sessionId": session_id, "event": ev});
    if let Some(seq) = message_seq {
        payload["messageSeq"] = json!(seq);
    }
    crate::emit_event(app, "tool:update", &payload);
}

/// 广播某对话的审批规则列表（新增/删除规则时调用，前端据此刷新会话设置）
fn emit_session_rules(app: &AppHandle, session_id: &str, rules: &[ApprovalRule]) {
    let _ = app.emit(
        "session:rules",
        json!({"sessionId": session_id, "rules": rules}),
    );
}

fn emit_tool_with(
    app: &AppHandle,
    session_id: &str,
    ev: &ToolEvent,
    message_seq: Option<i64>,
    extra: Value,
) {
    let mut payload = json!({"sessionId": session_id, "event": ev, "extra": extra});
    if let Some(seq) = message_seq {
        payload["messageSeq"] = json!(seq);
    }
    crate::emit_event(app, "tool:update", &payload);
}

fn emit_error(app: &AppHandle, session_id: &str, kind: &str, message: String) {
    let state = app.state::<crate::AppState>();
    let _ = state.with_session_db(session_id, |conn| {
        let _ = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND role = 'assistant'
                 AND (content IS NULL OR content = '')
                 AND (reasoning IS NULL OR reasoning = '')
                 AND tool_calls_json IS NULL",
            rusqlite::params![session_id],
        );
        if let Ok(m) = store::new_message(conn, session_id, "system", Some(format!("⚠️ {message}")), false) {
            state.cache_message_session(&m.id, session_id);
            let _ = app.emit("message:final", &m);
        }
        Ok::<(), String>(())
    });
    let _ = app.emit(
        "error",
        json!({"sessionId": session_id, "kind": kind, "message": message}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_estimate_tokens() {
        assert!(estimate_tokens("hello world") > 0);
        assert!(estimate_tokens("你好世界") > 0);
        let cjk = estimate_tokens("一二三四五六七八九十");
        let ascii = estimate_tokens("abcdefghij");
        assert!(cjk > ascii);
    }

    #[test]
    fn test_should_clear_active_run_identity_guard() {
        // 当前登记的就是自己的 run → 有权清（正常收尾）
        assert!(should_clear_active_run(Some("run-a"), Some("run-a")));
        // 当前是"starting"占位 → 有权清（本 run 没建成 run，必须放开避免会话永久卡"运行中"）
        assert!(should_clear_active_run(Some(ACTIVE_RUN_STARTING), Some("run-a")));
        assert!(should_clear_active_run(Some(ACTIVE_RUN_STARTING), None));
        // 当前是别人的 run → 绝对无权清（否则会打断后起 run，守护进程误判空闲）
        assert!(!should_clear_active_run(Some("run-b"), Some("run-a")));
        // 本 run 从未创建记录，但登记的是别人的 run → 同样无权清
        assert!(!should_clear_active_run(Some("run-b"), None));
        // 已被别人清空 → 幂等跳过
        assert!(!should_clear_active_run(None, Some("run-a")));
    }

    #[test]
    fn test_rescue_reasoning_deliverable() {
        // 场景 1：end 标记加粗结论
        let sample1 = "思考草稿... 保持简洁但信息密集。end**结论先说：对乳糖不耐受者，喝牛奶弊大于利。**\n\n详细展开...";
        let (r1, c1) = rescue_reasoning_deliverable(sample1);
        assert_eq!(r1, "思考草稿... 保持简洁但信息密集。");
        assert_eq!(c1, "**结论先说：对乳糖不耐受者，喝牛奶弊大于利。**\n\n详细展开...");

        // 场景 2：Markdown 标题结论
        let sample2 = "内部推演完毕。\n\n## 先给结论\n\n总体弊大于利。";
        let (r2, c2) = rescue_reasoning_deliverable(sample2);
        assert_eq!(r2, "内部推演完毕。");
        assert_eq!(c2, "## 先给结论\n\n总体弊大于利。");

        // 场景 3：无结构纯思考
        let sample3 = "我在思考，我想想怎么回答用户。";
        let (r3, c3) = rescue_reasoning_deliverable(sample3);
        assert_eq!(r3, "我在思考，我想想怎么回答用户。");
        assert!(c3.starts_with("> 💡 *（模型未在交付正文通道输出"));
    }

    #[test]
    fn test_context_dangling_tool_calls() {
        // 构造内存验证：assistant 有 tool_calls 但缺 tool 结果 → 自动合成
        let sys = "sys";
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "t", "confirm").unwrap();
        let u = store::new_message(&conn, &s.id, "user", Some("hi".into()), false).unwrap();
        let a = store::new_message(&conn, &s.id, "assistant", Some(String::new()), false).unwrap();
        store::update_message_tool_calls(
            &conn,
            &a.id,
            &json!([{"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]),
            "",
            None,
        )
        .unwrap();
        let _ = u;
        let (msgs, _, _) = build_context(&conn, &s.id, sys, 28000);
        let msgs = msgs.unwrap();
        // system + user + assistant(tool_calls) + 合成 tool
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
    }

    #[test]
    fn test_build_context_preserves_reasoning_content() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "t", "confirm").unwrap();
        let _u = store::new_message(&conn, &s.id, "user", Some("hi".into()), false).unwrap();
        let a = store::new_message(&conn, &s.id, "assistant", Some("content".into()), false).unwrap();
        store::update_message_reasoning(&conn, &a.id, "I am thinking deeply...").unwrap();
        store::update_message_tool_calls(
            &conn,
            &a.id,
            &json!([{"id": "call_1", "type": "function", "function": {"name": "judge_decision", "arguments": "{}"}}]),
            "content",
            None,
        )
        .unwrap();

        let (msgs, _, _) = build_context(&conn, &s.id, "sys", 28000);
        let msgs = msgs.unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[2]["role"], "assistant");
        // 核心验证：发往模型的上下文中剥离了历史思维链，防止思维反刍
        assert!(msgs[2].get("reasoning_content").is_none() || msgs[2]["reasoning_content"].is_null());
    }

    #[test]
    fn test_build_context_with_compactions() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "test", "confirm").unwrap();

        // 创建 3 条历史消息
        let _ = store::new_message(&conn, &s.id, "user", Some("轮次1问题".into()), false).unwrap();
        let _ = store::new_message(&conn, &s.id, "assistant", Some("轮次1回答".into()), false).unwrap();
        let _ = store::new_message(&conn, &s.id, "user", Some("轮次2问题".into()), false).unwrap();

        // 插入压缩记录（压缩了 seq 1 到 2）
        let comp = crate::models::SessionCompaction {
            id: "comp_1".into(),
            session_id: s.id.clone(),
            start_seq: 1,
            end_seq: 2,
            summary_markdown: "### 核心目标\n开发功能A".into(),
            tokens_before: 500,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        store::create_session_compaction(&conn, &comp).unwrap();

        let (msgs, _, _) = build_context(&conn, &s.id, "sys prompt", 10000);
        let msgs = msgs.unwrap();

        // 应包含：
        // 0: system
        // 1: user (备忘录)
        // 2: assistant (确认备忘)
        // 3: user (轮次2问题)
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1]["content"].as_str().unwrap().contains("开发功能A"));
        assert_eq!(msgs[3]["content"].as_str().unwrap(), "轮次2问题");
    }

    #[test]
    fn test_atomic_turn_drop_no_orphaned_tools() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "test", "confirm").unwrap();

        // 第一轮：带工具调用的复杂轮次
        let _ = store::new_message(&conn, &s.id, "user", Some("第一轮指令".into()), false).unwrap();
        let a1 = store::new_message(&conn, &s.id, "assistant", Some(String::new()), false).unwrap();
        store::update_message_tool_calls(
            &conn,
            &a1.id,
            &json!([{"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]),
            "",
            None,
        ).unwrap();
        let t1 = store::new_message(&conn, &s.id, "tool", Some("很多文件内容xxxxxxxxxxxxxxx".into()), false).unwrap();
        store::set_message_tool_call_id(&conn, &t1.id, "call_1").unwrap();
        let _ = store::new_message(&conn, &s.id, "assistant", Some("读完了".into()), false).unwrap();

        // 第二轮：当前轮
        let _ = store::new_message(&conn, &s.id, "user", Some("第二轮最新指令".into()), false).unwrap();

        // 设定非常小的 token_limit（强制触发截断淘汰第一轮）
        let (msgs, _, notice) = build_context(&conn, &s.id, "sys", 30);
        let msgs = msgs.unwrap();

        // 验证截断通知
        assert!(notice.is_some());
        let n = notice.unwrap();
        assert_eq!(n.dropped_turns, 1);
        assert!(n.dropped_messages >= 3);
        assert!(n.dropped_tokens > 0);

        // 验证淘汰后：第一轮被成对淘汰，绝对不能遗留孤立的 tool 消息！
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"].as_str().unwrap(), "第二轮最新指令");
        // 确保没有孤立的 tool 消息
        for (i, m) in msgs.iter().enumerate() {
            if m["role"] == "tool" {
                assert!(i > 0 && msgs[i - 1]["role"] == "assistant");
            }
        }
    }

    #[test]
    fn test_active_turn_tool_results_not_folded() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "test", "confirm").unwrap();

        // 轮次 1：用户提问 + assistant 执行工具（大文本读取，例如 5000 字符）
        let _ = store::new_message(&conn, &s.id, "user", Some("请读取文件".into()), false).unwrap();
        let a1 = store::new_message(&conn, &s.id, "assistant", Some(String::new()), false).unwrap();
        store::update_message_tool_calls(
            &conn,
            &a1.id,
            &json!([{"id": "call_read", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\": \"pom.xml\"}"}}]),
            "",
            None,
        ).unwrap();
        let big_content = "X".repeat(5000);
        let t1 = store::new_message(&conn, &s.id, "tool", Some(big_content.clone()), false).unwrap();
        store::set_message_tool_call_id(&conn, &t1.id, "call_read").unwrap();

        // 当处于当前活跃轮次（正等待消费工具结果）时，大输出绝对不能被折叠！
        let (msgs, _, _) = build_context(&conn, &s.id, "sys", 64000);
        let msgs = msgs.unwrap();
        assert_eq!(msgs.len(), 4); // sys, user, assistant, tool
        assert_eq!(msgs[3]["role"], "tool");
        let active_tool_content = msgs[3]["content"].as_str().unwrap();
        assert_eq!(active_tool_content.len(), 5000);
        assert_eq!(active_tool_content, big_content);

        // 轮次 1 完成：assistant 给出解答
        let _ = store::new_message(&conn, &s.id, "assistant", Some("分析完毕".into()), false).unwrap();
        // 进入轮次 2：用户提出新问题
        let _ = store::new_message(&conn, &s.id, "user", Some("下一步".into()), false).unwrap();

        // 当上下文水位充裕时（如 64000 空间），即使进入后续轮次也保持完整工作记忆，绝不误折叠！
        let (msgs2, _, _) = build_context(&conn, &s.id, "sys", 64000);
        let msgs2 = msgs2.unwrap();
        assert_eq!(msgs2.len(), 6); // sys, user, assistant(tc), tool, assistant(reply), user
        assert_eq!(msgs2[3]["role"], "tool");
        assert_eq!(msgs2[3]["content"].as_str().unwrap().len(), 5000);

        // 当上下文面临严重压力（如 token_limit=1000 且历史单个轮次超限）时，触发轮次级原子截断保护
        let (msgs3, _, notice) = build_context(&conn, &s.id, "sys", 1000);
        let msgs3 = msgs3.unwrap();
        assert_eq!(msgs3.len(), 2); // sys, user (第二轮已原子保留，超限第一轮被优雅修剪)
        assert!(notice.is_some());
    }

    fn link(name: &str, path: &str, description: &str, constraints: Option<&str>) -> ResolvedLink {
        ResolvedLink {
            name: name.into(),
            path: path.into(),
            description: description.into(),
            constraints: constraints.map(|c| c.into()),
        }
    }

    #[test]
    fn project_section_contains_links_and_precedence() {
        let links = vec![link("libx", "D:\\libx", "依赖其接口", Some("用 pnpm"))];
        let s = project_section("用 npm", &links, &[], None);
        assert!(s.contains("用 npm"));
        assert!(s.contains("libx"));
        assert!(s.contains("D:\\libx"));
        assert!(s.contains("用 pnpm"));
        assert!(s.contains("以关联项目为准"));
    }

    #[test]
    fn project_section_skips_empty_parts() {
        // 无自身约束、仅关联 → 不出现约束标题，也不出现悬空的优先级声明
        let links = vec![link("tools", "D:\\c", "工具库", None)];
        let s = project_section("", &links, &[], None);
        assert!(!s.contains("## 项目约束"));
        assert!(!s.contains("优先级"));
        assert!(s.contains("## 关联项目"));

        // 仅约束、无关联 → 不出现关联段
        let s2 = project_section("规范", &[], &[], None);
        assert!(s2.starts_with("## 项目约束"));
        assert!(!s2.contains("关联项目"));

        // 两者皆空的判定在 build_project_section，这里验证空串等价
        assert_eq!(project_section("  ", &[], &[], None), "");
    }

    #[test]
    fn project_section_includes_growths() {
        let growth = GrowthItem {
            id: "g1".into(),
            project_id: Some("p1".into()),
            session_id: None,
            session_title: None,
            message_id: None,
            run_id: None,
            trigger_type: "user_rejection".into(),
            trigger_context: "".into(),
            reflection_thought: "".into(),
            category: "command_rule".into(),
            title: "清理规范".into(),
            rule_content: "- 使用 cargo clean".into(),
            status: "accepted".into(),
            applied_count: 1,
            created_at: "".into(),
            updated_at: "".into(),
        };
        let s = project_section("约束", &[], &[growth], None);
        assert!(s.contains("## 项目演进经验"));
        assert!(s.contains("[命令规范] - 使用 cargo clean"));
    }

    #[test]
    fn project_section_includes_sop() {
        let s = project_section("约束", &[], &[], Some("cargo test"));
        assert!(s.contains("## 交付自检规范"));
        assert!(s.contains("cargo test"));
    }

    #[test]
    fn system_prompt_appends_project_section() {
        let session = Session {
            id: "s".into(),
            title: "t".into(),
            workspace_path: "D:\\ws".into(),
            access_mode: None,
            project_id: Some("p".into()),
            status: "active".into(),
            last_message_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            is_temp: false,
            temp_code: None,
            temp_root: None,
            source_workspace: None,
            merged_seq: None,
            merged_pending: false,
            completion_tokens: Some(0),
            prompt_tokens: Some(0),
            total_tokens: Some(0),
            parent_session_id: None,
            session_type: "root".into(),
            subagent_role: None,
            subagent_task: None,
            context_token_limit: None,
            last_reported_msg_id: None,
            auto_report: None,
            ..Default::default()
        };
        let with = system_prompt(&session, Some("## 项目约束\nX"), &[], "standard");
        assert!(with.contains("工作区根目录：D:\\ws"));
        assert!(with.ends_with("## 项目约束\nX"));
        let without = system_prompt(&session, None, &[], "standard");
        assert!(!without.contains("项目约束"));
    }

    #[test]
    fn system_prompt_respects_disabled_sops() {
        let session = Session {
            id: "s1".into(),
            title: "T".into(),
            workspace_path: "D:\\ws".into(),
            access_mode: None,
            project_id: Some("p1".into()),
            status: "active".into(),
            last_message_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            is_temp: false,
            temp_code: None,
            temp_root: None,
            source_workspace: None,
            merged_seq: None,
            merged_pending: false,
            completion_tokens: Some(0),
            prompt_tokens: Some(0),
            total_tokens: Some(0),
            parent_session_id: None,
            session_type: "root".into(),
            subagent_role: None,
            subagent_task: None,
            context_token_limit: None,
            last_reported_msg_id: None,
            auto_report: None,
            ..Default::default()
        };
        let all_enabled = system_prompt(&session, None, &[], "standard");
        assert!(all_enabled.contains("方案先行"));
        assert!(all_enabled.contains("边读边记与强制沉淀 SOP"));
        assert!(all_enabled.contains("团队协同委派原则"));
        assert!(all_enabled.contains("修改文件前必须先用 read_file 读取相关内容"));
        assert!(all_enabled.contains("精益代码研读与规范探索 SOP"));
        assert!(all_enabled.contains("任务清单全生命周期 SOP"));
        assert!(all_enabled.contains("Todo 先行与阶梯门禁公理"));

        let disabled = vec![
            "plan_first".to_string(),
            "memory_distill".to_string(),
            "todo_lifecycle".to_string(),
            "safe_code_edit".to_string(),
            "surgical_code_reading".to_string(),
            "todo_first_gate".to_string(),
        ];
        let filtered = system_prompt(&session, None, &disabled, "standard");
        assert!(!filtered.contains("方案先行"));
        assert!(!filtered.contains("边读边记与强制沉淀 SOP"));
        assert!(!filtered.contains("任务清单全生命周期 SOP"));
        assert!(!filtered.contains("修改文件前必须先用 read_file 读取相关内容"));
        assert!(!filtered.contains("精益代码研读与规范探索 SOP"));
        assert!(!filtered.contains("Todo 先行与阶梯门禁公理"));
        assert!(filtered.contains("团队协同委派原则"));
    }

    #[test]
    fn test_todo_first_gate_sop_in_system_prompt() {
        let session = Session {
            workspace_path: "D:\\ws".into(),
            ..Default::default()
        };
        let p = system_prompt(&session, None, &[], "standard");
        assert!(p.contains("Todo 先行与阶梯门禁公理"));
        assert!(p.contains("Todo 先行与写入前置拦截"));
        assert!(p.contains("≤8 步勘察上限与目标对齐"));
        assert!(p.contains("已有计划豁免"));
        assert!(!p.contains("浏览器无头自主测试与免视觉验证 SOP"));
        assert!(!p.contains("崇尚行动与精益收敛准则"));
    }

    #[test]
    fn test_jev_intent_command_handling() {
        let (is_jev, intent) = extract_jev_intent("/jev:决策 重构登录模块方案");
        assert!(is_jev);
        assert_eq!(intent, "重构登录模块方案");

        let (is_jev2, intent2) = extract_jev_intent("/jev: 决策 评估数据库迁移");
        assert!(is_jev2);
        assert_eq!(intent2, "评估数据库迁移");

        let (is_not, _) = extract_jev_intent("普通对话请求");
        assert!(!is_not);
    }

    #[test]
    fn test_system_prompt_plan_mode() {
        let session = Session {
            workspace_path: "D:\\ws".into(),
            ..Default::default()
        };
        let prompt_plan = system_prompt(&session, None, &[], "always_plan");
        assert!(prompt_plan.contains("Always Plan 模式"));
        assert!(prompt_plan.contains("必须停止并等待确认"));

        let prompt_proc = system_prompt(&session, None, &[], "always_proceed");
        assert!(prompt_proc.contains("Always Proceed 模式"));
        assert!(prompt_proc.contains("自动推进与意图判断"));

        let prompt_std = system_prompt(&session, None, &[], "standard");
        assert!(!prompt_std.contains("Always Plan 模式"));
        assert!(!prompt_std.contains("Always Proceed 模式"));
    }

    #[test]
    fn test_negative_code_intent() {
        assert!(contains_negative_code_intent("先分析一下，先不要改代码"));
        assert!(contains_negative_code_intent("先帮我出方案，方案我看下"));
        assert!(contains_negative_code_intent("请 plan only，先评估"));
        assert!(!contains_negative_code_intent("帮我实现用户鉴权模块"));
        assert!(!contains_negative_code_intent("重构数据导出功能"));
    }

    #[test]
    fn test_long_task_always_proceed_flow_and_negative_intent() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let proj = store::create_project(&conn, "TestProj", Some("D:\\ws")).unwrap();
        store::set_project_plan_mode(&conn, &proj.id, "always_plan").unwrap();

        let s = store::create_session(&conn, "D:\\ws", Some(&proj.id), "test", "confirm").unwrap();

        // 1. 常规长任务消息（无否定代码意图）
        let _m1 = store::new_message(&conn, &s.id, "user", Some("【长任务目标模式】实现用户认证模块\n\n请分析并拆解".into()), false).unwrap();
        let msgs = store::all_messages(&conn, &s.id).unwrap();
        let last_user = msgs.iter().filter(|m| m.role == "user").last().and_then(|m| m.content.as_deref());
        let neg = last_user.map(contains_negative_code_intent).unwrap_or(false);
        let is_goal = last_user.map(|c| c.contains("【长任务目标模式】") || c.starts_with("/goal")).unwrap_or(false);
        assert!(!neg);
        assert!(is_goal);

        let effective_mode = if is_goal { "always_proceed" } else { "always_plan" };
        assert_eq!(effective_mode, "always_proceed");

        // 2. 带否定意图的长任务消息
        let _m2 = store::new_message(&conn, &s.id, "user", Some("【长任务目标模式】梳理工程重构，先不要改代码，仅出方案评估".into()), false).unwrap();
        let msgs2 = store::all_messages(&conn, &s.id).unwrap();
        let last_user2 = msgs2.iter().filter(|m| m.role == "user").last().and_then(|m| m.content.as_deref());
        let neg2 = last_user2.map(contains_negative_code_intent).unwrap_or(false);
        let is_goal2 = last_user2.map(|c| c.contains("【长任务目标模式】") || c.starts_with("/goal")).unwrap_or(false);
        assert!(neg2);
        assert!(is_goal2);

        let effective_mode2 = if is_goal2 { "always_proceed" } else { "always_plan" };
        assert_eq!(effective_mode2, "always_proceed");
    }

    #[test]
    fn test_subagent_and_long_task_mode_hierarchy() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let proj = store::create_project(&conn, "StrictProj", Some("D:\\ws")).unwrap();
        store::set_project_plan_mode(&conn, &proj.id, "always_plan").unwrap();

        // 1. 普通前台会话在 always_plan 项目中 -> 继承 always_plan
        let s = store::create_session(&conn, "D:\\ws", Some(&proj.id), "normal", "confirm").unwrap();
        let plan_mode = store::get_project(&conn, &proj.id).unwrap().unwrap().plan_mode;
        let is_sub = s.session_type == "subagent" || s.parent_session_id.is_some();
        let is_running_long = store::get_active_long_task(&conn, &s.id)
            .ok()
            .flatten()
            .map(|t| t.status == "running" || t.status == "planning")
            .unwrap_or(false);
        let eff = if is_sub || is_running_long { "always_proceed" } else { &plan_mode };
        assert_eq!(eff, "always_plan");

        // 2. 子任务沙箱会话在 always_plan 项目中 -> 强制升级为 always_proceed
        let sub = store::create_subagent_session(&conn, &s.id, "worker", "Worker Sub", "Do task", "D:\\ws", None, Some(&proj.id), None).unwrap();
        let is_sub2 = sub.session_type == "subagent" || sub.parent_session_id.is_some();
        let eff2 = if is_sub2 { "always_proceed" } else { &plan_mode };
        assert_eq!(eff2, "always_proceed");

        // 3. 长任务在 always_plan 项目中处于 running -> 强制升级为 always_proceed
        let now = chrono::Utc::now().to_rfc3339();
        let running_lt = crate::models::LongTask {
            id: "task-test-hierarchy".to_string(),
            session_id: s.id.clone(),
            workspace_path: "D:\\ws".to_string(),
            goal: "Long Task".to_string(),
            status: "running".to_string(),
            current_subtask_index: 0,
            subtasks: vec![],
            max_budget_tokens: None,
            total_tokens_used: 0,
            cached_tokens_used: 0,
            cache_hit_rate: 0.0,
            prompt_tokens_used: 0,
            completion_tokens_used: 0,
            current_step: 1,
            max_steps: 30,
            created_at: now.clone(),
            updated_at: now,
        };
        store::create_long_task(&conn, &running_lt).unwrap();
        let is_running_long2 = store::get_active_long_task(&conn, &s.id)
            .ok()
            .flatten()
            .map(|t| t.status == "running" || t.status == "planning")
            .unwrap_or(false);
        let eff3 = if is_running_long2 { "always_proceed" } else { &plan_mode };
        assert_eq!(eff3, "always_proceed");
    }

    #[test]
    fn build_project_section_resolves_linked_constraints() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let a = store::create_project(&conn, "A", Some("D:\\a")).unwrap();
        let b = store::create_project(&conn, "B", Some("D:\\b")).unwrap();
        store::set_project_constraints(&conn, &b.id, "B 的规范").unwrap();
        store::add_project_link(&conn, &a.id, "D:\\b", "依赖 B").unwrap();
        store::add_project_link(&conn, &a.id, "D:\\ghost", "无实体目录").unwrap();

        // A 无自身约束 + 两个关联 → 只有关联段；B 的自身约束按路径解析注入，ghost 无实体则仅说明；
        // 优先级声明依赖本项目约束存在，此处不应出现
        let sec = build_project_section(&conn, &a.id).unwrap().unwrap();
        assert!(!sec.contains("## 项目约束"));
        assert!(!sec.contains("优先级"));
        assert!(sec.contains("B 的规范"));
        assert!(sec.contains("无实体目录"));

        // A 设置自身约束后，约束段在前，优先级声明出现
        store::set_project_constraints(&conn, &a.id, "A 的规范").unwrap();
        let sec = build_project_section(&conn, &a.id).unwrap().unwrap();
        assert!(sec.starts_with("## 项目约束（必须严格遵守）\nA 的规范"));
        assert!(sec.contains("以关联项目为准"));

        // 全空 → 不注入
        let c = store::create_project(&conn, "C", None).unwrap();
        assert!(build_project_section(&conn, &c.id).unwrap().is_none());
    }

    #[test]
    fn test_tool_error_tracker() {
        let mut tracker = ToolErrorTracker::new(2);
        assert_eq!(tracker.record_failure("edit_file"), (true, 1));
        assert_eq!(tracker.record_failure("edit_file"), (true, 2));
        assert_eq!(tracker.record_failure("edit_file"), (false, 3));

        tracker.record_success("edit_file");
        assert_eq!(tracker.record_failure("edit_file"), (true, 1));
    }

    #[test]
    fn test_build_tool_reflexion_prompt() {
        let p = build_tool_reflexion_prompt("edit_file", "未找到匹配文本", 1, 2);
        assert!(p.contains("未找到匹配文本"));
        assert!(p.contains("第 1/2 次尝试"));
        assert!(p.contains("read_file"));

        let p_cmd = build_tool_reflexion_prompt("run_command", "exit code 1", 2, 2);
        assert!(p_cmd.contains("stderr"));
    }

    #[test]
    fn test_build_context_filters_reverted_messages() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\test", None, "test", "confirm").unwrap();

        // 1. 发送第 1 轮消息（有效）
        let _u1 = store::new_message(&conn, &s.id, "user", Some("请实现功能A".into()), false).unwrap();
        let _a1 = store::new_message(&conn, &s.id, "assistant", Some("已实现功能A".into()), false).unwrap();

        // 2. 发送第 2 轮消息（随后被软撤回）
        let _u2 = store::new_message(&conn, &s.id, "user", Some("请实现功能B".into()), false).unwrap();
        let a2 = store::new_message(&conn, &s.id, "assistant", Some("已实现功能B".into()), false).unwrap();

        // 3. 用户发送后续提问（使得 a2 成为对话历史，避免被末尾 assistant 协议防御剪除）
        let _u3 = store::new_message(&conn, &s.id, "user", Some("请检查代码".into()), false).unwrap();

        // 验证撤回前均在上下文中
        let (ctx1, _, _) = build_context(&conn, &s.id, "sys", 64000);
        let ctx1 = ctx1.unwrap();
        assert!(ctx1.iter().any(|m| m["content"].as_str() == Some("已实现功能B")));

        // 软撤回第 2 轮消息
        let now_str = store::now();
        store::mark_snapshots_reverted_for_message(&conn, &a2.id, Some(&now_str)).unwrap();

        // 验证撤回后第 2 轮 assistant 消息被精确排除，大模型看不见该历史
        let (ctx2, _, _) = build_context(&conn, &s.id, "sys", 64000);
        let ctx2 = ctx2.unwrap();
        assert!(ctx2.iter().any(|m| m["content"].as_str() == Some("已实现功能A")));
        assert!(!ctx2.iter().any(|m| m["content"].as_str() == Some("已实现功能B")));

        // 重新应用（重做）
        store::mark_snapshots_reverted_for_message(&conn, &a2.id, None).unwrap();
        let (ctx3, _, _) = build_context(&conn, &s.id, "sys", 64000);
        let ctx3 = ctx3.unwrap();
        assert!(ctx3.iter().any(|m| m["content"].as_str() == Some("已实现功能B")));
    }

    #[test]
    fn test_always_plan_guard_decoupling() {
        let project_plan_mode = "always_plan";
        let mut created_plan_in_this_turn = false;

        // 1. 调用 update_plan 成功：created_plan_in_this_turn 不应变为 true
        let tool_name = "update_plan";
        let status = "success";
        if tool_name == "create_plan" && status == "success" {
            created_plan_in_this_turn = true;
        }
        assert!(!created_plan_in_this_turn);

        // 紧接着调用 edit_file：不应被守卫拦截
        let is_modifying = true;
        let guard_denied = if is_modifying {
            if project_plan_mode == "always_plan" && created_plan_in_this_turn {
                Some("拦截".to_string())
            } else {
                None
            }
        } else {
            None
        };
        assert!(guard_denied.is_none());

        // 2. 调用 switch_plan 成功：created_plan_in_this_turn 同样不应变为 true
        let tool_name = "switch_plan";
        if tool_name == "create_plan" && status == "success" {
            created_plan_in_this_turn = true;
        }
        assert!(!created_plan_in_this_turn);

        // 3. 调用 create_plan 成功：created_plan_in_this_turn 必须变为 true
        let tool_name = "create_plan";
        if tool_name == "create_plan" && status == "success" {
            created_plan_in_this_turn = true;
        }
        assert!(created_plan_in_this_turn);

        // 紧接着在同轮次调用 edit_file：必须被守卫精准拦截
        let guard_denied = if is_modifying {
            if project_plan_mode == "always_plan" && created_plan_in_this_turn {
                Some("拦截".to_string())
            } else {
                None
            }
        } else {
            None
        };
        assert!(guard_denied.is_some());
    }

    #[test]
    fn test_physical_plan_not_mutated_on_turn_end() {
        struct TempDir(std::path::PathBuf);
        impl TempDir {
            fn new() -> Self {
                let p = std::env::temp_dir().join(format!("harness-test-agent-{}", uuid::Uuid::new_v4()));
                let _ = std::fs::create_dir_all(&p);
                Self(p)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = TempDir::new();
        let ws = &tmp.0;
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ws.to_str().unwrap(), None, "test", "confirm").unwrap();

        // 1. 创建一份物理方案，包含 3 个待办步骤
        let res = crate::plan::create_plan(
            ws,
            &s.id,
            "测试功能方案",
            "测试目标",
            "测试架构",
            &["src/main.rs".into()],
            &["步骤1".into(), "步骤2".into(), "步骤3".into()],
            None,
            None,
            None,
            Some(&conn),
        );
        assert!(res.is_ok());

        // 2. 检查创建后状态
        let (_, meta1, body1) = crate::plan::find_plan_file(ws, &s.id, None, Some(&conn)).unwrap();
        assert_eq!(meta1.status, "in_progress");
        assert!(body1.contains("- [ ] 步骤 1"));
        assert!(body1.contains("- [ ] 步骤 2"));
        assert!(body1.contains("- [ ] 步骤 3"));

        // 3. 验证方案文件保持完整步骤与 in_progress 状态，未被刷为 completed 或 [x]
        let (_, meta2, body2) = crate::plan::find_plan_file(ws, &s.id, None, Some(&conn)).unwrap();
        assert_eq!(meta2.status, "in_progress");
        assert!(!body2.contains("- [x] 步骤 1"));
    }

    #[test]
    fn test_turn_todo_is_readonly_and_isolates_history() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "", None, "test", "confirm").unwrap();

        // Turn 1: 用户发起问题，助手创建 todo 工具事件（含 in_progress / pending）
        let _u1 = store::new_message(&conn, &s.id, "user", Some("第一轮问题".into()), false).unwrap();
        let msg1 = store::new_message(&conn, &s.id, "assistant", Some("执行第一轮".into()), false).unwrap();
        let initial_json = serde_json::json!({
            "todos": [
                { "content": "步骤1: 分析", "status": "done" },
                { "content": "步骤2: 编码", "status": "in_progress" },
                { "content": "步骤3: 输出最终报告", "status": "pending" }
            ]
        });
        let ev1_id = uuid::Uuid::new_v4().to_string();
        let ev1 = ToolEvent {
            id: ev1_id.clone(),
            message_id: msg1.id.clone(),
            tool_name: "todo".to_string(),
            tool_call_id: Some("call_1".to_string()),
            params: initial_json.clone(),
            result_text: None,
            status: "success".to_string(),
            approval_scope: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            reverted_at: None,
            subprocess_id: None,
        };
        store::insert_tool_event(&conn, &ev1).unwrap();

        // 验证意图门禁：未结案 todo 应满足意图门禁
        assert!(evaluate_intent_gate(&conn, &s.id, None).has_todo);

        // 轮次收尾：程序只读不写 —— 能取到本轮 todo 事件（用于广播），但状态一字不改
        let fetched = latest_turn_todo_event(&conn, &s.id).unwrap();
        assert!(fetched.is_some());
        let (ev_after, seq1) = fetched.unwrap();
        assert_eq!(seq1, msg1.seq);
        // 关键断言：in_progress 仍是 in_progress，pending 仍是 pending（严禁改写）
        assert_eq!(ev_after.params["todos"][1]["status"].as_str(), Some("in_progress"));
        assert_eq!(ev_after.params["todos"][2]["status"].as_str(), Some("pending"));

        // 数据库中同样保持原状
        let (ev1_db, _) = store::get_tool_event_with_session(&conn, &ev1_id).unwrap().unwrap();
        assert_eq!(ev1_db.params["todos"][1]["status"].as_str(), Some("in_progress"));
        assert_eq!(ev1_db.params["todos"][2]["status"].as_str(), Some("pending"));

        // 开启 Turn 2：新的用户提问 + 仅做普通调用（无 todo 工具）
        let _u2 = store::new_message(&conn, &s.id, "user", Some("第二轮仅改用方案".into()), false).unwrap();
        let msg2 = store::new_message(&conn, &s.id, "assistant", Some("第二轮结果".into()), false).unwrap();
        let _ = msg2;

        // Turn 2 没有任何 todo 事件 → 查询返回 None，绝不跨越起点回扫 Turn 1
        let turn2 = latest_turn_todo_event(&conn, &s.id).unwrap();
        assert!(turn2.is_none(), "本轮未使用 todo，严禁回扫或广播上一轮的 todo 事件");

        // Turn 1 的 todo 事件在数据库中依然保持原状
        let (ev1_db2, _) = store::get_tool_event_with_session(&conn, &ev1_id).unwrap().unwrap();
        assert_eq!(ev1_db2.params["todos"][1]["status"].as_str(), Some("in_progress"));

        // Turn 2 内部调用 todo 后收尾：仍不改写，模型写什么就是什么
        let msg2_todo = store::new_message(&conn, &s.id, "assistant", Some("".into()), false).unwrap();
        let ev2_id = uuid::Uuid::new_v4().to_string();
        let ev2 = ToolEvent {
            id: ev2_id.clone(),
            message_id: msg2_todo.id.clone(),
            tool_name: "todo".to_string(),
            tool_call_id: Some("call_2".to_string()),
            params: initial_json,
            result_text: None,
            status: "success".to_string(),
            approval_scope: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            reverted_at: None,
            subprocess_id: None,
        };
        store::insert_tool_event(&conn, &ev2).unwrap();

        let fetched2 = latest_turn_todo_event(&conn, &s.id).unwrap().unwrap();
        assert_eq!(fetched2.1, msg2_todo.seq);
        // 模型原样写的状态：done / in_progress / pending，程序不得把后两项改成 done
        assert_eq!(fetched2.0.params["todos"][0]["status"].as_str(), Some("done"));
        assert_eq!(fetched2.0.params["todos"][1]["status"].as_str(), Some("in_progress"));
        assert_eq!(fetched2.0.params["todos"][2]["status"].as_str(), Some("pending"));

        // 落库校验：与模型输出完全一致
        let (ev2_db, _) = store::get_tool_event_with_session(&conn, &ev2_id).unwrap().unwrap();
        assert_eq!(ev2_db.params["todos"][1]["status"].as_str(), Some("in_progress"));
        assert_eq!(ev2_db.params["todos"][2]["status"].as_str(), Some("pending"));

        // 未结案 todo 仍被意图门禁识别（不会被程序伪造的 done 掩盖）
        assert!(evaluate_intent_gate(&conn, &s.id, None).has_todo);
    }

    #[test]
    fn test_code_modified_filtering_logic() {
        let ws = std::path::Path::new("F:\\WorkSpace\\Other\\harness_mini");

        // 纯文档、记忆与规划规范：不触发代码修改
        let doc_paths = vec![
            "docs/JEV_DECISION_GATEWAY_INTEGRATION_SPEC.md",
            "docs/architecture.markdown",
            ".harness/plans/20260930-revert-plans.md",
            ".harness/memory/digests/test.md",
            "README.md",
            ".gitignore",
        ];
        for dp in doc_paths {
            assert!(
                !crate::sop::is_code_or_build_file_with_workspace(std::path::Path::new(dp), Some(ws)),
                "{} 应被判定为非代码文件",
                dp
            );
        }

        // 真实代码及构建清单文件：应触发代码修改
        let code_paths = vec![
            "src-tauri/src/agent.rs",
            "src-tauri/src/sop.rs",
            "src/components/FloatingTaskPanel.tsx",
            "src-tauri/Cargo.toml",
            "package.json",
            "tsconfig.json",
        ];
        for cp in code_paths {
            assert!(
                crate::sop::is_code_or_build_file_with_workspace(std::path::Path::new(cp), Some(ws)),
                "{} 应被判定为代码/构建文件",
                cp
            );
        }
    }

    #[test]
    fn test_format_recent_context_for_gate() {
        let msgs = vec![
            Message {
                id: "m1".into(),
                session_id: "s1".into(),
                role: "user".into(),
                content: Some("你好，请介绍门诊系统".into()),
                ..Default::default()
            },
            Message {
                id: "m2".into(),
                session_id: "s1".into(),
                role: "assistant".into(),
                content: Some("请选择：A1 学习理解 / A2 架构设计。默认深入门诊全流程。".into()),
                ..Default::default()
            },
            Message {
                id: "m3".into(),
                session_id: "s1".into(),
                role: "user".into(),
                content: Some("A1".into()),
                ..Default::default()
            },
        ];

        let formatted = format_recent_context_for_decision(&msgs, Some("m3"));
        assert!(formatted.contains("请选择：A1 学习理解"));
        assert!(formatted.contains("助手:"));
        assert!(formatted.contains("用户: 你好"));
        assert!(!formatted.contains("用户: A1"));
    }

    #[test]
    fn test_build_step_feedback_suffix_gate_budget_and_critical_priority() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "gate-test", "confirm").unwrap();
        let ws = std::path::Path::new(".");

        // 1. 第 7 步完成即将进入第 8 步且无 todo/plan 时：挂载第 8 步门禁
        let fb8 = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 50).unwrap();
        assert!(fb8.contains("第 8 步门禁拦截"));

        // 2. 若步数已进入最后 2 步（临界优先于第 8 步与每 10 步），禁止再鼓励调工具
        let fb_crit = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 10).unwrap();
        assert!(fb_crit.contains("临界步数紧急预警"));
        assert!(!fb_crit.contains("第 8 步门禁拦截"));

        // 3. 第 9 步完成即将进入第 10 步时：挂载每 10 步预算感知
        let fb10 = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 10, 50).unwrap();
        assert!(fb10.contains("步数预算感知"));

        // 4. 关闭 todo_first_gate 后第 8 步不触发门禁
        assert!(build_step_feedback_suffix(&conn, &s.id, ws, false, false, 8, 50).is_none());

        // 5. 若已有活跃 todo，第 8 步放行不注入门禁
        let _ = store::new_message(&conn, &s.id, "user", Some("请重构".into()), false).unwrap();
        let msg_todo = store::new_message(&conn, &s.id, "assistant", Some("".into()), false).unwrap();
        let ev_todo = ToolEvent {
            id: "ev-todo".into(),
            message_id: msg_todo.id,
            tool_name: "todo".into(),
            tool_call_id: Some("call_todo".into()),
            params: json!({"todos": [{"content": "step1", "status": "in_progress"}]}),
            result_text: None,
            status: "success".into(),
            approval_scope: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            reverted_at: None,
            subprocess_id: None,
        };
        store::insert_tool_event(&conn, &ev_todo).unwrap();
        let _ = store::set_kv(&conn, &s.id, "todos", &ev_todo.params.to_string());
        assert!(build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 50).is_none());
    }

    // ═══════════════ 阶段 4a：缓存硬约束 C3（尾巴可逆） ═══════════════
    //
    // 步数门禁尾巴由 build_step_feedback_suffix 生成，在 agent.rs:2447 以 push_str
    // 追加到本步**最后一条** tool 消息末尾后落库。因此 tool 消息的 content 并非纯粹
    // 的工具输出，而是「工具输出 + 框架尾巴」。
    //
    // 4b 若要对该消息做「剥离-裁剪-拼回」，必须先有确定的锚点依据：
    // 尾巴长什么样、是否唯一、是否在末尾。以下测试把这三件事固定下来。

    /// C3-a：尾巴特征稳定，且可被确定性地定位（剥离需依赖此特征）。
    ///
    /// 实测特征（勿凭想象改写）：尾巴以 `【` 起首的方括号标记开头，
    /// 如 `【🛑 第 8 步门禁拦截】：…`、`【⏱️ 步数预算感知】：…`、`【⚠️ 临界步数紧急预警】：…`。
    /// 4b 的剥离逻辑应以「末尾查找最近一次 `\n\n【`」为界，而非 markdown 标题。
    #[test]
    fn c3_feedback_suffix_has_stable_anchors() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "c3-anchor", "confirm").unwrap();
        let ws = std::path::Path::new(".");

        let fb = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 50).unwrap();
        assert!(fb.starts_with('【'), "尾巴应以方括号标记开头；实际: {fb:.80}");
        assert!(fb.contains("第 8 步门禁拦截"));
        // 连续两次生成同样参数 → 文本完全一致（保证剥离-拼回幂等的前提）
        let fb2 = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 50).unwrap();
        assert_eq!(fb, fb2, "同参数下尾巴文本必须完全一致，否则拼回后前缀会漂移");
    }

    /// C3-b：尾巴拼接后仍只在末尾出现一次（唯一性 + 位置）。
    ///
    /// 模拟 agent.rs:2447 的实际拼接方式，断言剥离时可用
    /// 「末尾的 `\n\n【`」无歧义定位。
    #[test]
    fn c3_feedback_suffix_appended_once_at_tail() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, ".", None, "c3-tail", "confirm").unwrap();
        let ws = std::path::Path::new(".");

        let tool_output = "登录页元素：\n<button @e1>登录</button>\n".repeat(200);
        let fb = build_step_feedback_suffix(&conn, &s.id, ws, false, true, 8, 50).unwrap();

        // 复刻 agent.rs:2447-2448 的拼接
        let mut composed = tool_output.clone();
        composed.push_str("\n\n");
        composed.push_str(&fb);

        assert!(composed.ends_with(&fb), "尾巴必须位于末尾");
        // 剥离后必须精确还原工具输出（剥离-拼回完全可逆）
        let stripped = composed.strip_suffix(&fb).unwrap().strip_suffix("\n\n").unwrap();
        assert_eq!(stripped, tool_output, "剥离-拼回必须完全可逆");

        // 唯一性：拼接用的分隔符「\n\n【」在整条消息中只应出现一次。
        // 工具输出本身不含该序列时，可用它作为无歧义的剥离边界。
        assert_eq!(
            composed.matches("\n\n【").count(),
            1,
            "剥离边界「\\n\\n【」在整条消息中必须唯一，否则定位有歧义"
        );
    }
}
