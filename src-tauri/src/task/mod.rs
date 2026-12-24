pub mod loop_runner;
pub mod memory;
pub mod planner;
pub mod verifier;

pub use loop_runner::run_task_loop;
pub use memory::{build_working_memory_block, safe_truncate};
pub use planner::{decompose_goal, replan_subtasks};
pub use verifier::{create_git_snapshot, execute_verify_command};

use crate::agent;
use crate::models::{LongTask, TaskCheckpoint, TaskSubItem};
use crate::store;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use parking_lot::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonControlSignal {
    Running,
    Pause { reason: Option<String> },
    Cancel { reason: Option<String> },
    Complete { summary: Option<String>, evidence: Option<String> },
}

static TASK_CONTROLS: Mutex<Option<HashMap<String, watch::Sender<DaemonControlSignal>>>> = Mutex::new(None);

pub fn send_control_signal(task_id: &str, signal: DaemonControlSignal) {
    let mut map = TASK_CONTROLS.lock();
    let controls = map.get_or_insert_with(HashMap::new);
    if let Some(tx) = controls.get(task_id) {
        let _ = tx.send(signal);
    }
}

pub fn set_control(task_id: &str, stop_val: bool) {
    if stop_val {
        send_control_signal(task_id, DaemonControlSignal::Pause { reason: None });
    } else {
        send_control_signal(task_id, DaemonControlSignal::Running);
    }
}

pub fn get_next_subtask_index(task: &LongTask) -> Option<usize> {
    if let Some(idx) = task.subtasks.iter().position(|s| s.status == "running" || s.status == "verifying" || s.status == "in_progress") {
        return Some(idx);
    }
    if let Some(idx) = task.subtasks.iter().position(|s| s.status != "completed" && s.status != "skipped") {
        return Some(idx);
    }
    None
}

pub(crate) fn register_control(task_id: &str) -> watch::Receiver<DaemonControlSignal> {
    let mut map = TASK_CONTROLS.lock();
    let controls = map.get_or_insert_with(HashMap::new);
    let (tx, rx) = watch::channel(DaemonControlSignal::Running);
    controls.insert(task_id.to_string(), tx);
    rx
}

pub(crate) fn remove_control(task_id: &str) {
    let mut map = TASK_CONTROLS.lock();
    if let Some(controls) = map.as_mut() {
        controls.remove(task_id);
    }
}

/// 应用启动时收敛未正常退出的孤儿任务
pub fn recover_orphaned_tasks(conn: &rusqlite::Connection) -> Result<usize, String> {
    let now = store::now();
    let n = conn
        .execute(
            "UPDATE long_tasks SET status = 'interrupted', updated_at = ?1 WHERE status IN ('running', 'planning')",
            rusqlite::params![now],
        )
        .map_err(|e| format!("清理孤儿长任务失败: {e}"))?;
    Ok(n)
}

/// 静默退役旧长任务：仅终止其守护进程并落库为 cancelled，**绝不动主会话的 run**。
///
/// ## 为什么不能复用 [`cancel_long_task`]（2026-12-23 修复）
/// `cancel_long_task` 内部会调用 `agent::stop_session_ext(app, &session_id, true)`，
/// 级联 abort 主会话当前 run 及其所有在飞子 Agent。
///
/// 但本函数的使用场景是「模型在**自己的 run 里**调用 `control_long_task(start)` 来切换长任务」，
/// 此时 abort 的正是执行该工具的那个 run 本身 —— 形成**自杀式中断**。
/// 实证（会话 2862f0af…）：旧长任务被 takeover 时 `runs.status=cancelled, duration_ms=0`，
/// 模型思考被打断，随后守护进程注入自治脉冲，用户看到「提示突然出现 + 思考消失 + 从零重来」。
///
/// 因此接管路径只做三件事：发 Cancel 信号让旧守护进程退出 → 改 DB 状态 → 广播 task:update。
/// 不发 `run:status=idle`（避免前端误判运行态），不调 `stop_session_ext`（保住在飞 run 与子任务）。
fn retire_long_task_quietly(app: &AppHandle, task_id: &str) {
    send_control_signal(task_id, DaemonControlSignal::Cancel { reason: Some("被新的长任务接管".into()) });
    let state = app.state::<crate::AppState>();
    let updated = state.with_task_db(task_id, |conn| {
        let mut t = store::get_long_task(conn, task_id)?.ok_or_else(|| "长任务不存在".to_string())?;
        if t.status != "completed" && t.status != "cancelled" {
            t.status = "cancelled".to_string();
            t.updated_at = store::now();
            store::update_long_task(conn, &t)?;
        }
        Ok(t)
    });
    if let Ok(t) = updated {
        // 诊断留痕：谁被谁接管了。这是「模型重复 start 导致自我切换」的证据锚点 ——
        // 历史上该路径还会顺带 abort 主会话 run（自杀式中断），现已改为静默接管。
        let _ = state.with_session_db(&t.session_id, |conn| {
            store::push_diag(
                conn,
                &t.session_id,
                None,
                store::diag_kind::TASK_TAKEOVER,
                store::diag_severity::WARN,
                serde_json::json!({
                    "retiredTaskId": task_id,
                    "retiredGoal": t.goal,
                    "retiredStatus": t.status,
                    "retiredStep": t.current_step,
                    "note": "旧长任务被新长任务静默接管（仅改状态，不中止主会话 run）",
                }),
            );
            Ok::<(), String>(())
        });
        let _ = app.emit("task:update", &t);
    }
}

/// 启动新的长任务（主会话单轨自治推进 + 后台守护进程控制）
pub fn start_long_task(
    app: AppHandle,
    session_id: String,
    goal: String,
    max_budget_tokens: Option<u64>,
) -> Result<LongTask, String> {
    let state = app.state::<crate::AppState>();

    // 若当前会话已有正在运行或挂起的长任务，静默退役旧任务守护；终态任务（completed/cancelled）绝不误杀。
    // ⚠️ 必须用 retire_long_task_quietly 而非 cancel_long_task：后者会 stop_session_ext 掉
    // 主会话当前 run —— 而本函数常常正是在那个 run 内部（control_long_task 工具）被调用的，
    // 会把自己中止掉（2026-12-23 修复：自杀式中断根因）。
    if let Ok(Some(old_active)) = get_active_task(&app, &session_id) {
        if old_active.status == "running" || old_active.status == "planning" || old_active.status == "paused" {
            retire_long_task_quietly(&app, &old_active.id);
        }
    }

    let (workspace_path, task_id, long_task_max_steps) = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let s = store::get_session(&db, &session_id)?
            .ok_or_else(|| "会话不存在".to_string())?;
        let tid = format!("task-{}", uuid::Uuid::new_v4().simple());
        let settings = store::get_settings_with_secrets(&db, &master).unwrap_or_default();
        let limit = settings.max_steps.max(1) as usize;
        (s.workspace_path, tid, limit)
    };

    let trimmed_goal = goal.trim();
    let is_generic = trimmed_goal.is_empty()
        || trimmed_goal == "确认"
        || trimmed_goal == "开始"
        || trimmed_goal == "执行"
        || trimmed_goal == "开始执行"
        || trimmed_goal == "执行计划"
        || trimmed_goal == "推进"
        || trimmed_goal == "继续";

    let effective_goal = if is_generic {
        let ws = std::path::Path::new(&workspace_path);
        let plan_title = state.with_session_db(&session_id, |conn| {
            Ok(crate::plan::find_plan_file(ws, &session_id, None, Some(conn)).map(|(_, m, _)| m.title))
        }).unwrap_or(None);
        if let Some(t) = plan_title {
            format!("执行任务方案【{}】", t)
        } else if trimmed_goal.is_empty() {
            "自主推进当前任务目标".to_string()
        } else {
            trimmed_goal.to_string()
        }
    } else {
        trimmed_goal.to_string()
    };

    let now = store::now();
    let task = LongTask {
        id: task_id.clone(),
        session_id: session_id.clone(),
        workspace_path,
        goal: effective_goal.clone(),
        status: "running".to_string(),
        current_subtask_index: 0,
        subtasks: vec![],
        max_budget_tokens,
        total_tokens_used: 0,
        cached_tokens_used: 0,
        cache_hit_rate: 0.0,
        prompt_tokens_used: 0,
        completion_tokens_used: 0,
        current_step: 1,
        max_steps: long_task_max_steps.max(50),
        created_at: now.clone(),
        updated_at: now,
    };

    let user_msg = state.with_session_db(&session_id, |conn| {
        // 步骤11：长任务与消息路由到会话专属库（无 bundle 时回落 catalog）
        store::create_long_task(conn, &task)?;
        let prompt_text = format!(
            "🎯 **启动长任务自治推进模式**\n\n            **总目标**：{}\n\n            【长任务自主协同准则】：\n            1. 当前会话已进入后台守护进程驱动的长任务模式，主会话享有全量历史上下文与单轨决策权；\n            2. 请依据前文完整的工程全貌与盘点结论，直接思考并展开第一阶段工作；\n            3. 【严格防 Token 膨胀机制】：若涉及大范围文件探索、具体代码编写、测试调试等重度施工，**请务必调用 `spawn_subagent` 委派给独立子沙箱执行**，主会话只接收交付工件摘要；\n            4. 当全部目标已彻底完成并通过自检验收后，请在回复末尾明确输出 `🎯 **长任务全部目标达成**`，守护进程将自动结案；\n            5. 【严禁重复启动】：长任务已由系统启动完毕，**严禁再次调用 `control_long_task(action:\"start\")`**（该操作会切换长任务并打断当前推理）。若需暂停或结案，只会用到 `pause` / `complete`。",
            effective_goal
        );
        store::new_message(conn, &session_id, "user", Some(prompt_text), false)
    })?;
    let user_msg_id = {
        let _ = app.emit("message:final", &user_msg);
        user_msg.id
    };

    let _ = app.emit("task:update", &task);

    // 立即启动主会话 Agent 轮次推进！
    agent::spawn_session_task(app.clone(), session_id.clone(), Some(user_msg_id));

    let rx = register_control(&task_id);
    let app_clone = app.clone();
    let task_clone = task.clone();

    tauri::async_runtime::spawn(async move {
        run_task_loop(app_clone, task_clone, rx).await;
    });

    Ok(task)
}

/// 暂停长任务（微秒级非阻塞暂停）
pub fn pause_long_task(app: &AppHandle, task_id: &str) -> Result<(), String> {
    send_control_signal(task_id, DaemonControlSignal::Pause { reason: None });
    let state = app.state::<crate::AppState>();
    let session_id = {
        state.with_task_db(task_id, |conn| {
            let mut task = store::get_long_task(conn, task_id)?.ok_or("长任务不存在")?;
            task.status = "paused".to_string();
            task.updated_at = store::now();
            store::update_long_task(conn, &task)?;
            Ok(task.session_id)
        })?
    };

    // 级联非阻塞停止主会话及其实时运行的子任务
    agent::stop_session_ext(app, &session_id, true);

    crate::emit_event(
        app,
        "run:status",
        &serde_json::json!({
            "sessionId": &session_id,
            "status": "idle"
        }),
    );
    if let Ok(Some(task)) = state.with_task_db(task_id, |conn| store::get_long_task(conn, task_id)) {
        let _ = app.emit("task:update", &task);
    }
    Ok(())
}

/// 恢复长任务执行
pub fn resume_long_task(app: &AppHandle, task_id: &str) -> Result<LongTask, String> {
    let state = app.state::<crate::AppState>();
    let task = state.with_task_db(task_id, |conn| {
        let mut t = store::get_long_task(conn, task_id)?.ok_or("长任务不存在")?;
        t.status = "running".to_string();
        t.updated_at = store::now();
        store::update_long_task(conn, &t)?;
        Ok(t)
    })?;

    let _ = app.emit("task:update", &task);
    let rx = register_control(task_id);
    let app_clone = app.clone();
    let task_clone = task.clone();

    // 重新拉起守护推进循环
    tauri::async_runtime::spawn(async move {
        run_task_loop(app_clone, task_clone, rx).await;
    });

    // 恢复主会话推进
    let _ = agent::continue_turn_autonomous(app, &task.session_id);

    Ok(task)
}

/// 终止/取消长任务
pub fn cancel_long_task(app: &AppHandle, task_id: &str) -> Result<(), String> {
    send_control_signal(task_id, DaemonControlSignal::Cancel { reason: None });
    let state = app.state::<crate::AppState>();
    let session_id = {
        state.with_task_db(task_id, |conn| {
            let mut task = store::get_long_task(conn, task_id)?.ok_or("长任务不存在")?;
            task.status = "cancelled".to_string();
            task.updated_at = store::now();
            store::update_long_task(conn, &task)?;
            Ok(task.session_id)
        })?
    };

    agent::stop_session_ext(app, &session_id, true);

    crate::emit_event(
        app,
        "run:status",
        &serde_json::json!({
            "sessionId": &session_id,
            "status": "idle"
        }),
    );
    if let Ok(Some(task)) = state.with_task_db(task_id, |conn| store::get_long_task(conn, task_id)) {
        let _ = app.emit("task:update", &task);
    }
    Ok(())
}

/// 宣告完成长任务（支持 Agent 自主裁决或系统结案）
pub fn complete_long_task(
    app: &AppHandle,
    task_id: &str,
    summary: Option<&str>,
    evidence: Option<&str>,
) -> Result<LongTask, String> {
    send_control_signal(task_id, DaemonControlSignal::Complete {
        summary: summary.map(|s| s.to_string()),
        evidence: evidence.map(|e| e.to_string()),
    });
    let state = app.state::<crate::AppState>();
    let (task, cp_opt) = state.with_task_db(task_id, |conn| {
        let mut t = store::get_long_task(conn, task_id)?.ok_or("长任务不存在")?;
        t.status = "completed".to_string();
        t.updated_at = store::now();

        for sub in &mut t.subtasks {
            if sub.status != "completed" && sub.status != "skipped" {
                sub.status = "completed".to_string();
                if sub.summary.is_none() {
                    sub.summary = summary.map(|s| s.to_string());
                }
                sub.error = None;
            }
        }
        store::update_long_task(conn, &t)?;

        let summary_text = summary.unwrap_or("长任务全部目标达成并由智能体通过实测验收");
        let evidence_text = evidence.unwrap_or("已在现场通过测试与自检验证");
        let cp = TaskCheckpoint {
            id: format!("cp-{}", uuid::Uuid::new_v4().simple()),
            task_id: t.id.clone(),
            step_number: t.current_step.max(1),
            subtask_id: None,
            status: "completed".to_string(),
            summary: summary_text.to_string(),
            working_memory: format!("【长任务结案报告】\n总目标：{}\n结论摘要：{}\n验收证据：{}", t.goal, summary_text, evidence_text),
            git_commit_hash: None,
            created_at: store::now(),
        };
        let _ = store::save_task_checkpoint(conn, &cp);

        let ws = std::path::PathBuf::from(&t.workspace_path);
        if let Some((_, meta, _)) = crate::plan::find_plan_file(&ws, &t.session_id, None, Some(conn)) {
            let _ = crate::plan::update_plan(
                &ws,
                &t.session_id,
                Some(&meta.id),
                summary_text,
                Some("completed"),
                None,
                None,
                None,
                None,
                None,
                Some(conn),
            );
        }

        Ok((t, Some(cp)))
    })?;

    if let Some(cp) = cp_opt {
        let _ = app.emit("task:checkpoint", &cp);
    }
    let _ = app.emit("task:update", &task);
    crate::plan::emit_board_updated(app, &state, &task.session_id);
    Ok(task)
}

/// 由会话 ID 宣告完成当前活跃的长任务
pub fn complete_long_task_by_session(
    app: &AppHandle,
    session_id: &str,
    summary: Option<&str>,
    evidence: Option<&str>,
) -> Result<LongTask, String> {
    let task = get_active_task(app, session_id)?
        .ok_or_else(|| "当前会话未找到活跃的长任务守护进程".to_string())?;
    complete_long_task(app, &task.id, summary, evidence)
}

/// 由会话 ID 暂停当前活跃的长任务
pub fn pause_long_task_by_session(
    app: &AppHandle,
    session_id: &str,
    _reason: Option<&str>,
) -> Result<(), String> {
    let task = get_active_task(app, session_id)?
        .ok_or_else(|| "当前会话未找到活跃的长任务守护进程".to_string())?;
    pause_long_task(app, &task.id)
}

/// 由会话 ID 终止当前活跃的长任务
pub fn cancel_long_task_by_session(
    app: &AppHandle,
    session_id: &str,
    _reason: Option<&str>,
) -> Result<(), String> {
    let task = get_active_task(app, session_id)?
        .ok_or_else(|| "当前会话未找到活跃的长任务守护进程".to_string())?;
    cancel_long_task(app, &task.id)
}

/// 获取会话当前活跃长任务
pub fn get_active_task(app: &AppHandle, session_id: &str) -> Result<Option<LongTask>, String> {
    let state = app.state::<crate::AppState>();
    state.with_session_db(session_id, |conn| store::get_active_long_task(conn, session_id))
}

/// 列出任务的所有检查点
pub fn list_task_checkpoints(app: &AppHandle, task_id: &str) -> Result<Vec<TaskCheckpoint>, String> {
    let state = app.state::<crate::AppState>();
    state.with_task_db(task_id, |conn| store::list_task_checkpoints(conn, task_id))
}

/// 回退到指定检查点
pub fn rollback_to_checkpoint(app: &AppHandle, checkpoint_id: &str) -> Result<LongTask, String> {
    let state = app.state::<crate::AppState>();
    // 检查点表按 task_id 归属会话库：先由 checkpoint 反查 task（catalog 优先，迁移后扫描分库）
    let (mut task, cp) = {
        let found = find_checkpoint_anywhere(&state, checkpoint_id)?
            .ok_or_else(|| "未找到指定的检查点".to_string())?;
        let task = state.with_task_db(&found.task_id, |conn| {
            store::get_long_task(conn, &found.task_id)?.ok_or_else(|| "关联的长任务不存在".to_string())
        })?;
        (task, found)
    };

    let _ = pause_long_task(app, &task.id);

    task.current_subtask_index = cp.step_number.saturating_sub(1);
    task.status = "paused".to_string();
    task.updated_at = store::now();

    for i in task.current_subtask_index..task.subtasks.len() {
        task.subtasks[i].status = "pending".to_string();
        task.subtasks[i].summary = None;
        task.subtasks[i].error = None;
        task.subtasks[i].verify_output = None;
    }

    state.with_task_db(&task.id, |conn| {
        let _ = conn.execute(
            "DELETE FROM task_checkpoints WHERE task_id = ?1 AND step_number > ?2",
            rusqlite::params![task.id, cp.step_number as i64],
        );
        store::update_long_task(conn, &task)?;
        Ok(())
    })?;

    let _ = app.emit("task:update", &task);
    Ok(task)
}

/// 在 catalog 与物理分库中查找指定检查点（rollback 入口的跨库定位）
fn find_checkpoint_anywhere(
    state: &crate::AppState,
    checkpoint_id: &str,
) -> Result<Option<TaskCheckpoint>, String> {
    // 1) catalog（未迁移数据）
    {
        let db = state.db.lock();
        if let Ok(Some(cp)) = query_checkpoint(&db, checkpoint_id) {
            return Ok(Some(cp));
        }
    }
    // 2) 活跃连接池
    for sid in state.session_pool.active_session_ids() {
        if let Ok(Some(cp)) = state.with_session_db(&sid, |conn| query_checkpoint(conn, checkpoint_id)) {
            return Ok(Some(cp));
        }
    }
    // 3) sessions/ 物理分库扫描
    let data_dir_opt = state.data_dir.lock().clone();
    if let Some(ref data_dir) = data_dir_opt {
        if let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) {
            for entry in entries.flatten() {
                let sid = entry.file_name().to_string_lossy().to_string();
                if let Ok(Some(cp)) = state.with_session_db(&sid, |conn| query_checkpoint(conn, checkpoint_id)) {
                    return Ok(Some(cp));
                }
            }
        }
    }
    Ok(None)
}

fn query_checkpoint(
    conn: &rusqlite::Connection,
    checkpoint_id: &str,
) -> Result<Option<TaskCheckpoint>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, task_id, step_number, subtask_id, status, summary, working_memory, git_commit_hash, created_at
             FROM task_checkpoints WHERE id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let cp = stmt
        .query_row(rusqlite::params![checkpoint_id], |r| {
            let step_num: i64 = r.get(2)?;
            Ok(TaskCheckpoint {
                id: r.get(0)?,
                task_id: r.get(1)?,
                step_number: step_num as usize,
                subtask_id: r.get(3)?,
                status: r.get(4)?,
                summary: r.get(5)?,
                working_memory: r.get(6)?,
                git_commit_hash: r.get(7)?,
                created_at: r.get(8)?,
            })
        })
        .optional()
        .map_err(|e| format!("查询检查点失败: {e}"))?;
    Ok(cp)
}

/// 更新待执行的子任务清单
pub fn update_task_subtasks(
    app: &AppHandle,
    task_id: &str,
    subtasks: Vec<TaskSubItem>,
) -> Result<LongTask, String> {
    let state = app.state::<crate::AppState>();
    let task = state.with_task_db(task_id, |conn| {
        let mut t = store::get_long_task(conn, task_id)?.ok_or("长任务不存在")?;
        t.subtasks = subtasks;
        t.updated_at = store::now();
        store::update_long_task(conn, &t)?;
        Ok(t)
    })?;
    let _ = app.emit("task:update", &task);
    Ok(task)
}

#[cfg(test)]
pub mod tests {
    pub use super::memory::tests::*;
}
