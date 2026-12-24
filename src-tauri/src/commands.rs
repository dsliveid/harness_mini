use crate::agent;
use crate::llm::{self, LlmCfg};
use crate::models::*;
use crate::store;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager, State};

fn is_run_active(state: &crate::AppState, session_id: &str) -> bool {
    agent::is_run_active(state, session_id)
}

fn emit_session(state: &crate::AppState, app: &AppHandle, session_id: &str) {
    let db = state.db.lock();
    if let Ok(Some(s)) = store::get_session(&db, session_id) {
        let _ = app.emit("session:update", &s);
    }
}

fn emit_queue(state: &crate::AppState, app: &AppHandle, session_id: &str) {
    let items = state.with_session_db(session_id, |conn| {
        store::list_queued(conn, session_id)
    }).unwrap_or_default();
    let _ = app.emit(
        "queue:update",
        json!({"sessionId": session_id, "items": items
            .iter()
            .map(|m| json!({"id": m.id, "content": m.content.clone().unwrap_or_default(), "createdAt": m.created_at}))
            .collect::<Vec<_>>()}),
    );
}

// ---------- settings ----------

/// 广播设置变更（含审批规则），前端据此刷新缓存中的设置与规则列表
pub fn emit_settings_changed(state: &crate::AppState) {
    let db = state.db.lock();
    let master = state.master_key.lock();
    if let Ok(settings) = store::get_settings_with_secrets(&db, &master) {
        state.emit("settings:changed", &settings);
    }
}

#[tauri::command]
pub fn get_settings(state: State<'_, crate::AppState>) -> Result<SettingsData, String> {
    let db = state.db.lock();
    let master = state.master_key.lock();
    store::get_settings_with_secrets(&db, &master)
}

#[tauri::command]
pub fn set_settings(state: State<'_, crate::AppState>, settings: SettingsData) -> Result<(), String> {
    let db = state.db.lock();
    let master = state.master_key.lock();
    let old = store::get_settings(&db)?;
    let mut clean = settings.clone();
    clean.normalize();
    for p in clean.providers.iter_mut() {
        if !p.api_key.is_empty() {
            // AES-GCM 加密后入 secrets 表，JSON 不落明文
            store::secret_set(&db, &master, &p.id, &p.api_key)?;
            p.api_key = String::new();
        }
    }
    if !clean.jev.api_key.is_empty() {
        store::secret_set(&db, &master, crate::secrets::JEV_API_KEY_ID, &clean.jev.api_key)?;
        clean.jev.api_key = String::new();
    }
    // 清理已删除 Provider 的凭据
    for old_p in &old.providers {
        if !clean.providers.iter().any(|p| p.id == old_p.id) {
            store::secret_delete(&db, &old_p.id)?;
        }
    }
    store::save_settings(&db, &clean)?;
    drop(master);
    drop(db);
    emit_settings_changed(&state);
    Ok(())
}

#[tauri::command]
pub fn list_tools() -> Result<Vec<ToolInfo>, String> {
    let specs = crate::tools::tool_specs();
    let list = specs
        .into_iter()
        .map(|s| ToolInfo {
            name: s.name.to_string(),
            description: s.description.to_string(),
            risk: s.risk.as_str().to_string(),
            is_temp: crate::tools::TEMP_TOOL_NAMES.contains(&s.name),
            scope: Some(s.scope.as_str().to_string()),
            scope_label: Some(s.scope.label().to_string()),
        })
        .collect();
    Ok(list)
}

#[tauri::command]
pub async fn test_provider(
    state: State<'_, crate::AppState>,
    provider: ProviderCfg,
) -> Result<String, String> {
    let (key, proxy_url) = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let k = if provider.api_key.is_empty() {
            store::secret_get(&db, &master, &provider.id).ok().flatten().unwrap_or_default()
        } else {
            provider.api_key.clone()
        };
        let p = store::get_settings(&db).ok().and_then(|s| s.effective_proxy_url());
        (k, p)
    };
    let model = provider
        .models
        .first()
        .cloned()
        .filter(|m| !m.is_empty())
        .unwrap_or(provider.model.clone());
    if model.is_empty() {
        return Err("请先为该厂商添加模型".into());
    }
    let protocol = provider.get_model_protocol(&model);
    let cfg = LlmCfg {
        base_url: provider.base_url.clone(),
        api_key: key,
        model,
        protocol,
        reasoning_effort: None,
        proxy_url,
        session_id: Some(format!("test-{}", uuid::Uuid::new_v4().simple())),
    };
    llm::test_connection(&cfg).await
}

#[tauri::command]
pub async fn list_provider_models(
    state: State<'_, crate::AppState>,
    provider: ProviderCfg,
) -> Result<Vec<String>, String> {
    let (key, proxy_url) = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let k = if provider.api_key.is_empty() {
            store::secret_get(&db, &master, &provider.id).ok().flatten().unwrap_or_default()
        } else {
            provider.api_key.clone()
        };
        let p = store::get_settings(&db).ok().and_then(|s| s.effective_proxy_url());
        (k, p)
    };
    llm::list_models(&provider, &key, proxy_url.as_deref()).await
}

#[tauri::command]
pub async fn test_jev(
    state: State<'_, crate::AppState>,
    jev_cfg: JevCfg,
) -> Result<String, String> {
    let (key, proxy_url) = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let k = if jev_cfg.api_key.trim().is_empty() {
            store::secret_get(&db, &master, crate::secrets::JEV_API_KEY_ID).ok().flatten().unwrap_or_default()
        } else {
            jev_cfg.api_key.trim().to_string()
        };
        let p = store::get_settings(&db).ok().and_then(|s| s.effective_proxy_url());
        (k, p)
    };

    if key.trim().is_empty() {
        return Err("未配置 Jev API Key（本地暂无已保存密钥），请先输入 API Key".into());
    }

    let client = crate::jev::JevClient::new(
        jev_cfg.base_url.clone(),
        key,
        jev_cfg.model.clone(),
        jev_cfg.timeout_ms.max(5000), // 测试连接放宽至 5 秒
        proxy_url,
    );

    let start = std::time::Instant::now();
    let mut q = std::collections::HashMap::new();
    q.insert(
        "ping".into(),
        crate::jev::JevQuestion::Noul {
            instructions: "This is a connectivity check. Please evaluate true if reachable.".into(),
        },
    );

    let target_endpoint = client.resolve_endpoint();
    match client.systemone("harness_mini connectivity check", q).await {
        Ok(res) => {
            let elapsed = start.elapsed().as_millis();
            let noul_val = res.get("ping").and_then(|a| a.noul).unwrap_or(1.0);
            Ok(format!("Jev 连接成功！耗时: {}ms，端点: {}，模型: {}，响应值: {:.2}", elapsed, target_endpoint, jev_cfg.model, noul_val))
        }
        Err(e) => Err(format!("Jev 连接失败: {e}")),
    }
}

#[tauri::command]
pub async fn evaluate_plan(
    state: State<'_, crate::AppState>,
    plan_id: String,
    workspace: String,
) -> Result<crate::jev::PlanReviewReport, String> {
    let ws_path = Path::new(&workspace);
    let (settings, plan_content) = {
        let db = state.db.lock();
        let m = *state.master_key.lock();
        let s = store::get_settings_with_secrets(&db, &m)?;
        let text = crate::plan::read_plan(ws_path, "", Some(&plan_id), Some(&db))?;
        (s, text)
    };

    let client = crate::jev::JevClient::from_cfg(&settings.jev, settings.effective_proxy_url())
        .ok_or("Jev 决策网关未启用或未配置 API Key")?;

    let (tech_stack, _) = crate::sop::detect_project_stack(ws_path);

    client.evaluate_plan_feasibility(&plan_content, &tech_stack, settings.jev.min_confidence).await
}


#[tauri::command]
pub async fn test_proxy_connection(proxy_url: String) -> Result<u64, String> {
    let norm = crate::llm::normalize_proxy_url(&proxy_url);
    if norm.is_empty() {
        return Err("代理地址不能为空".into());
    }

    let client = crate::llm::build_client(Some(&norm));
    let start = std::time::Instant::now();
    let res = client
        .get("https://www.google.com")
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await;

    match res {
        Ok(resp) => {
            let elapsed = start.elapsed().as_millis() as u64;
            if resp.status().is_success() || resp.status().is_redirection() {
                Ok(elapsed)
            } else {
                Err(format!("代理返回 HTTP 状态码: {}", resp.status()))
            }
        }
        Err(e1) => {
            // 备用端点 1.1.1.1
            let start2 = std::time::Instant::now();
            match client
                .get("https://1.1.1.1")
                .timeout(std::time::Duration::from_secs(6))
                .send()
                .await
            {
                Ok(_) => Ok(start2.elapsed().as_millis() as u64),
                Err(_) => Err(format!("代理连接失败: {e1}")),
            }
        }
    }
}

// ---------- projects ----------

#[tauri::command(async)]
pub fn list_projects(state: State<'_, crate::AppState>) -> Result<Vec<Project>, String> {
    let db = state.db.lock();
    store::list_projects(&db)
}

#[tauri::command]
pub fn create_project(state: State<'_, crate::AppState>, app: AppHandle, name: String, path: Option<String>) -> Result<Project, String> {
    let db = state.db.lock();
    let path = path.as_deref().map(str::trim).filter(|s| !s.is_empty());
    // 未指定名称时取目录名
    let name = if name.trim().is_empty() {
        path.map(store::dir_name_of)
            .filter(|s| !s.is_empty())
            .ok_or("项目名称不能为空")?
    } else {
        name.trim().to_string()
    };
    let p = store::create_project(&db, &name, path)?;
    drop(db);
    let _ = app.emit("projects:changed", &p);
    Ok(p)
}

#[tauri::command]
pub fn remove_project(state: State<'_, crate::AppState>, app: AppHandle, id: String) -> Result<(), String> {
    let db = state.db.lock();
    store::remove_project(&db, &id)?;
    drop(db);
    let _ = app.emit("projects:changed", &json!({"removed": id}));
    Ok(())
}

#[tauri::command]
pub fn set_project_pinned(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    pinned: bool,
) -> Result<(), String> {
    let project = {
        let db = state.db.lock();
        store::set_project_pinned(&db, &id, pinned)?;
        store::get_project(&db, &id)?.ok_or("项目不存在")?
    };
    let _ = app.emit("projects:changed", &project);
    Ok(())
}

// ---------- 项目设置（项目约束 / 关联项目） ----------

#[tauri::command]
pub fn set_project_constraints(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    constraints: String,
) -> Result<(), String> {
    let project = {
        let db = state.db.lock();
        store::set_project_constraints(&db, &id, &constraints)?;
        store::get_project(&db, &id)?.ok_or("项目不存在")?
    };
    let _ = app.emit("projects:changed", &project);
    Ok(())
}

#[tauri::command]
pub fn set_project_plan_mode(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    mode: String,
) -> Result<(), String> {
    let project = {
        let db = state.db.lock();
        store::set_project_plan_mode(&db, &id, &mode)?;
        store::get_project(&db, &id)?.ok_or("项目不存在")?
    };
    let _ = app.emit("projects:changed", &project);
    Ok(())
}

#[tauri::command]
pub fn list_project_links(
    state: State<'_, crate::AppState>,
    project_id: String,
) -> Result<Vec<ProjectLink>, String> {
    let db = state.db.lock();
    store::list_project_links(&db, &project_id)
}

#[tauri::command]
pub fn add_project_link(
    state: State<'_, crate::AppState>,
    project_id: String,
    path: String,
    description: String,
) -> Result<ProjectLink, String> {
    let db = state.db.lock();
    store::add_project_link(&db, &project_id, &path, &description)
}

#[tauri::command]
pub fn update_project_link(
    state: State<'_, crate::AppState>,
    id: String,
    path: String,
    description: String,
) -> Result<ProjectLink, String> {
    let db = state.db.lock();
    store::update_project_link(&db, &id, &path, &description)
}

#[tauri::command]
pub fn delete_project_link(state: State<'_, crate::AppState>, id: String) -> Result<(), String> {
    let db = state.db.lock();
    store::delete_project_link(&db, &id)
}

// ---------- sessions ----------

// async 标记：Tauri v2 同步命令默认跑在主线程，一旦后台任务持主库锁做慢 IO，
// 这些高频读命令会把整窗 UI 卡死。标记 async 后改跑在 tokio 线程池，只慢自己不冻结界面。
#[tauri::command(async)]
pub fn list_sessions(state: State<'_, crate::AppState>) -> Result<Vec<Session>, String> {
    let db = state.db.lock();
    store::list_sessions(&db, "active")
}

#[tauri::command(async)]
pub fn get_session(state: State<'_, crate::AppState>, session_id: String) -> Result<Option<Session>, String> {
    let db = state.db.lock();
    store::get_session(&db, &session_id)
}

#[tauri::command(async)]
pub fn list_archived(state: State<'_, crate::AppState>) -> Result<Vec<Session>, String> {
    let db = state.db.lock();
    store::list_sessions(&db, "archived")
}

#[tauri::command]
pub fn rename_session(state: State<'_, crate::AppState>, app: AppHandle, id: String, title: String) -> Result<(), String> {
    let db = state.db.lock();
    store::rename_session(&db, &id, title.trim())?;
    drop(db);
    emit_session(&state, &app, &id);
    Ok(())
}

/// 删除整个会话（侧边栏删除）。
///
/// 性能约定（修复「重启后首次删除会话卡顿」）：
/// - 关键路径只做 catalog 元数据删除（短锁），随即广播事件让界面立即响应；
/// - 目录递归删除、全分库快照哈希扫描、freelist 回收、孤儿 Blob GC 全部移交
///   spawn_blocking 后台线程池，避免阻塞 UI 主线程。
///   全分库扫描在冷启动（无文件缓存）时最慢，绝不能留在同步主线程并持主库锁执行。
#[tauri::command]
pub async fn delete_session(app: AppHandle, id: String) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    ensure_temp_cleared(&state, &id)?;
    if is_run_active(&state, &id) {
        agent::stop_session(&app, &id);
    }
    state.session_pool.evict(&id);
    // 关键路径：仅锁内删元数据，不做任何全量回收/扫描
    let (parent_id, data_dir_opt) = {
        let db = state.db.lock();
        let parent_id = store::get_session(&db, &id)?.and_then(|s| s.parent_session_id);
        store::delete_session(&db, &id)?;
        let data_dir = state.data_dir.lock().clone();
        (parent_id, data_dir)
    };

    // 元数据已删，立即广播，界面无需等待物理清理与 GC
    let _ = app.emit("sessions:changed", json!({"deleted": id.clone()}));
    if let Some(pid) = parent_id {
        let _ = app.emit("subagents:changed", json!({"parentId": pid}));
        let _ = app.emit("collaborators:changed", json!({"parentId": pid}));
        let _ = app.emit("subprocesses:changed", json!({"parentId": pid}));
    }

    // 后台重活：物理资源清理 + 全分库哈希扫描 + freelist 回收 + 孤儿 Blob GC
    if let Some(dir) = data_dir_opt {
        let bg_app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let bg_state = bg_app.state::<crate::AppState>();

            // 1. 彻底清除该会话关联的所有物理文件与附件，杜绝孤儿资源留存
            let res = crate::session_bundle::SessionResource::new(&id, &dir);
            let _ = res.cleanup_all_external_resources();

            // 5. 清理该会话的桌面截图缓存（缓存层，无长期保真义务）
            //    红线：只允许删 tmp 根之下的会话专属截图目录，前缀不符则一个字节都不动。
            let shot_dir = crate::paths::session_screenshot_dir("desktop", &id);
            if shot_dir.starts_with(crate::paths::app_tmp_root()) {
                let _ = std::fs::remove_dir_all(&shot_dir);
            }

            // 2. 收集活跃哈希：锁内只查 catalog，随即释放锁；
            //    全分库文件扫描（冷启动下最慢的一步）绝不持主库锁——
            //    否则前端删除后立即触发的 list_sessions（同步命令，跑在主线程）
            //    会被卡在锁上，造成「首次删除会话」整窗冻结。
            let catalog_hashes = {
                let conn = bg_state.db.lock();
                store::collect_active_snapshot_hashes(&conn).unwrap_or_default()
            };
            let active_hashes = store::collect_snapshot_hashes_from_session_dbs(&dir, catalog_hashes);

            // 3. 回收 freelist：限定页数，避免长时间持有主库锁
            {
                let conn = bg_state.db.lock();
                let _ = store::reclaim_freelist_pages(&conn, Some(2000));
            }

            // 4. 孤儿 Blob GC（async，需回到 async 运行时）
            //    宽限期 0s → 300s：哈希收集改为不持主库锁后，收集与 GC 之间存在窗口，
            //    正在运行的其他会话可能刚写入新 blob（哈希尚未被收集到）；
            //    mtime 宽限可避免误删，真孤儿会在后续删除或下次启动（24h 宽限 GC）时回收。
            let gc_dir = dir.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::snapshot_gc::gc_orphan_blobs(
                    &gc_dir,
                    &active_hashes,
                    std::time::Duration::from_secs(300),
                )
                .await;
            });
        });
    }
    Ok(())
}

#[tauri::command]
pub fn archive_session(state: State<'_, crate::AppState>, app: AppHandle, id: String) -> Result<(), String> {
    // 与删除同一流程：临时空间仍在时禁止归档，须先清空
    ensure_temp_cleared(&state, &id)?;
    if is_run_active(&state, &id) {
        agent::stop_session(&app, &id);
    }
    let data_dir_opt = {
        let db = state.db.lock();
        store::set_session_status(&db, &id, "archived")?;
        // 步骤16：归档闭环——storage_state 置 archived，列表读取走 core 元数据，
        // 点开归档会话走 open_db_readonly 零拷贝只读挂载
        let _ = store::core::set_storage_state(&db, &id, "archived");
        state.data_dir.lock().clone()
    };
    // 物理冷热隔离：将该会话 Bundle 移入 archives/ 冷存储目录，彻底释放热区
    if let Some(ref dir) = data_dir_opt {
        let _ = crate::session_bundle::SessionArchiver::archive_session_bundle(dir, &id);
    }
    emit_session(&state, &app, &id);
    let _ = app.emit("sessions:changed", json!({"archived": id}));
    Ok(())
}

/// 生命周期守卫：临时空间对话在其临时空间目录仍存在时不允许删除/归档
fn ensure_temp_cleared(state: &crate::AppState, id: &str) -> Result<(), String> {
    let db = state.db.lock();
    if let Some(s) = store::get_session(&db, id)? {
        if s.is_temp {
            if let Some(r) = s.temp_root.as_deref() {
                let data_dir = state.data_dir.lock().clone();
                let p = if let Some(d) = data_dir.as_ref() {
                    crate::temp::adapt_temp_path(Path::new(r), d)
                } else {
                    PathBuf::from(r)
                };
                if p.exists() {
                    return Err("该对话存在临时空间，请先清空临时空间后再删除/归档".into());
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn unarchive_session(state: State<'_, crate::AppState>, app: AppHandle, id: String) -> Result<(), String> {
    let data_dir_opt = {
        let db = state.db.lock();
        store::set_session_status(&db, &id, "active")?;
        // 步骤16：恢复热区状态
        let _ = store::core::set_storage_state(&db, &id, "hot");
        state.data_dir.lock().clone()
    };
    // 物理恢复：将该会话从 archives/ 冷存储恢复回 sessions/ 活跃区
    if let Some(ref dir) = data_dir_opt {
        let _ = crate::session_bundle::SessionArchiver::unarchive_session_bundle(dir, &id);
    }
    emit_session(&state, &app, &id);
    let _ = app.emit("sessions:changed", json!({"unarchived": id}));
    Ok(())
}

#[tauri::command]
pub fn set_session_mode(state: State<'_, crate::AppState>, app: AppHandle, id: String, mode: String) -> Result<(), String> {
    // 访问模式为会话级：仅接受具体的 confirm / full_access（规范化后落库）
    let mode = crate::models::normalize_access_mode(&mode);
    {
        let db = state.db.lock();
        store::set_session_mode(&db, &id, &mode)?;
    }
    // 切到「完全访问」：立即放行该对话下已经弹出的审批条。
    // 运行中的 Agent 会在下一次工具调用判定时实时读到新模式；此处只处理已经挂起的
    // 审批请求，否则它们会一直挂到超时（5 分钟）才被拒绝。
    if mode == "full_access" {
        resolve_pending_approvals(&state, &app, &id);
    }
    emit_session(&state, &app, &id);
    Ok(())
}

#[tauri::command]
pub fn set_session_context_limit(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    limit: Option<usize>,
) -> Result<(), String> {
    {
        let db = state.db.lock();
        store::set_session_context_limit(&db, &id, limit)?;
    }
    emit_session(&state, &app, &id);
    Ok(())
}

#[tauri::command]
pub fn set_session_max_steps(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    max_steps: Option<u32>,
) -> Result<(), String> {
    {
        let db = state.db.lock();
        store::set_session_max_steps(&db, &id, max_steps)?;
    }
    emit_session(&state, &app, &id);
    Ok(())
}

/// 放行指定对话下所有挂起的审批请求（切换到「完全访问」时调用）
fn resolve_pending_approvals(state: &crate::AppState, app: &AppHandle, session_id: &str) {
    let pending: Vec<(String, tokio::sync::oneshot::Sender<crate::approval::Decision>)> = {
        let mut map = state.approvals.lock();
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, p)| p.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        ids.into_iter()
            .filter_map(|k| map.remove(&k).map(|p| (k, p.tx)))
            .collect()
    };
    for (event_id, tx) in pending {
        let _ = tx.send(crate::approval::Decision::AllowOnce);
        crate::emit_event(
            &app,
            "approval:resolved",
            &json!({"eventId": event_id, "decision": "allow_once"}),
        );
    }
}

/// 某对话的审批规则列表（会话设置面板使用）
#[tauri::command]
pub fn list_session_rules(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<Vec<ApprovalRule>, String> {
    state.with_session_db(&session_id, |conn| store::list_session_rules(conn, &session_id))
}

/// 删除某对话的一条审批规则；返回剩余规则并广播，保证运行中的对话也能即时刷新
#[tauri::command]
pub fn delete_session_rule(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: String,
    id: String,
) -> Result<Vec<ApprovalRule>, String> {
    let rules = state.with_session_db(&session_id, |conn| {
        store::delete_session_rule(conn, &session_id, &id)
    })?;
    let _ = app.emit(
        "session:rules",
        json!({"sessionId": session_id, "rules": &rules}),
    );
    Ok(rules)
}

#[tauri::command]
pub fn set_session_workspace(state: State<'_, crate::AppState>, _app: AppHandle, id: String, path: String) -> Result<(), String> {
    // 工作区只读：会话在首次发送转正时固定工作区，已保存的对话不允许切换工作区
    let _ = path;
    let db = state.db.lock();
    if store::get_session(&db, &id)?.is_none() {
        return Err("会话不存在".into());
    }
    Err("对话已保存，工作空间为只读，不允许切换工作空间".into())
}

/// 仅调整会话所属项目（用于绑定未带目录的项目）
#[tauri::command]
pub fn set_session_project(state: State<'_, crate::AppState>, app: AppHandle, id: String, project_id: Option<String>) -> Result<(), String> {
    {
        let db = state.db.lock();
        if let Some(pid) = project_id.as_deref() {
            store::get_project(&db, pid)?.ok_or("项目不存在")?;
        }
        store::set_session_project(&db, &id, project_id.as_deref())?;
    }
    emit_session(&state, &app, &id);
    Ok(())
}

#[tauri::command]
pub fn get_messages(
    state: State<'_, crate::AppState>,
    session_id: String,
    before_seq: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<Message>, String> {
    let msgs = state.with_session_db(&session_id, |conn| {
        store::get_messages(conn, &session_id, before_seq, limit.unwrap_or(200))
    })?;
    for m in &msgs {
        state.cache_message_session(&m.id, &session_id);
    }
    Ok(msgs)
}

#[tauri::command]
pub fn get_session_turns(
    state: State<'_, crate::AppState>,
    session_id: String,
    before_seq: Option<i64>,
    turns: Option<u32>,
) -> Result<crate::models::MessagesPage, String> {
    let turns_cnt = turns.unwrap_or(2);
    let page = state.with_session_db(&session_id, |conn| {
        store::get_session_turns(conn, &session_id, before_seq, turns_cnt)
    })?;
    for m in &page.messages {
        state.cache_message_session(&m.id, &session_id);
    }
    Ok(page)
}

#[tauri::command]
pub fn fork_session_at_message(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    session_id: String,
    message_id: String,
    new_title: Option<String>,
    include_target: Option<bool>,
) -> Result<Session, String> {
    let new_session_id = uuid::Uuid::new_v4().simple().to_string();
    let s = state.with_session_db(&session_id, |src_conn| {
        state.with_session_db(&new_session_id, |dst_conn| {
            let cat_db = state.db.lock();
            store::fork_session_sharded(
                &cat_db,
                src_conn,
                dst_conn,
                &session_id,
                &new_session_id,
                &message_id,
                new_title.as_deref(),
                include_target.unwrap_or(true),
            )
        })
    })?;
    let _ = app.emit("sessions:changed", json!({"created": s.id}));
    let _ = app.emit("session:update", &s);
    Ok(s)
}

#[tauri::command]
pub fn create_session(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    workspace_path: Option<String>,
    project_id: Option<String>,
    title: Option<String>,
    access_mode: Option<String>,
    context_token_limit: Option<usize>,
    temp: Option<TempAlloc>,
    provider_id: Option<String>,
    model_id: Option<String>,
    image_provider_id: Option<String>,
    image_model_id: Option<String>,
    vision_provider_id: Option<String>,
    vision_model_id: Option<String>,
    decision_provider_id: Option<String>,
    decision_model_id: Option<String>,
    reasoning_effort: Option<String>,
) -> Result<Session, String> {
    let access_mode = crate::models::normalize_access_mode(access_mode.as_deref().unwrap_or("confirm"));
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "主进程与统筹协调者".to_string());

    let db = state.db.lock();
    if let Some(t) = temp {
        let proj_id = project_id.ok_or("临时空间对话缺少归属项目")?;
        store::get_project(&db, &proj_id)?.ok_or("归属项目不存在")?;
        let data_dir = state
            .data_dir
            .lock()
            .clone()
            .ok_or("数据目录不可用")?;
        let root = PathBuf::from(&t.root);
        crate::temp::validate_root(&root, &data_dir)?;
        for p in &t.projects {
            if !crate::temp::is_under(Path::new(&p.temp), &root) {
                return Err(format!("临时空间路径非法: {}", p.temp));
            }
        }
        let s = store::create_session_with_models(
            &db,
            &t.main_temp,
            Some(&proj_id),
            &title,
            &access_mode,
            provider_id.as_deref(),
            model_id.as_deref(),
            image_provider_id.as_deref(),
            image_model_id.as_deref(),
            vision_provider_id.as_deref(),
            vision_model_id.as_deref(),
            decision_provider_id.as_deref(),
            decision_model_id.as_deref(),
            reasoning_effort.as_deref(),
        )?;
        if let Some(lim) = context_token_limit {
            let _ = store::set_session_context_limit(&db, &s.id, Some(lim));
        }
        store::set_session_temp(&db, &s.id, &t.code, &t.root, &t.source_workspace)?;
        crate::temp::save_manifest(
            &db,
            &s.id,
            &TempManifest {
                code: t.code.clone(),
                root: t.root.clone(),
                projects: t.projects.clone(),
            },
        )?;
        let _ = app.emit("sessions:changed", json!({"created": s.id}));
        let _ = app.emit("session:update", &s);
        return Ok(s);
    }

    let ws = workspace_path.clone().unwrap_or_default();
    let project_id = if ws.is_empty() {
        project_id
    } else {
        let p = store::find_or_create_project_by_path(&db, &ws)?;
        let pid = p.id.clone();
        let _ = app.emit("projects:changed", &p);
        Some(pid)
    };
    let s = store::create_session_with_models(
        &db,
        &ws,
        project_id.as_deref(),
        &title,
        &access_mode,
        provider_id.as_deref(),
        model_id.as_deref(),
        image_provider_id.as_deref(),
        image_model_id.as_deref(),
        vision_provider_id.as_deref(),
        vision_model_id.as_deref(),
        decision_provider_id.as_deref(),
        decision_model_id.as_deref(),
        reasoning_effort.as_deref(),
    )?;
    if let Some(lim) = context_token_limit {
        let _ = store::set_session_context_limit(&db, &s.id, Some(lim));
    }
    if !ws.is_empty() {
        let mut settings = store::get_settings(&db).unwrap_or_default();
        settings.last_workspace_path = Some(ws);
        if let Ok(json) = serde_json::to_string(&settings) {
            let _ = db.execute(
                "INSERT INTO settings(key, value) VALUES('app_settings', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![json],
            );
        }
    }
    let _ = app.emit("sessions:changed", json!({"created": s.id}));
    let _ = app.emit("session:update", &s);
    Ok(s)
}

// ---------- 消息发送 / 队列 / 重发 ----------

/// 消息发送（热路径）。
///
/// 架构约束（务必遵守，否则会重演「发消息即卡死/闪退」）：
/// 本函数是 `async` 而非同步 command。Tauri 的**同步** command 会在 UI 主线程执行，
/// 一旦内部包含数据库 IO / 逐库扫描，主线程将被冻结直至完成，Windows 会判定
/// Not Responding 并产生 AppHang。
///
/// 因此这里采取「异步外壳 + 阻塞内核」范式：
/// - 外壳：`async fn`，在主线程只做零 IO 的参数规整；
/// - 内核：全部落库逻辑整体下沉到 `spawn_blocking` 的阻塞线程池，绝不占用主线程。
///
/// 同时本函数不再收敛 `data_dir` 嵌套锁，避免 `db → data_dir` 交叉加锁。
#[tauri::command]
pub async fn send_message(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: Option<String>,
    text: String,
    workspace_path: Option<String>,
    project_id: Option<String>,
    temp: Option<TempAlloc>,
    access_mode: Option<String>,
    context_token_limit: Option<usize>,
    attachments: Option<Vec<crate::models::Attachment>>,
    provider_id: Option<String>,
    model_id: Option<String>,
    image_provider_id: Option<String>,
    image_model_id: Option<String>,
    vision_provider_id: Option<String>,
    vision_model_id: Option<String>,
    decision_provider_id: Option<String>,
    decision_model_id: Option<String>,
    reasoning_effort: Option<String>,
) -> Result<SendResult, String> {
    let text = text.trim().to_string();
    let has_attachments = attachments.as_ref().map(|a| !a.is_empty()).unwrap_or(false);
    if text.is_empty() && !has_attachments {
        return Err("消息内容与附件不能同时为空".into());
    }
    // state 仅用于类型注入，实际逻辑在阻塞线程内重新获取，
    // 避免把 State 的借用跨线程传递（其生命周期无法跨越 spawn_blocking）。
    let _ = &state;

    // 阻塞内核：全部落库/IO 逻辑下沉到阻塞线程池，主线程立即返回。
    let app_for_task = app.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<SendResult, String> {
    let state = app_for_task.state::<crate::AppState>();
    let app = &app_for_task;
    // 访问模式为会话级：新对话落库时由前端传入（继承“上一条对话”或默认值）
    let access_mode = crate::models::normalize_access_mode(access_mode.as_deref().unwrap_or("confirm"));
    let sid = {
        let db = state.db.lock();
        // 临时对话：首次发送时才真正落库
        match session_id {
            Some(id) => id,
            None if temp.is_some() => {
                // 临时空间对话：落库为临时会话。工作区 = 主项目临时副本；
                // 归属原项目；绝不按临时路径自动创建项目；不记住 last_workspace_path
                let t = temp.unwrap();
                let proj_id = project_id.ok_or("临时空间对话缺少归属项目")?;
                store::get_project(&db, &proj_id)?.ok_or("归属项目不存在")?;
                let data_dir = state
                    .data_dir
                    .lock()
                    .clone()
                    .ok_or("数据目录不可用")?;
                let root = PathBuf::from(&t.root);
                crate::temp::validate_root(&root, &data_dir)?;
                for p in &t.projects {
                    if !crate::temp::is_under(Path::new(&p.temp), &root) {
                        return Err(format!("临时空间路径非法: {}", p.temp));
                    }
                }
                let title: String = if !text.is_empty() {
                    text.chars().take(24).collect()
                } else if let Some(att) = attachments.as_ref().and_then(|a| a.first()) {
                    format!("[{}] {}", if att.is_image { "图片" } else { "文件" }, att.name)
                } else {
                    "新对话".into()
                };
                let s = store::create_session_with_models(
                    &db,
                    &t.main_temp,
                    Some(&proj_id),
                    &title,
                    &access_mode,
                    provider_id.as_deref(),
                    model_id.as_deref(),
                    image_provider_id.as_deref(),
                    image_model_id.as_deref(),
                    vision_provider_id.as_deref(),
                    vision_model_id.as_deref(),
                    decision_provider_id.as_deref(),
                    decision_model_id.as_deref(),
                    reasoning_effort.as_deref(),
                )?;
                if let Some(lim) = context_token_limit {
                    let _ = store::set_session_context_limit(&db, &s.id, Some(lim));
                }
                store::set_session_temp(&db, &s.id, &t.code, &t.root, &t.source_workspace)?;
                crate::temp::save_manifest(
                    &db,
                    &s.id,
                    &TempManifest {
                        code: t.code.clone(),
                        root: t.root.clone(),
                        projects: t.projects.clone(),
                    },
                )?;
                let _ = app.emit("sessions:changed", json!({"created": s.id}));
                s.id
            }
            None => {
                // 空字符串 = 未绑定工作区（纯对话模式），草稿的工作区由前端显式传入
                let ws = workspace_path.clone().unwrap_or_default();
                let title: String = if !text.is_empty() {
                    text.chars().take(24).collect()
                } else if let Some(att) = attachments.as_ref().and_then(|a| a.first()) {
                    format!("[{}] {}", if att.is_image { "图片" } else { "文件" }, att.name)
                } else {
                    "新对话".into()
                };
                // 工作区即项目：落库时按工作区路径关联项目；尚无该项目则自动创建一条项目数据
                let project_id = if ws.is_empty() {
                    project_id
                } else {
                    let p = store::find_or_create_project_by_path(&db, &ws)?;
                    let pid = p.id.clone();
                    let _ = app.emit("projects:changed", &p);
                    Some(pid)
                };
                let s = store::create_session_with_models(
                    &db,
                    &ws,
                    project_id.as_deref(),
                    &title,
                    &access_mode,
                    provider_id.as_deref(),
                    model_id.as_deref(),
                    image_provider_id.as_deref(),
                    image_model_id.as_deref(),
                    vision_provider_id.as_deref(),
                    vision_model_id.as_deref(),
                    decision_provider_id.as_deref(),
                    decision_model_id.as_deref(),
                    reasoning_effort.as_deref(),
                )?;
                if let Some(lim) = context_token_limit {
                    let _ = store::set_session_context_limit(&db, &s.id, Some(lim));
                }
                let _ = app.emit("sessions:changed", json!({"created": s.id}));
                s.id
            }
        }
    };

    let active = is_run_active(&state, &sid);
    // 若会话末尾存在处于时光机已撤回状态的旧消息，发送新消息时自动彻底清除该旧分支
    let _ = state.with_session_db(&sid, |conn| store::delete_reverted_tail_messages(conn, &sid));
    let content_opt = if text.is_empty() { None } else { Some(text) };
    let msg = state.with_session_db(&sid, |conn| {
        store::new_message_with_attachments(conn, &sid, "user", content_opt, attachments, active, None)
    })?;
    state.cache_message_session(&msg.id, &sid);
    let msg_id = msg.id.clone();

    let session_row = {
        let db = state.db.lock();
        // 用户消息计数与预览增量维护（含 touch_session 的 last_message_at/updated_at 语义）
        store::core::apply_message_metadata(
            &db,
            &sid,
            &msg.created_at,
            msg.content.as_deref().unwrap_or(""),
            true,
        )?;
        // 记住最近工作区（未绑定工作区的纯对话不覆盖；临时空间路径不记住）
        let mut session_row: Option<Session> = None;
        if let Ok(Some(s)) = store::get_session(&db, &sid) {
            let ws = s.workspace_path.clone();
            let is_temp = s.is_temp;
            let mut settings = store::get_settings(&db).unwrap_or_default();
            if !ws.is_empty() && !is_temp {
                settings.last_workspace_path = Some(ws);
            }
            if let Ok(json) = serde_json::to_string(&settings) {
                let _ = db.execute(
                    "INSERT INTO settings(key, value) VALUES('app_settings', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![json],
                );
            }
            let _ = app.emit("session:update", &s);
            session_row = Some(s);
        }
        session_row
    };

    let result = SendResult { session_id: sid.clone(), message_id: msg_id.clone(), queued: active, session: session_row };
    let queued_flag = active;
    let _ = app.emit("message:final", &msg);
    if queued_flag {
        emit_queue(&state, &app, &result.session_id);
    } else {
        agent::spawn_session_task(app.clone(), result.session_id.clone(), Some(msg_id));
    }
    Ok(result)
    })
    .await
    .map_err(|e| format!("消息发送任务执行失败: {e}"))?
}

#[tauri::command]
pub async fn save_attachment(
    state: State<'_, crate::AppState>,
    session_id: Option<String>,
    name: String,
    mime_type: String,
    base64_data: Option<String>,
    source_path: Option<String>,
) -> Result<crate::models::Attachment, String> {
    use base64::Engine;

    let data_dir = state
        .data_dir
        .lock()
        .clone()
        .unwrap_or_else(|| state.default_data_dir.clone());
    let sid = session_id.unwrap_or_else(|| "temp".to_string());
    let attach_dir = data_dir.join("attachments").join(&sid);
    tokio::fs::create_dir_all(&attach_dir)
        .await
        .map_err(|e| format!("创建附件目录失败: {e}"))?;

    let id = uuid::Uuid::new_v4().to_string();
    let safe_base_name = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    let target_filename = format!("{}_{}", &id[..8], safe_base_name); // ascii-safe: id 为 uuid，恒 ASCII
    let target_path = attach_dir.join(&target_filename);

    let size = if let Some(b64) = base64_data {
        let clean_b64 = if let Some(idx) = b64.find(',') {
            &b64[idx + 1..]
        } else {
            &b64
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(clean_b64.trim())
            .map_err(|e| format!("附件 Base64 解码失败: {e}"))?;
        let len = bytes.len() as u64;
        tokio::fs::write(&target_path, &bytes)
            .await
            .map_err(|e| format!("保存附件失败: {e}"))?;
        len
    } else if let Some(src) = source_path {
        let src_p = PathBuf::from(&src);
        if !src_p.exists() {
            return Err(format!("源文件不存在: {src}"));
        }
        let meta = tokio::fs::metadata(&src_p)
            .await
            .map_err(|e| format!("读取源文件信息失败: {e}"))?;
        tokio::fs::copy(&src_p, &target_path)
            .await
            .map_err(|e| format!("拷贝附件文件失败: {e}"))?;
        meta.len()
    } else {
        return Err("缺少 base64_data 或 source_path".into());
    };

    // 先读取一次文件头 512 字节，供图片魔数判定与 mime 纠偏共用（避免重复 IO）。
    let head = {
        use std::io::Read;
        let mut buf = [0u8; 512];
        match std::fs::File::open(&target_path).and_then(|mut f| f.read(&mut buf)) {
            Ok(n) => buf[..n].to_vec(),
            Err(_) => Vec::new(),
        }
    };

    // 图片判定：魔数优先、mime 与扩展名兜底。
    // 从 Excel/Word 粘贴或截图工具生成的附件，name 可能无扩展名（blob）且 mime_type 为空或
    // application/octet-stream，仅靠 mime_type/扩展名会漏判为普通文件导致前端无法预览。
    let magic_is_image = crate::models::detect_image_mime_and_ext(&head).is_some();
    let is_img = magic_is_image
        || mime_type.starts_with("image/")
        || ["png", "jpg", "jpeg", "webp", "gif", "bmp", "svg"]
            .iter()
            .any(|ext| name.to_lowercase().ends_with(ext));

    // 若为图片附件，基于真实文件头魔数纠偏 mime_type（防止 .png 扩展名的 JPEG 图片被错标为 image/png）
    let resolved_mime = if is_img {
        let fallback = if !mime_type.is_empty() && mime_type != "application/octet-stream" {
            Some(mime_type.as_str())
        } else {
            std::path::Path::new(&name).extension().and_then(|e| e.to_str())
        };
        crate::models::resolve_image_mime(&head, fallback).to_string()
    } else {
        mime_type
    };

    // 8. 图片降采样衍生：长边 >1536 时生成 `*_llm.<ext>` 供大模型注入使用。
    //
    // 设计约束（详见 docs/VISION_REALTIME_DYNAMIC_PERCEPTION_AND_TOKEN_GOVERNANCE_SPEC.md §10）：
    // 1. 原图字节绝不改写（UI 预览保真 + 参数可回滚，避免不可逆损毁）；
    // 2. 衍生文件一次性生成后固定，保证历史前缀字节恒定（保护全量 KV Cache）；
    // 3. 任何失败均静默回退，绝不阻断附件保存主流程。
    if is_img {
        generate_llm_image_derivative(&target_path).await;
    }

    Ok(crate::models::Attachment {
        id,
        name,
        mime_type: resolved_mime,
        size,
        path: target_path.to_string_lossy().to_string(),
        is_image: is_img,
    })
}

/// 大模型注入用图片降采样上限（长边像素）定义在 [`crate::images::LLM_IMAGE_MAX_EDGE`]。
///
/// 为图片附件生成大模型注入用降采样衍生文件（`<stem>_llm.<ext>`）。
///
/// 仅当长边严格大于 [`crate::images::LLM_IMAGE_MAX_EDGE`] 时生成；否则直接返回（小图不放大，避免无意义膨胀）。
/// 核心降采样逻辑统一由 [`crate::images::downsample_for_llm`] 提供，此处只负责落盘与幂等控制。
/// 全流程 CPU 密集编解码，包裹在 `spawn_blocking` 中避免阻塞 tokio 工作线程。
async fn generate_llm_image_derivative(original_path: &std::path::Path) {
    // 幂等：衍生文件已存在则跳过（保证字节恒定）
    let Some(derivative_path) = llm_derivative_path(original_path) else {
        return;
    };
    if derivative_path.exists() {
        return;
    }

    let src = original_path.to_path_buf();
    let dst = derivative_path.clone();

    let _ = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let bytes = std::fs::read(&src).map_err(|e| format!("读取原图失败: {e}"))?;
        let out = crate::images::downsample_for_llm(&bytes, crate::images::LLM_IMAGE_MAX_EDGE)?;

        // 字节未变 → 长边在阈值内，不生成衍生文件（注入时回退原图）
        if out == bytes {
            return Ok(());
        }

        std::fs::write(&dst, &out).map_err(|e| format!("保存衍生图失败: {e}"))
    })
    .await;
}

/// 推导衍生文件路径：`photo.jpg` → `photo_llm.jpg`；`photo.png` → `photo_llm.png`。
///
/// 返回 `None` 表示无法推导（如无扩展名），此时调用方直接回退原图。
pub(crate) fn llm_derivative_path(original_path: &std::path::Path) -> Option<PathBuf> {
    let stem = original_path.file_stem()?.to_string_lossy().to_string();
    let ext = original_path.extension()?.to_string_lossy().to_string();
    let file_name = format!("{stem}_llm.{ext}");
    Some(original_path.with_file_name(file_name))
}

#[tauri::command]
pub fn list_queued(state: State<'_, crate::AppState>, session_id: String) -> Result<Vec<Message>, String> {
    state.with_session_db(&session_id, |conn| store::list_queued(conn, &session_id))
}

/// 引导：将待执行消息立即注入当前运行（下一轮次边界生效）
#[tauri::command]
pub fn guide_message(state: State<'_, crate::AppState>, app: AppHandle, session_id: String, message_id: String) -> Result<(), String> {
    let msg = state.with_session_db(&session_id, |conn| {
        store::dequeue_message(conn, &message_id)
    })?;
    if let Some(m) = msg {
        state.cache_message_session(&m.id, &session_id);
        let _ = app.emit("message:final", &m);
        emit_queue(&state, &app, &session_id);
    }
    // 会话空闲时（竞态）直接作为触发消息运行
    if !is_run_active(&state, &session_id) {
        agent::spawn_session_task(app, session_id, Some(message_id));
    }
    Ok(())
}

#[tauri::command]
pub fn delete_queued_message(state: State<'_, crate::AppState>, app: AppHandle, session_id: String, message_id: String) -> Result<(), String> {
    state.with_session_db(&session_id, |conn| {
        store::remove_queued(conn, &message_id)
    })?;
    emit_queue(&state, &app, &session_id);
    Ok(())
}

#[tauri::command]
pub fn stop_run(app: AppHandle, session_id: String) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    // 终止归因：这是「用户手动停止该会话」的唯一入口。
    // 必须在 stop_session 之前落库（级联分支可能给子会话写 parent_stopped，二者键空间独立不冲突）。
    // 注意：stop_session_ext 还被 retry_turn / continue_turn / task_pause 复用，
    // 那些场景不是「用户停止」，故归因只能写在这里，不能写进 stop_session_ext 入口。
    agent::set_termination_cause(&app, &session_id, agent::TERMINATION_CAUSE_USER_STOP);
    // 步骤11：长任务路由会话库
    let active_task = state
        .with_session_db(&session_id, |conn| store::get_active_long_task(conn, &session_id))
        .ok()
        .flatten();
    if let Some(task) = active_task {
        if task.status == "running" || task.status == "planning" {
            let _ = crate::task::pause_long_task(&app, &task.id);
        }
    }
    agent::stop_session(&app, &session_id);
    Ok(())
}

#[tauri::command]
pub fn retry_turn(app: AppHandle, session_id: String) -> Result<(), String> {
    agent::retry_turn(&app, &session_id)
}

/// 标记会话已读：清除未读标记并广播（前端点进会话时调用）。
///
/// 同时把该会话设为「前台会话」，使得本次停留期间新完成的 run 不会点亮未读。
#[tauri::command]
pub fn mark_session_read(app: AppHandle, session_id: String) -> Result<(), String> {
    crate::tray_badge::clear_unread(&app, &session_id);
    Ok(())
}

/// 上报当前前台会话（前端在切换会话 / 窗口 focus·blur 时调用）。
///
/// `session_id` 为 None 表示窗口失焦或未进入任何会话 —— 此后完成的 run 都会被点亮。
#[tauri::command]
pub fn set_active_session(app: AppHandle, session_id: Option<String>) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    let normalized = session_id.filter(|s| !s.trim().is_empty());
    let mut cur = state.active_session.lock();
    if *cur == normalized {
        return Ok(());
    }
    *cur = normalized.clone();
    drop(cur);
    // 切到某个会话即视为查看它 → 顺手清除该会话的未读（幂等，无未读时什么都不做）
    if let Some(sid) = normalized {
        crate::tray_badge::clear_unread(&app, &sid);
    }
    Ok(())
}

#[tauri::command]
pub fn continue_turn(app: AppHandle, session_id: String) -> Result<(), String> {
    agent::continue_turn(&app, &session_id)
}

/// 会话运行取证：把 run_diagnostics 证据链归因为可读结论。
///
/// 返回 `{ sessionId, eventCount, findings[], markdown, events[] }`：
/// - `findings` 是**已翻译成人话的结论**（含证据 id 与处置建议），日常排查直接看这个；
/// - `events` 是原始证据流，需要深挖时按 id 回查；
/// - `markdown` 是可整段复制进 issue 的完整报告。
///
/// `limit` 为读取最近多少条诊断记录（默认 300，足够覆盖一个长任务的完整历程）。
#[tauri::command]
pub async fn diagnose_session(
    state: State<'_, crate::AppState>,
    session_id: String,
    limit: Option<i64>,
) -> Result<serde_json::Value, String> {
    let limit = limit.unwrap_or(300).clamp(1, 5000);
    state.with_session_db(&session_id, |conn| crate::diag::diagnose(conn, &session_id, limit))
}

#[tauri::command]
pub fn list_subagents(state: State<'_, crate::AppState>, parent_session_id: String) -> Result<Vec<Session>, String> {
    // 先在锁内取纯数据，再出块 enrich（enrich 内含 with_session_db，持锁调用会死锁）
    let (mut list, parent_ws) = {
        let db = state.db.lock();
        let l = store::list_subagents(&db, &parent_session_id)?;
        let ws = store::get_session(&db, &parent_session_id)
            .ok()
            .flatten()
            .map(|s| s.workspace_path)
            .unwrap_or_default();
        (l, ws)
    };
    crate::tools::subagent::enrich_session_subagent_status(
        &state,
        std::path::Path::new(&parent_ws),
        &mut list,
    );
    Ok(list)
}

#[tauri::command]
pub fn spawn_subagent(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    parent_session_id: String,
    role: String,
    title: String,
    task: String,
    _subpath: Option<String>,
    _workspace_path: Option<String>,
) -> Result<Session, String> {
    let parent = {
        let db = state.db.lock();
        let parent = store::get_session(&db, &parent_session_id)?.ok_or("父会话不存在")?;
        if parent.session_type == "subagent" || parent.parent_session_id.is_some() {
            return Err("子 Agent 不允许再创建子 Agent".into());
        }
        // 与 Agent 工具路径同口径的并行槽位校验（避免 UI 路径绕过配额）
        let count = store::count_parallel_children(&db, &parent_session_id)?;
        if count >= crate::tools::subagent::MAX_PARALLEL_SUBAGENTS {
            return Err(format!(
                "并行子任务已达上限 ({} 个)，请先收敛已派发的子任务再创建新的。",
                crate::tools::subagent::MAX_PARALLEL_SUBAGENTS
            ));
        }
        parent
    };

    // 子 Agent 工作区严格继承父会话工作区根目录
    let sub_workspace = parent.workspace_path.clone();

    let (sub, initial_prompt) = {
        let db = state.db.lock();
        let sub = store::create_subagent_session(
            &db,
            &parent_session_id,
            &role,
            &title,
            &task,
            &sub_workspace,
            parent.access_mode.as_deref(),
            parent.project_id.as_deref(),
            None,
        )?;
        let initial_prompt = format!(
            "【子 Agent 协作任务】\n角色定位：{role}\n任务标题：{title}\n工作区根目录：{sub_workspace}\n\n详细需求描述：\n{task}"
        );
        (sub, initial_prompt)
    };
    let user_msg = state.with_session_db(&sub.id, |conn| {
        store::new_message(conn, &sub.id, "user", Some(initial_prompt), false)
    })?;

    agent::spawn_session_task(app.clone(), sub.id.clone(), Some(user_msg.id));
    let _ = app.emit("subagent:created", json!({
        "parentId": parent_session_id,
        "subagent": sub,
    }));
    let _ = app.emit("subagents:changed", json!({
        "parentId": parent_session_id,
    }));
    let _ = app.emit("subprocess:created", json!({
        "parentId": parent_session_id,
        "subprocess": sub,
    }));
    let _ = app.emit("subprocesses:changed", json!({
        "parentId": parent_session_id,
    }));
    Ok(sub)
}

#[tauri::command]
pub fn stop_subagent(app: AppHandle, subagent_id: String) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    let parent_id = {
        let db = state.db.lock();
        let pid = store::get_session(&db, &subagent_id)?.and_then(|s| s.parent_session_id);
        let _ = store::set_session_status(&db, &subagent_id, "cancelled");
        pid
    };
    agent::stop_session(&app, &subagent_id);
    if let Some(pid) = parent_id {
        let _ = app.emit("subagent:update", json!({
            "parentId": pid,
            "subagentId": subagent_id,
            "status": "cancelled",
        }));
        let _ = app.emit("subprocess:update", json!({
            "parentId": pid,
            "parentSessionId": pid,
            "subprocessId": subagent_id,
            "status": "cancelled",
        }));
        let _ = app.emit("subagents:changed", json!({"parentId": pid}));
        let _ = app.emit("subprocesses:changed", json!({"parentId": pid}));
    }
    Ok(())
}

#[tauri::command]
pub fn restart_subagent(app: AppHandle, subagent_id: String) -> Result<(), String> {
    agent::restart_subagent(&app, &subagent_id)
}

#[tauri::command]
pub fn restart_all_subagents(app: AppHandle, parent_session_id: String) -> Result<usize, String> {
    agent::restart_all_subagents(&app, &parent_session_id)
}

#[tauri::command]
pub fn delete_subagent(app: AppHandle, state: State<'_, crate::AppState>, subagent_id: String) -> Result<(), String> {
    agent::stop_session(&app, &subagent_id);
    let parent_id = {
        let db = state.db.lock();
        let parent_id = store::get_session(&db, &subagent_id)?.and_then(|s| s.parent_session_id);
        store::delete_session(&db, &subagent_id)?;
        parent_id
    };
    if let Some(pid) = parent_id {
        let _ = app.emit("subagents:changed", json!({"parentId": pid}));
        let _ = app.emit("collaborators:changed", json!({"parentId": pid}));
        let _ = app.emit("subprocesses:changed", json!({"parentId": pid}));
    }
    let _ = app.emit("sessions:changed", json!({"deleted": subagent_id}));
    Ok(())
}

#[tauri::command]
pub fn list_collaborators(state: State<'_, crate::AppState>, parent_session_id: String) -> Result<Vec<Session>, String> {
    let (mut list, parent_ws) = {
        let db = state.db.lock();
        let l = store::list_collaborators(&db, &parent_session_id)?;
        let ws = store::get_session(&db, &parent_session_id)
            .ok()
            .flatten()
            .map(|s| s.workspace_path)
            .unwrap_or_default();
        (l, ws)
    };
    crate::tools::subagent::enrich_session_subagent_status(
        &state,
        std::path::Path::new(&parent_ws),
        &mut list,
    );
    Ok(list)
}

#[tauri::command]
pub fn list_subprocesses(state: State<'_, crate::AppState>, parent_session_id: String) -> Result<Vec<Session>, String> {
    let (mut list, parent_ws) = {
        let db = state.db.lock();
        let l = store::list_subprocesses(&db, &parent_session_id)?;
        let ws = store::get_session(&db, &parent_session_id)
            .ok()
            .flatten()
            .map(|s| s.workspace_path)
            .unwrap_or_default();
        (l, ws)
    };
    crate::tools::subagent::enrich_session_subagent_status(
        &state,
        std::path::Path::new(&parent_ws),
        &mut list,
    );
    Ok(list)
}

/// 一次性拉取父会话下的全部衍生子会话（subagent / subprocess / collaborator）。
///
/// 目的：前端 `selectSession` 原先并发调用 `listSubagents` + `listSubprocesses` +
/// `listCollaborators` 三路命令，三路各自 `state.db.lock()` 串行、且重复查询同一批
/// 子会话行。改为单次查询后由前端按 `sessionType` 分桶，语义完全等价。
#[tauri::command]
pub fn list_child_sessions(
    state: State<'_, crate::AppState>,
    parent_session_id: String,
) -> Result<Vec<Session>, String> {
    let (mut list, parent_ws) = {
        let db = state.db.lock();
        let l = store::list_all_child_sessions(&db, &parent_session_id)?;
        let ws = store::get_session(&db, &parent_session_id)
            .ok()
            .flatten()
            .map(|s| s.workspace_path)
            .unwrap_or_default();
        (l, ws)
    };
    crate::tools::subagent::enrich_session_subagent_status(
        &state,
        std::path::Path::new(&parent_ws),
        &mut list,
    );
    Ok(list)
}

#[tauri::command]
pub fn create_collaborator(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    parent_session_id: String,
    role: String,
    title: String,
    task_prompt: String,
    subpath: Option<String>,
    workspace_path: Option<String>,
    auto_report: Option<bool>,
    provider_id: Option<String>,
    model_id: Option<String>,
    dispatch_rule: Option<String>,
    image_provider_id: Option<String>,
    image_model_id: Option<String>,
    vision_provider_id: Option<String>,
    vision_model_id: Option<String>,
    decision_provider_id: Option<String>,
    decision_model_id: Option<String>,
) -> Result<Session, String> {
    let parent = {
        let db = state.db.lock();
        if parent_session_id.is_empty() || parent_session_id == "draft" {
            let ws = workspace_path.clone().unwrap_or_default();
            let project_id = if ws.is_empty() {
                None
            } else {
                let p = store::find_or_create_project_by_path(&db, &ws)?;
                let pid = p.id.clone();
                let _ = app.emit("projects:changed", &p);
                Some(pid)
            };
            let s = store::create_session(&db, &ws, project_id.as_deref(), "主进程与统筹协调者", "confirm")?;
            let _ = app.emit("sessions:changed", json!({"created": s.id}));
            let _ = app.emit("session:update", &s);
            s
        } else {
            store::get_session(&db, &parent_session_id)?.ok_or("父会话不存在")?
        }
    };
    if parent.session_type == "collaborator" || parent.session_type == "subprocess" || parent.parent_session_id.is_some() {
        return Err("当前会话不可再创建协作者".into());
    }
    let real_parent_id = parent.id.clone();

    let sub_workspace = if let Some(ref ws) = workspace_path.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let p = std::path::Path::new(ws);
        if p.is_absolute() {
            ws.to_string()
        } else {
            std::path::Path::new(&parent.workspace_path).join(p).to_string_lossy().to_string()
        }
    } else {
        parent.workspace_path.clone()
    };

    let auto_report_val = auto_report.unwrap_or(true);
    let task_desc = if let Some(ref p) = subpath.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        format!("{task_prompt}\n（重点关注子目录：`{p}`）")
    } else {
        task_prompt
    };
    let collab = {
        let db = state.db.lock();
        store::create_collaborator_session(
            &db,
            &real_parent_id,
            &role,
            &title,
            &task_desc,
            dispatch_rule.as_deref(),
            &sub_workspace,
            parent.access_mode.as_deref(),
            parent.project_id.as_deref(),
            auto_report_val,
            provider_id.as_deref(),
            model_id.as_deref(),
            image_provider_id.as_deref(),
            image_model_id.as_deref(),
            vision_provider_id.as_deref(),
            vision_model_id.as_deref(),
            decision_provider_id.as_deref(),
            decision_model_id.as_deref(),
        )?
    };

    let _ = app.emit("collaborator:created", json!({
        "parentId": real_parent_id,
        "collaborator": collab,
    }));
    let _ = app.emit("collaborators:changed", json!({
        "parentId": real_parent_id,
    }));
    let _ = app.emit("subagent:created", json!({
        "parentId": real_parent_id,
        "subagent": collab,
    }));
    let _ = app.emit("subagents:changed", json!({
        "parentId": real_parent_id,
    }));

    Ok(collab)
}

#[tauri::command]
pub fn update_collaborator(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    collaborator_id: String,
    title: String,
    role: String,
    task_prompt: String,
    dispatch_rule: Option<String>,
    subpath: Option<String>,
    workspace_path: Option<String>,
    auto_report: Option<bool>,
    provider_id: Option<String>,
    model_id: Option<String>,
    image_provider_id: Option<String>,
    image_model_id: Option<String>,
    vision_provider_id: Option<String>,
    vision_model_id: Option<String>,
    decision_provider_id: Option<String>,
    decision_model_id: Option<String>,
) -> Result<Session, String> {
    let parent_id = {
        let db = state.db.lock();
        let s = store::get_session(&db, &collaborator_id)?.ok_or("协作者不存在")?;
        if s.session_type != "collaborator" {
            return Err("仅支持编辑协作者".into());
        }
        s.parent_session_id.ok_or("协作者未关联父会话")?
    };

    let parent_ws = {
        let db = state.db.lock();
        store::get_session(&db, &parent_id)?
            .map(|p| p.workspace_path)
            .unwrap_or_default()
    };

    let sub_workspace = if let Some(ref ws) = workspace_path.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let p = std::path::Path::new(ws);
        if p.is_absolute() {
            ws.to_string()
        } else {
            std::path::Path::new(&parent_ws).join(p).to_string_lossy().to_string()
        }
    } else {
        parent_ws
    };

    let auto_report_val = auto_report.unwrap_or(true);
    let task_desc = if let Some(ref p) = subpath.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !task_prompt.contains("（重点关注子目录：") {
            format!("{task_prompt}\n（重点关注子目录：`{p}`）")
        } else {
            task_prompt
        }
    } else {
        task_prompt
    };

    let collab = {
        let db = state.db.lock();
        store::update_collaborator_session(
            &db,
            &collaborator_id,
            &title,
            &role,
            &task_desc,
            dispatch_rule.as_deref(),
            &sub_workspace,
            auto_report_val,
            provider_id.as_deref(),
            model_id.as_deref(),
            image_provider_id.as_deref(),
            image_model_id.as_deref(),
            vision_provider_id.as_deref(),
            vision_model_id.as_deref(),
            decision_provider_id.as_deref(),
            decision_model_id.as_deref(),
        )?
    };

    let _ = app.emit("collaborator:updated", json!({
        "parentId": parent_id,
        "collaborator": collab,
    }));
    let _ = app.emit("collaborators:changed", json!({
        "parentId": parent_id,
    }));
    let _ = app.emit("subagents:changed", json!({
        "parentId": parent_id,
    }));
    let _ = app.emit("session:update", &collab);

    Ok(collab)
}

#[tauri::command]
pub fn set_session_models(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    session_id: String,
    provider_id: Option<String>,
    model_id: Option<String>,
    image_provider_id: Option<String>,
    image_model_id: Option<String>,
    vision_provider_id: Option<String>,
    vision_model_id: Option<String>,
    decision_provider_id: Option<String>,
    decision_model_id: Option<String>,
) -> Result<Session, String> {
    let db = state.db.lock();
    let updated = store::update_session_models(
        &db,
        &session_id,
        provider_id.as_deref(),
        model_id.as_deref(),
        image_provider_id.as_deref(),
        image_model_id.as_deref(),
        vision_provider_id.as_deref(),
        vision_model_id.as_deref(),
        decision_provider_id.as_deref(),
        decision_model_id.as_deref(),
    )?;
    drop(db);

    let _ = app.emit("session:update", &updated);
    let _ = app.emit("sessions:changed", json!({ "updated": session_id }));
    if updated.session_type == "collaborator" {
        let _ = app.emit("collaborator:updated", &updated);
        if let Some(ref pid) = updated.parent_session_id {
            let _ = app.emit("collaborators:changed", json!({ "parentId": pid }));
        }
    }
    Ok(updated)
}

#[tauri::command]
pub fn set_session_reasoning_effort(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    session_id: String,
    reasoning_effort: Option<String>,
) -> Result<Session, String> {
    let db = state.db.lock();
    let updated = store::set_session_reasoning_effort(
        &db,
        &session_id,
        reasoning_effort.as_deref(),
    )?;
    drop(db);

    let _ = app.emit("session:update", &updated);
    let _ = app.emit("sessions:changed", json!({ "updated": session_id }));
    if updated.session_type == "collaborator" {
        let _ = app.emit("collaborator:updated", &updated);
        if let Some(ref pid) = updated.parent_session_id {
            let _ = app.emit("collaborators:changed", json!({ "parentId": pid }));
        }
    }
    Ok(updated)
}

#[tauri::command]
pub fn set_collaborator_auto_report(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    collaborator_id: String,
    auto_report: bool,
) -> Result<(), String> {
    let parent_id = {
        let db = state.db.lock();
        store::update_collaborator_auto_report(&db, &collaborator_id, auto_report)?;
        store::get_session(&db, &collaborator_id)?.and_then(|s| s.parent_session_id)
    };
    if let Some(pid) = parent_id {
        let _ = app.emit("collaborators:changed", json!({"parentId": pid}));
    }
    Ok(())
}

pub async fn do_report_collaborator_increment(
    app: &AppHandle,
    collaborator_id: &str,
) -> Result<String, String> {
    let state = app.state::<crate::AppState>();
    let (parent_id, report_prompt, new_watermark_id) = {
        let db = state.db.lock();
        let collab = store::get_session(&db, collaborator_id)?.ok_or("协作者不存在")?;
        let parent_id = collab.parent_session_id.ok_or("该会话没有关联的父会话")?;
        let msgs = store::get_messages(&db, collaborator_id, None, 100)?;

        let slice: Vec<&crate::models::Message> = if let Some(ref w_id) = collab.last_reported_msg_id {
            if let Some(pos) = msgs.iter().position(|m| &m.id == w_id) {
                msgs[pos + 1..].iter().collect()
            } else {
                msgs.iter().collect()
            }
        } else {
            msgs.iter().collect()
        };

        if slice.is_empty() {
            return Ok("自上次汇报以来暂无新增对话。".into());
        }

        let last_assistant = slice
            .iter()
            .rev()
            .find(|m| m.role == "assistant" && !m.content.as_deref().unwrap_or("").is_empty());

        let (last_reply, new_watermark_id) = match last_assistant {
            Some(m) => (m.content.as_deref().unwrap_or(""), m.id.clone()),
            None => return Ok("协作者尚未生成有效产出，暂无需汇报。".into()),
        };

        let mut touched_files = std::collections::BTreeSet::new();
        for m in &slice {
            for te in &m.tool_events {
                if ["write_file", "edit_file", "apply_diff"].contains(&te.tool_name.as_str()) {
                    if let Some(p) = te.params.get("path").and_then(|v| v.as_str()) {
                        touched_files.insert(p.to_string());
                    }
                }
            }
        }
        let touched_str = if touched_files.is_empty() {
            String::new()
        } else {
            let list = touched_files.into_iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ");
            format!("涉及改动文件：{}\n", list)
        };

        let role = collab.subagent_role.as_deref().unwrap_or("协作者");
        let prompt = format!(
            "【协作者成果汇报 - {} ({})】\n{}\n{}\n请主 Agent 审阅以上增量产出，进行集成检验并继续推进后续工作。",
            collab.title, role, touched_str, last_reply
        );
        (parent_id, prompt, new_watermark_id)
    };

    send_message(
        state,
        app.clone(),
        Some(parent_id.clone()),
        report_prompt,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    {
        let state = app.state::<crate::AppState>();
        let db = state.db.lock();
        let _ = store::update_collaborator_watermark(&db, collaborator_id, &new_watermark_id);
    }

    let _ = app.emit("collaborator:reported", json!({
        "collaboratorId": collaborator_id,
        "parentId": parent_id,
        "lastReportedMsgId": new_watermark_id,
    }));
    let _ = app.emit("collaborators:changed", json!({
        "parentId": parent_id,
    }));

    Ok("已成功将增量成果汇报发送至主会话！".into())
}

#[tauri::command]
pub async fn report_collaborator_increment(
    app: AppHandle,
    collaborator_id: String,
) -> Result<String, String> {
    do_report_collaborator_increment(&app, &collaborator_id).await
}

#[tauri::command]
pub async fn report_subagent_to_parent(
    app: AppHandle,
    subagent_id: String,
) -> Result<String, String> {
    do_report_collaborator_increment(&app, &subagent_id).await
}

/// 手动关闭正在执行的控制台命令进程
#[tauri::command]
pub fn kill_command(
    _app: AppHandle,
    state: State<'_, crate::AppState>,
    event_id: String,
) -> Result<(), String> {
    let rc_opt = {
        let mut cmds = state.running_commands.lock();
        cmds.remove(&event_id)
    };
    if let Some(rc) = rc_opt {
        if let Some(pid) = rc.pid {
            crate::tools::kill_process_tree(pid);
        }
        let _ = rc.tx.send(());
    } else if let Some(session_id) = state.find_session_by_tool_event_id(&event_id) {
        // 未在活跃进程表（如历史崩溃/重启遗留、已退出的孤立事件）：
        // 从会话专属库兜底修正状态为 failed，并附带 messageSeq 广播 tool:update
        let updated = state
            .with_session_db(&session_id, |conn| {
                let Some((mut ev, _)) = store::get_tool_event_with_session(conn, &event_id)? else {
                    return Ok(None);
                };
                if ev.status == "running" || ev.status == "pending_approval" {
                    ev.status = "failed".to_string();
                    let msg = "[控制台进程未在运行，已清理状态]".to_string();
                    ev.result_text = Some(msg.clone());
                    let _ = store::update_tool_event(conn, &ev.id, "failed", Some(&msg), None);
                    let msg_seq = store::get_message_seq(conn, &ev.message_id).ok().flatten();
                    return Ok(Some((ev, msg_seq)));
                }
                Ok(None)
            })
            .ok()
            .flatten();
        if let Some((ev, msg_seq)) = updated {
            let mut payload = json!({"sessionId": session_id, "event": ev});
            if let Some(seq) = msg_seq {
                payload["messageSeq"] = json!(seq);
            }
            state.emit("tool:update", &payload);
        }
    }
    Ok(())
}

/// 编辑并重新发送最后一条用户消息（自动回退本次提问产生的所有代码修改）
#[tauri::command]
pub async fn edit_and_resend(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: String,
    message_id: String,
    new_text: String,
    attachments: Option<Vec<crate::models::Attachment>>,
) -> Result<(), String> {
    if is_run_active(&state, &session_id) {
        return Err("Agent 正在运行，无法编辑重发".into());
    }
    let text = new_text.trim().to_string();
    let has_attachments = attachments.as_ref().map(|a| !a.is_empty()).unwrap_or(false);
    if text.is_empty() && !has_attachments {
        return Err("消息内容与附件不能同时为空".into());
    }

    // 1. 校验消息归属、合并边界，并收集待回退的代码快照
    //    （快照必须在删除消息与快照元数据之前收集）
    //    注意：sessions 元数据在 catalog 主库，messages/tool_file_snapshots 在会话专属分库，
    //    两者必须分别用 state.db / with_session_db 访问，否则会查空导致静默失效。
    let (ws, data_dir, target_seq, snaps_to_revert) = {
        let (ws, dir, merged_seq) = {
            let db = state.db.lock();
            let session = store::get_session(&db, &session_id)?
                .ok_or_else(|| format!("会话未找到: {session_id}"))?;
            let dir = {
                let lock = state.data_dir.lock();
                lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
            };
            (PathBuf::from(session.workspace_path), dir, session.merged_seq)
        };
        let (seq, snaps) = state.with_session_db(&session_id, |conn| {
            let m = store::get_message(conn, &message_id)?
                .filter(|m| m.session_id == session_id && m.role == "user" && !m.queued)
                .ok_or("仅支持编辑会话内的用户消息")?;
            // 临时空间对话：合并点（含）之前的消息永久不可编辑重发
            if let Some(boundary) = merged_seq {
                if m.seq <= boundary {
                    return Err("合并前的消息不可编辑".to_string());
                }
            }
            let snaps = store::list_snapshots_after_seq(conn, &session_id, m.seq)?;
            Ok((m.seq, snaps))
        })?;
        (ws, dir, seq, snaps)
    };

    // 2. 自动无损还原该提问及后续所产生的所有代码修改（确定性回退到提问前状态）
    if !snaps_to_revert.is_empty() {
        let _ = crate::snapshot_revert::revert_snapshots(&ws, &data_dir, &snaps_to_revert, true).await;
    }

    // 3. 更新用户消息正文并安全作废后续消息与历史记录
    //    messages / tool_events / tool_file_snapshots / llm_requests / session_compactions
    //    全在会话专属分库，必须走 with_session_db；touch_session 打的是 catalog 主库 sessions 表。
    state.with_session_db(&session_id, |conn| {
        store::update_message_content_and_attachments(conn, &message_id, &text, attachments.as_deref())?;
        store::delete_messages_after(conn, &session_id, target_seq)?;
        Ok(())
    })?;
    {
        let db = state.db.lock();
        store::touch_session(&db, &session_id)?;
    }
    let _ = app.emit("messages:changed", json!({"sessionId": session_id}));
    emit_session(&state, &app, &session_id);
    agent::spawn_session_task(app.clone(), session_id, Some(message_id));
    Ok(())
}

// ---------- 运行状态 ----------

/// 全局运行中的会话列表：界面刷新后前端据此恢复各会话的“运行中”状态显示
///
/// 【真源纠偏】原实现用 catalog 主库句柄查询 `runs` 表，但 runs 行实际写在
/// `sessions/<id>/session.db` 会话专属分库（写入路径见 `agent/mod.rs` 的
/// `state.with_session_db`），跨库查询恒返回空 —— 这正是「刷新后侧栏运行态全灭」的根因。
/// 现改为读取进程内 `handles` 表（`AppState::running_sessions`），O(活跃会话数) 内存遍历，
/// 不依赖事件送达、不触碰全局 `db` 锁（避免 MODE_SINGLE 下死锁风险）。
#[tauri::command]
pub fn list_running_sessions(
    state: State<'_, crate::AppState>,
) -> Result<Vec<RunningSession>, String> {
    Ok(state
        .running_sessions()
        .into_iter()
        .map(|(session_id, run_id)| RunningSession { session_id, run_id })
        .collect())
}


// ---------- 审批 ----------

#[tauri::command]
pub fn respond_approval(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    event_id: String,
    decision: String,
    reason: Option<String>,
) -> Result<(), String> {
    let d = crate::approval::Decision::from_str(&decision, reason.clone()).ok_or("无效的审批决定")?;
    let pending = state.approvals.lock().remove(&event_id);
    if let Some(p) = pending {
        let session_id = p.session_id.clone();
        // 人工确认 → 重置该会话的最大步数自动追加额度（护栏语义：确认一次可再自动 3 次）
        state.auto_step_ext_count.lock().remove(&session_id);
        let _ = p.tx.send(d);
        // 必须广播 resolved：否则快照/前端 store 残留"幽灵待审批"，重进会话会被重新拉回
        state.emit(
            "approval:resolved",
            &json!({
                "eventId": event_id,
                "sessionId": session_id,
                "ownerSessionId": p.owner_session_id,
                "decision": decision,
            }),
        );
        let _ = app;
        Ok(())
    } else {
        Err("审批请求不存在或已处理".into())
    }
}

/// 列出指定归属会话下的所有侧栏待办（工具审批 / 步数扩展 / 上下文压缩）。
///
/// 全部来自后端内存 map，天然不产生幽灵条目：审批被处理即从 map 移除，列表随之消失。
/// 前端错过实时事件后，调用本命令即可权威自愈。
#[tauri::command]
pub fn list_sidebar_pending(
    state: State<'_, crate::AppState>,
    owner_session_id: String,
) -> Result<Vec<crate::models::SidebarPendingItem>, String> {
    let mut out: Vec<crate::models::SidebarPendingItem> = Vec::new();
    {
        let map = state.approvals.lock();
        for p in map.values() {
            if p.owner_session_id != owner_session_id {
                continue;
            }
            out.push(crate::models::SidebarPendingItem::Approval {
                req: p.req.clone(),
                settled: p.settled,
                settled_note: p.settled_note.clone(),
            });
        }
    }
    {
        let map = state.compactions.lock();
        for p in map.values() {
            if p.owner_session_id != owner_session_id {
                continue;
            }
            out.push(crate::models::SidebarPendingItem::Compaction {
                req: p.req.clone(),
                settled: p.settled,
            });
        }
    }
    Ok(out)
}

/// 暂停上下文压缩倒计时（用户在侧栏点「查看」时调用），转为手动模式：永不自动超时。
#[tauri::command]
pub fn pause_compaction(state: State<'_, crate::AppState>, event_id: String) -> Result<(), String> {
    let map = state.compactions.lock();
    let p = map.get(&event_id).ok_or("压缩请求不存在或已处理")?;
    p.pause_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// 用户确认「已自动应用 / 已自动通过」的 settled 条目，移除并广播 resolved。
#[tauri::command]
pub fn acknowledge_settled(
    state: State<'_, crate::AppState>,
    event_id: String,
) -> Result<(), String> {
    // 先尝试审批表
    if let Some(p) = state.approvals.lock().remove(&event_id) {
        state.emit(
            "approval:resolved",
            &json!({
                "eventId": event_id,
                "sessionId": p.session_id,
                "ownerSessionId": p.owner_session_id,
                "decision": "acknowledged",
            }),
        );
        return Ok(());
    }
    // 再尝试压缩表
    if let Some(p) = state.compactions.lock().remove(&event_id) {
        state.emit(
            "compaction:resolved",
            &json!({
                "eventId": event_id,
                "sessionId": p.session_id,
                "ownerSessionId": p.owner_session_id,
                "approved": true,
            }),
        );
        return Ok(());
    }
    Err("待办条目不存在或已处理".into())
}

#[tauri::command]
pub fn respond_compaction(
    state: State<'_, crate::AppState>,
    _app: AppHandle,
    event_id: String,
    approved: bool,
    final_summary: String,
) -> Result<(), String> {
    let pending = state.compactions.lock().remove(&event_id);
    if let Some(p) = pending {
        state.snapshot.set_pending_compaction(&p.session_id, None);
        let _ = p.tx.send(crate::models::CompactionDecision {
            approved,
            final_summary,
        });
        state.emit("compaction:resolved", &json!({ "eventId": event_id, "approved": approved, "sessionId": p.session_id, "ownerSessionId": p.owner_session_id }));
        Ok(())
    } else {
        Err("压缩请求不存在或已处理".into())
    }
}

#[tauri::command]
pub fn respond_intent_intervention(
    _state: State<'_, crate::AppState>,
    _id: String,
    _action: String,
    _hint: Option<String>,
) -> Result<(), String> {
    // 门控已彻底下线，保持命令空实现兼容前端旧调用
    Ok(())
}

#[tauri::command]
pub async fn run_direct_decision(
    state: State<'_, crate::AppState>,
    session_id: String,
    kind: String,
    prompt: String,
    options: Option<Vec<String>>,
    rubric: Option<Vec<String>>,
) -> Result<crate::jev::DecisionExecutionResult, String> {
    let session = {
        let db = state.db.lock();
        crate::store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话不存在: {session_id}"))?
    };

    let parent_session = if let Some(ref pid) = session.parent_session_id {
        let db = state.db.lock();
        crate::store::get_session(&db, pid).ok().flatten()
    } else {
        None
    };

    let settings = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        crate::store::get_settings_with_secrets(&db, &master)?
    };

    let route = crate::models::resolve_decision_route(
        Some(&session),
        parent_session.as_ref(),
        &settings,
        None,
    )?;

    crate::jev::execute_decision_pipeline(
        &route,
        &kind,
        &prompt,
        &prompt,
        options,
        rubric,
        settings.effective_proxy_url(),
    )
    .await
}

#[tauri::command]
pub fn list_session_compactions(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<Vec<crate::models::SessionCompaction>, String> {
    state.with_session_db(&session_id, |conn| {
        crate::store::list_session_compactions(conn, &session_id)
    })
}

#[tauri::command]
pub fn get_context_viewport(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<crate::context::ContextViewport, String> {
    let limit = {
        let db = state.db.lock();
        let settings = crate::store::get_settings(&db).unwrap_or_default();
        crate::context::resolve_session_context_limit(&db, &settings, &session_id)
    };
    let is_running = is_run_active(&state, &session_id);
    state.with_session_db(&session_id, |conn| {
        crate::context::evaluate_context_viewport(conn, limit, &session_id, Some(is_running))
    })
}

#[tauri::command]
pub async fn trigger_compaction(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: String,
    focus: Option<String>,
) -> Result<bool, String> {
    let cfg = {
        let db = state.db.lock();
        let master = state.master_key.lock();
        let settings = crate::store::get_settings_with_secrets(&db, &master)?;
        crate::context::resolve_session_llm_cfg(&db, &settings, &session_id)?
    };
    crate::context::propose_and_execute_compaction(
        &app,
        &state,
        &session_id,
        &cfg,
        focus.as_deref(),
        true,
        crate::context::CompactionConfirmPolicy::PromptUserWithTimeout,
    )
    .await
}

/// 兼容 RPC（server.rs）：基于会话权威看板推导只读投影返回当前轮次 todo/plan 步骤，绝不副作用篡改历史事件
#[tauri::command]
pub fn get_session_todos(state: State<'_, crate::AppState>, session_id: String) -> Result<Value, String> {
    let workspace_path = {
        let db = state.db.lock();
        store::get_session(&db, &session_id)
            .ok()
            .flatten()
            .map(|s| s.workspace_path)
            .unwrap_or_default()
    };
    let ws = Path::new(&workspace_path);
    let board = state
        .with_session_db(&session_id, |conn| {
            Ok(crate::plan::derive_current_board(conn, ws, &session_id))
        })
        .unwrap_or(None);

    match board {
        Some(b) => {
            let todos: Vec<Value> = b
                .items
                .into_iter()
                .map(|it| {
                    serde_json::json!({
                        "content": it.content,
                        "status": it.status,
                    })
                })
                .collect();
            Ok(serde_json::json!({ "todos": todos }))
        }
        None => Ok(Value::Null),
    }
}

// ---------- 临时空间 ----------

/// 为项目生成临时空间计划（仅地址，不创建目录）。git 不可用时拒绝并给出安装提示。
#[tauri::command]
pub fn alloc_temp_code(state: State<'_, crate::AppState>, project_id: String) -> Result<TempAlloc, String> {
    let data_dir = state
        .data_dir
        .lock()
        .clone()
        .ok_or("数据目录不可用")?;
    let (project, links) = {
        let db = state.db.lock();
        (
            store::get_project(&db, &project_id)?.ok_or("项目不存在")?,
            store::list_project_links(&db, &project_id)?,
        )
    };
    crate::temp::alloc(&data_dir, &project, &links)
}

/// 临时空间运行时状态：驱动临时目录 / 合并 / 清空按钮的禁用态
#[tauri::command]
pub fn get_temp_info(state: State<'_, crate::AppState>, session_id: String) -> Result<TempInfo, String> {
    let db = state.db.lock();
    let s = store::get_session(&db, &session_id)?.ok_or("会话不存在")?;
    Ok(crate::temp::temp_info(&db, &s))
}

/// 变更列表（弹窗左侧）：按项目分组 + 增删行数统计
#[tauri::command]
pub fn list_temp_changes(state: State<'_, crate::AppState>, session_id: String) -> Result<TempChanges, String> {
    let manifest = {
        let db = state.db.lock();
        let s = store::get_session(&db, &session_id)?.ok_or("会话不存在")?;
        if !s.is_temp {
            return Err("该对话不是临时空间对话".into());
        }
        crate::temp::load_manifest(&db, &session_id)?.ok_or("临时空间清单缺失")?
    };
    crate::temp::list_temp_changes(&manifest)
}

/// 单文件 diff（弹窗右侧；path 必须在变更清单内）
#[tauri::command]
pub fn get_temp_change_diff(
    state: State<'_, crate::AppState>,
    session_id: String,
    project_key: String,
    path: String,
) -> Result<TempFileDiff, String> {
    let manifest = {
        let db = state.db.lock();
        let s = store::get_session(&db, &session_id)?.ok_or("会话不存在")?;
        if !s.is_temp {
            return Err("该对话不是临时空间对话".into());
        }
        crate::temp::load_manifest(&db, &session_id)?.ok_or("临时空间清单缺失")?
    };
    let entry = manifest
        .projects
        .iter()
        .find(|p| p.key == project_key)
        .ok_or("临时空间中不存在该项目")?;
    crate::temp::file_diff(entry, &path)
}

/// 合并：把临时空间的变更写回各项目原目录（冲突走 AI 智能合并）。
/// from_agent=true 时为 Agent 工具的透传调用（运行互斥检查跳过，审批已在工具层完成）
#[tauri::command]
pub async fn merge_temp_space(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: String,
    from_agent: Option<bool>,
) -> Result<MergeSummary, String> {
    if from_agent.unwrap_or(false) {
        return crate::temp::merge_from_agent(&state, &app, &session_id).await;
    }
    crate::temp::merge_space(&state, &app, &session_id).await
}

/// 清空临时空间：删除整个随机码目录（含全部项目副本）。
/// 删除整棵目录（大量小文件）是长耗时纯阻塞 IO：同步命令会在主线程执行导致界面冻结闪现，
/// 直接在 async fn 里内联执行又会占死 tokio worker，故放入 spawn_blocking 的阻塞线程池执行
#[tauri::command]
pub async fn clear_temp_space(app: AppHandle, session_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<crate::AppState>();
        crate::temp::clear_space(&state, &app, &session_id)
    })
    .await
    .map_err(|e| format!("清空临时空间任务失败: {e}"))?
}

// ---------- 打开目录与路径探测 ----------

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PathInspectResult {
    pub exists: bool,
    pub is_dir: bool,
    pub is_file: bool,
    pub abs_path: String,
    pub file_name: String,
}

fn find_file_in_workspace(ws: &Path, file_name: &str) -> Option<PathBuf> {
    let mut dirs = vec![ws.to_path_buf()];
    let mut depth = 0;
    while !dirs.is_empty() && depth < 5 {
        let mut next_dirs = Vec::new();
        for d in dirs {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if ft.is_dir() {
                    if !name_str.starts_with('.') && name_str != "node_modules" && name_str != "target" && name_str != "dist" {
                        next_dirs.push(entry.path());
                    }
                } else if ft.is_file() && name_str.eq_ignore_ascii_case(file_name) {
                    return Some(entry.path());
                }
            }
        }
        dirs = next_dirs;
        depth += 1;
    }
    None
}

/// 检查路径属性与存在性（支持工作区上下文与快速模糊检索）
#[tauri::command]
pub fn inspect_path(
    state: State<'_, crate::AppState>,
    path: String,
    workspace_path: Option<String>,
) -> PathInspectResult {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let raw_path = Path::new(raw_trimmed);

    let mut resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else if let Some(ref ws) = workspace_path {
        if !ws.trim().is_empty() {
            Path::new(ws.trim()).join(raw_path)
        } else if let Some(d) = state.data_dir.lock().as_ref() {
            d.join(raw_path)
        } else {
            PathBuf::from(raw_trimmed)
        }
    } else if let Some(d) = state.data_dir.lock().as_ref() {
        d.join(raw_path)
    } else {
        PathBuf::from(raw_trimmed)
    };

    let mut exists = resolved.exists();

    // 如果未直接存在，且在工作区中，并且是一个纯文件名（如 App.tsx），尝试浅层模糊检索
    if !exists && !raw_trimmed.contains('/') && !raw_trimmed.contains('\\') {
        if let Some(ref ws) = workspace_path {
            let ws_p = Path::new(ws.trim());
            if ws_p.exists() {
                if let Some(found) = find_file_in_workspace(ws_p, raw_trimmed) {
                    resolved = found;
                    exists = true;
                }
            }
        }
    }

    let is_dir = resolved.is_dir();
    let is_file = resolved.is_file();
    let file_name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| raw_trimmed.to_string());
    let abs_path = resolved.to_string_lossy().replace('\\', "/");

    PathInspectResult {
        exists,
        is_dir,
        is_file,
        abs_path,
        file_name,
    }
}

/// 在系统文件管理器中打开目录或定位文件
#[tauri::command]
pub fn open_dir(
    state: State<'_, crate::AppState>,
    path: String,
    workspace_path: Option<String>,
) -> Result<(), String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let raw_path = Path::new(raw_trimmed);
    let resolved = if raw_path.is_absolute() {
        PathBuf::from(raw_trimmed)
    } else if let Some(ref ws) = workspace_path {
        if !ws.trim().is_empty() {
            Path::new(ws.trim()).join(raw_path)
        } else if let Some(d) = state.data_dir.lock().as_ref() {
            d.join(raw_path)
        } else {
            PathBuf::from(raw_trimmed)
        }
    } else if let Some(d) = state.data_dir.lock().as_ref() {
        d.join(raw_path)
    } else if !raw_path.exists() && crate::temp::rel_temp_path(raw_path).is_some() {
        if let Some(d) = state.data_dir.lock().as_ref() {
            crate::temp::adapt_temp_path(raw_path, d)
        } else {
            PathBuf::from(raw_trimmed)
        }
    } else {
        PathBuf::from(raw_trimmed)
    };
    let mut p = resolved.clone();
    // 若目标路径不存在，自动向上寻找最近存在的父目录
    while !p.exists() {
        match p.parent() {
            Some(parent) if parent != p => p = parent.to_path_buf(),
            _ => return Err(format!("目录不存在: {}", resolved.display())),
        }
    }

    #[cfg(windows)]
    {
        if p.is_file() {
            let win_path = p.to_string_lossy().replace('/', "\\");
            let arg = format!("/select,{}", win_path);
            let res = std::process::Command::new("explorer")
                .arg(arg)
                .spawn();
            if res.is_ok() {
                return Ok(());
            }
        }
        let target_dir = if p.is_file() {
            p.parent().unwrap_or(&p)
        } else {
            &p
        };
        let win_path = target_dir.to_string_lossy().replace('/', "\\");
        let res = std::process::Command::new("explorer")
            .arg(&win_path)
            .spawn();
        if let Err(e) = res {
            std::process::Command::new("cmd")
                .args(["/c", "start", "", &win_path])
                .spawn()
                .map_err(|e2| format!("打开目录失败: {e}; 备用启动亦失败: {e2}"))?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if p.is_file() {
            let res = std::process::Command::new("open")
                .args(["-R", &p.to_string_lossy()])
                .spawn();
            if res.is_ok() {
                return Ok(());
            }
        }
        let target_dir = if p.is_file() {
            p.parent().unwrap_or(&p)
        } else {
            &p
        };
        std::process::Command::new("open")
            .arg(target_dir)
            .spawn()
            .map_err(|e| format!("打开目录失败: {e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target_dir = if p.is_file() {
            p.parent().unwrap_or(&p)
        } else {
            &p
        };
        std::process::Command::new("xdg-open")
            .arg(target_dir)
            .spawn()
            .map_err(|e| format!("打开目录失败: {e}"))?;
    }
    Ok(())
}

// ---------- 数据目录 ----------

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DataStatus {
    /// 数据目录不可写，等待用户在界面中选择
    pub pending: bool,
    /// 当前生效的数据目录（pending 时为空）
    pub data_dir: Option<String>,
    /// 默认存放位置（程序同级 data\；开发构建为项目根目录 .dev-data\）
    pub default_dir: String,
    pub default_writable: bool,
    /// 是否使用了自定义目录（指针文件生效）
    pub is_custom: bool,
    /// pending 时不可写目录的提示信息
    pub unwritable_path: Option<String>,
}

#[tauri::command]
pub fn get_data_status(state: State<'_, crate::AppState>) -> DataStatus {
    DataStatus {
        pending: state.data_pending.load(Ordering::Relaxed),
        data_dir: state
            .data_dir
            .lock()
            .as_ref()
            .map(|p| p.display().to_string()),
        default_dir: state.default_data_dir.display().to_string(),
        default_writable: crate::paths::ensure_writable(&state.default_data_dir),
        is_custom: state.is_custom_dir.load(Ordering::Relaxed),
        unwritable_path: state.unwritable_path.clone(),
    }
}

/// 切换数据目录核心逻辑：迁移数据 → 打开新库 → 原地替换连接与主密钥（热切换，进程不退出）。
/// 全程持有 db 锁（锁序统一 db → master / data_dir），切换对外原子生效；
/// 调用方负责引导指针文件与前端刷新。
fn switch_data_dir(
    state: &crate::AppState,
    target: &std::path::Path,
    custom: bool,
) -> Result<(), String> {
    if let Some(cur) = state.data_dir.lock().clone() {
        if crate::paths::same_dir(&cur, target) {
            return Ok(()); // 与当前目录一致，无需迁移
        }
    }
    let mut db = state.db.lock();
    let mut master = state.master_key.lock();
    let target_db = target.join("harness_mini.db");
    let reuse_existing = target_db.exists();
    if !reuse_existing {
        // 把当前数据迁往目标：目标密钥必须与被迁移数据一致，
        // 清除目标残留密钥文件并随迁当前密钥（内存哨兵库无密钥文件，稍后生成新钥重加密）
        let _ = std::fs::remove_file(target.join("secret.key"));
        if let Some(cur) = state.data_dir.lock().clone() {
            let _ = crate::secrets::copy_key_file(&cur, target);
            let _ = crate::temp::copy_temp_projects_dir(&cur, target);
        }
    }
    let new_master = crate::secrets::load_or_create_master_key(target)?;
    let new_conn = if reuse_existing {
        // 目标已有库：视为复用该目录既有数据（其密文以目标自身密钥解密）
        store::open_db(&target_db)?
    } else if state.data_dir.lock().is_some() {
        // 真实库：VACUUM INTO 一致性快照迁往新目录后打开
        let sql = format!("VACUUM INTO '{}'", target_db.to_string_lossy().replace('\'', "''"));
        db.execute(&sql, []).map_err(|e| format!("迁移数据失败: {e}"))?;
        store::open_db(&target_db)?
    } else {
        // 内存哨兵库（启动时目录不可写）：新建目标库，搬运设置与 API Key（重加密）
        let new_db = store::open_db(&target_db)?;
        store::copy_settings_and_secrets(&db, &new_db, &master, &new_master)?;
        new_db
    };
    let _ = crate::temp::rebase_temp_storage(&new_conn, target);
    // 存储模式随新目录的库重新加载（在连接被移入 state 前读取）
    let new_storage_mode = crate::store::core::get_storage_mode(&new_conn);
    *db = new_conn; // 旧连接随之关闭，旧目录数据保留为备份
    *master = new_master;
    drop(db);
    drop(master);
    *state.data_dir.lock() = Some(target.to_path_buf());
    state.data_pending.store(false, Ordering::Relaxed);
    state.is_custom_dir.store(custom, Ordering::Relaxed);
    // 日志写线程随数据目录热切换（旧写线程把队列存量刷完即退出，不丢已入队数据）
    *state.log_writer.lock() = crate::store::logs::LogWriter::new(crate::store::logs::logs_root(target));
    // 存储模式随新目录的库重新加载
    state.storage_mode.store(new_storage_mode, Ordering::Relaxed);
    Ok(())
}

/// 切换数据目录：校验可写性与运行状态 → 迁移并热切换 → 写入引导指针。
/// 前端收到成功返回后整页刷新即生效，无需重启进程。
#[tauri::command]
pub fn set_data_dir(state: State<'_, crate::AppState>, app: AppHandle, path: String) -> Result<(), String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("目录不能为空".into());
    }
    let new_dir = std::path::PathBuf::from(path);
    if !crate::paths::ensure_writable(&new_dir) {
        return Err(format!("所选目录不可写：{path}"));
    }
    if crate::agent::any_run_active(&state) {
        return Err("有会话任务正在运行，请先停止后再切换数据目录".into());
    }
    switch_data_dir(&state, &new_dir, true)?;
    crate::paths::write_pointer(&app, &new_dir)?;
    Ok(())
}

/// 恢复默认数据目录：校验默认位置可写 → 清除引导指针 → 热切换回默认目录
#[tauri::command]
pub fn reset_data_dir(state: State<'_, crate::AppState>, app: AppHandle) -> Result<(), String> {
    let default_dir = state.default_data_dir.clone();
    if !crate::paths::ensure_writable(&default_dir) {
        return Err(format!("默认位置不可写：{}", default_dir.display()));
    }
    if crate::agent::any_run_active(&state) {
        return Err("有会话任务正在运行，请先停止后再切换数据目录".into());
    }
    crate::paths::clear_pointer(&app)?;
    switch_data_dir(&state, &default_dir, false)
}

#[tauri::command]
pub fn exit_app(app: AppHandle) {
    // 退出前只回收 catalog 的 WAL（2026-12-04）。
    // 刻意不遍历 382 个会话分库：那会拖慢用户点「退出」的感知（实测全量扫描 20s+），
    // 分库的 WAL 由启动 60s 后的 `checkpoint_all` 负责。此处在毫秒级完成。
    {
        let state = app.state::<crate::AppState>();
        let db = state.db.lock();
        crate::store::checkpoint_connection(&db);
    }
    app.exit(0);
}

/// 读取当前存储模式（single | hybrid | split）
#[tauri::command]
pub fn get_storage_mode(state: State<'_, crate::AppState>) -> Result<String, String> {
    let db = state.db.lock();
    Ok(match crate::store::core::get_storage_mode(&db) {
        crate::store::core::MODE_SINGLE => "single".into(),
        crate::store::core::MODE_SPLIT => "split".into(),
        _ => "hybrid".into(),
    })
}

/// 切换存储模式（步骤14 回滚开关）：需前端显式确认后调用。
/// single：读写一律 catalog（旧单库模式，未迁移数据保持可用）；
/// hybrid：有 bundle 走分库、无 bundle 回落 catalog（默认）；
/// split：同 hybrid 路由，日志库作为审计读的权威源。
#[tauri::command]
pub fn set_storage_mode(state: State<'_, crate::AppState>, mode: String) -> Result<(), String> {
    if crate::agent::any_run_active(&state) {
        return Err("有会话任务正在运行，请先停止后再切换存储模式".into());
    }
    {
        let db = state.db.lock();
        crate::store::core::set_storage_mode(&db, &mode)?;
    }
    let v = match mode.as_str() {
        "single" => crate::store::core::MODE_SINGLE,
        "split" => crate::store::core::MODE_SPLIT,
        _ => crate::store::core::MODE_HYBRID,
    };
    state.storage_mode.store(v, Ordering::Relaxed);
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeResult {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub freed_bytes: u64,
}

/// 统计单个库文件（含 -wal/-shm）的磁盘占用
fn db_disk_bytes(db_path: &Path) -> u64 {
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let mut p = db_path.to_path_buf().into_os_string();
        p.push(suffix);
        if let Ok(m) = std::fs::metadata(std::path::PathBuf::from(p)) {
            total += m.len();
        }
    }
    total
}

/// 手动执行数据库压缩与物理空间回收（步骤15 分库化改造）：
/// 1) core.db（catalog）始终 VACUUM；
/// 2) 会话分库仅对 >50MB 的大库执行 VACUUM（实测 39MB 阻塞 933ms，用户手动触发即显式同意），
///    日志库按 TTL 整月删除，不参与 VACUUM。
#[tauri::command]
pub fn optimize_database(state: State<'_, crate::AppState>) -> Result<OptimizeResult, String> {
    let data_dir = state.data_dir.lock().clone();
    let mut before_total: u64 = 0;
    let mut after_total: u64 = 0;

    // 1) core.db（catalog，恒定 MB 级）
    {
        let db_path = data_dir.as_ref().map(|d| d.join("harness_mini.db"));
        let db = state.db.lock();
        let before_stats = store::get_db_stats(&db, db_path.as_deref())?;
        let before = before_stats.file_size_bytes + before_stats.wal_size_bytes;
        store::vacuum_database(&db)?;
        let after_stats = store::get_db_stats(&db, db_path.as_deref())?;
        let after = after_stats.file_size_bytes + after_stats.wal_size_bytes;
        before_total += before;
        after_total += after;
    }

    // 2) 会话分库（sessions/{id}/session.db）
    if let Some(ref d) = data_dir {
        const SESSION_VACUUM_THRESHOLD: u64 = 50 * 1024 * 1024;
        if let Ok(entries) = std::fs::read_dir(d.join("sessions")) {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let db_path = entry.path().join("session.db");
                if !db_path.exists() {
                    continue;
                }
                let before = db_disk_bytes(&db_path);
                before_total += before;
                if before > SESSION_VACUUM_THRESHOLD {
                    let sid = entry.file_name().to_string_lossy().to_string();
                    // 优先复用连接池中的活跃连接，避免跨连接 VACUUM 的锁冲突
                    let vacuumed = match state.session_pool.get_or_open(d, &sid) {
                        Ok(conn_arc) => {
                            let conn = conn_arc.lock();
                            store::vacuum_database(&conn).is_ok()
                        }
                        Err(_) => match rusqlite::Connection::open(&db_path) {
                            Ok(conn) => {
                                let _ = conn.execute_batch(
                                    "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;",
                                );
                                store::vacuum_database(&conn).is_ok()
                            }
                            Err(_) => false,
                        },
                    };
                    if vacuumed {
                        eprintln!(
                            "[Optimize] 会话库 {} 已 VACUUM（{} MB）",
                            &sid[..sid.len().min(8)],
                            before / 1024 / 1024
                        );
                    }
                }
                after_total += db_disk_bytes(&db_path);
            }
        }
    }

    let freed = before_total.saturating_sub(after_total);
    Ok(OptimizeResult {
        before_bytes: before_total,
        after_bytes: after_total,
        freed_bytes: freed,
    })
}

/// 获取当前数据库状态与空间统计信息
#[tauri::command]
pub fn get_database_stats(state: State<'_, crate::AppState>) -> Result<store::DbStats, String> {
    let data_dir = state.data_dir.lock().clone();
    let db_path = data_dir.as_ref().map(|d| d.join("harness_mini.db"));
    let db = state.db.lock();
    store::get_db_stats(&db, db_path.as_deref())
}


// ---------- 成长演进 (agent_growths) ----------

#[tauri::command]
pub fn list_growths(
    state: State<'_, crate::AppState>,
    project_id: Option<String>,
    status: Option<String>,
) -> Result<Vec<GrowthItem>, String> {
    let db = state.db.lock();
    store::list_growths(&db, project_id.as_deref(), status.as_deref())
}

#[tauri::command]
pub fn update_growth_status(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    status: String,
) -> Result<(), String> {
    let item = {
        let db = state.db.lock();
        store::update_growth_status(&db, &id, &status)?;
        store::get_growth(&db, &id)?
    };
    if let Some(item) = item {
        let _ = app.emit("growth:updated", &item);
    }
    Ok(())
}

#[tauri::command]
pub fn update_growth_rule(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
    title: String,
    rule_content: String,
    category: String,
) -> Result<(), String> {
    let item = {
        let db = state.db.lock();
        store::update_growth_rule(&db, &id, &title, &rule_content, &category)?;
        store::get_growth(&db, &id)?
    };
    if let Some(item) = item {
        let _ = app.emit("growth:updated", &item);
    }
    Ok(())
}

#[tauri::command]
pub fn delete_growth(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    id: String,
) -> Result<(), String> {
    {
        let db = state.db.lock();
        store::delete_growth(&db, &id)?;
    }
    let _ = app.emit("growth:deleted", json!({ "id": id }));
    Ok(())
}

#[tauri::command]
pub fn trigger_growth_reflection(
    app: AppHandle,
    session_id: String,
    user_instruction: Option<String>,
) -> Result<(), String> {
    crate::growth::trigger_manual_reflection(app, session_id, user_instruction);
    Ok(())
}

// ==================== 技能工具 (Skills) ====================

#[tauri::command]
pub async fn list_project_skills(workspace_path: String) -> Result<Vec<SkillItem>, String> {
    if workspace_path.is_empty() {
        return Ok(Vec::new());
    }
    crate::skills::list_skills(Path::new(&workspace_path)).await
}

#[tauri::command]
pub async fn save_project_skill(
    workspace_path: String,
    name: String,
    description: String,
    script_type: String,
    content: String,
) -> Result<SkillItem, String> {
    if workspace_path.is_empty() {
        return Err("缺少工作区路径".into());
    }
    crate::skills::save_skill(
        Path::new(&workspace_path),
        &name,
        &description,
        &script_type,
        &content,
    )
    .await
}

#[tauri::command]
pub async fn delete_project_skill(
    workspace_path: String,
    skill_name: String,
) -> Result<(), String> {
    if workspace_path.is_empty() {
        return Err("缺少工作区路径".into());
    }
    crate::skills::delete_skill(Path::new(&workspace_path), &skill_name).await
}

// ==================== 交付自检 SOP ====================

#[tauri::command]
pub fn get_project_sop(
    state: State<'_, crate::AppState>,
    workspace_path: String,
    project_id: Option<String>,
) -> Result<ProjectSopInfo, String> {
    let ws = Path::new(&workspace_path);
    let (detected_stack, detected_default_cmd) = crate::sop::detect_project_stack(ws);

    let db = state.db.lock();
    let project = if let Some(pid) = project_id.as_deref().filter(|s| !s.is_empty()) {
        store::get_project(&db, pid)?
    } else if !workspace_path.is_empty() {
        store::find_project_by_path(&db, &workspace_path)?
    } else {
        None
    };

    if let Some(p) = project {
        let verify_cmd = p.sop_verify_cmd.unwrap_or_default();
        Ok(ProjectSopInfo {
            project_id: p.id,
            project_name: p.name,
            sop_verify_cmd: verify_cmd,
            sop_enabled: p.sop_enabled,
            detected_stack,
            detected_default_cmd,
        })
    } else {
        Ok(ProjectSopInfo {
            project_id: String::new(),
            project_name: if workspace_path.is_empty() {
                "未关联项目".into()
            } else {
                store::dir_name_of(&workspace_path)
            },
            sop_verify_cmd: String::new(),
            sop_enabled: true,
            detected_stack,
            detected_default_cmd,
        })
    }
}

#[tauri::command]
pub fn set_project_sop(
    state: State<'_, crate::AppState>,
    project_id: String,
    verify_cmd: Option<String>,
    enabled: bool,
) -> Result<(), String> {
    let db = state.db.lock();
    store::set_project_sop(&db, &project_id, verify_cmd.as_deref(), enabled)
}

#[tauri::command]
pub async fn run_workspace_sop(
    workspace_path: String,
    cmd: String,
) -> Result<String, String> {
    let ws = Path::new(&workspace_path);
    if !ws.exists() {
        return Err("工作区目录不存在".into());
    }
    let (ok, out) = crate::sop::run_verify_cmd(ws, &cmd, std::time::Duration::from_secs(60)).await?;
    if ok {
        Ok(format!("✅ 自检通过：\n{}", out))
    } else {
        Err(format!("❌ 自检失败：\n{}", out))
    }
}

#[tauri::command]
pub fn get_token_stats(
    state: State<'_, crate::AppState>,
    project_id: Option<String>,
    days: Option<u32>,
    start_date: Option<String>,
    end_date: Option<String>,
) -> Result<TokenStatsReport, String> {
    let db = state.db.lock();
    store::get_token_stats(
        &db,
        project_id.as_deref(),
        days,
        start_date.as_deref(),
        end_date.as_deref(),
    )
}

#[tauri::command]
pub fn get_session_active_state(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<crate::snapshot::SessionActiveState, String> {
    Ok(state.snapshot.get(&session_id))
}

#[tauri::command]
pub async fn read_file_base64(state: State<'_, crate::AppState>, path: String) -> Result<String, String> {
    read_file_base64_inner(Some(&state), &path).await
}

pub async fn read_file_base64_inner(state: Option<&crate::AppState>, path: &str) -> Result<String, String> {
    let mut clean = path.trim().to_string();

    // 1. 剔除常见的网络/协议前缀
    if let Some(stripped) = clean.strip_prefix("asset://localhost/") {
        clean = stripped.to_string();
    } else if let Some(stripped) = clean.strip_prefix("asset://") {
        clean = stripped.to_string();
    } else if let Some(stripped) = clean.strip_prefix("http://asset.localhost/") {
        clean = stripped.to_string();
    } else if let Some(stripped) = clean.strip_prefix("https://asset.localhost/") {
        clean = stripped.to_string();
    } else if let Some(stripped) = clean.strip_prefix("file:///") {
        clean = stripped.to_string();
    } else if let Some(stripped) = clean.strip_prefix("file://") {
        clean = stripped.to_string();
    }

    // 2. URL 百分号解码（如 %20, %3A, %5C 等）
    if clean.contains('%') {
        let mut out = Vec::with_capacity(clean.len());
        let bytes = clean.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(val) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..=i + 2]).unwrap_or(""), 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        if let Ok(decoded) = String::from_utf8(out) {
            clean = decoded;
        }
    }

    // 3. 针对 Windows 驱动器路径前有多余斜杠的处理，如 /D:/xxx -> D:/xxx
    if clean.starts_with('/') && clean.len() >= 3 && clean.chars().nth(2) == Some(':') {
        clean = clean[1..].to_string(); // ascii-safe: 上面已用 chars().nth(2)==Some(':') 判定,首字符 '/' 占 1 字节
    }

    let file_path = PathBuf::from(&clean);
    let resolved_path = if file_path.exists() {
        Some(file_path)
    } else if let Some(st) = state {
        let db = st.db.lock();
        let mut candidate = None;
        // 1. 尝试使用 settings.last_workspace_path 拼接相对路径
        if let Ok(settings) = store::get_settings(&db) {
            if let Some(ref ws) = settings.last_workspace_path {
                let p = Path::new(ws).join(&clean);
                if p.exists() {
                    candidate = Some(p);
                }
            }
        }
        // 2. 尝试从所有已保存项目中匹配工作区路径拼接
        if candidate.is_none() {
            if let Ok(projects) = store::list_projects(&db) {
                for p in projects {
                    if let Some(ref ws) = p.path {
                        let cand = Path::new(ws).join(&clean);
                        if cand.exists() {
                            candidate = Some(cand);
                            break;
                        }
                    }
                }
            }
        }
        // 3. 尝试从数据目录或 generated_images 目录查找
        if candidate.is_none() {
            let data_dir = st.data_dir.lock().clone().unwrap_or_else(|| st.default_data_dir.clone());
            let cand1 = data_dir.join(&clean);
            if cand1.exists() {
                candidate = Some(cand1);
            } else {
                let cand2 = data_dir.join("generated_images").join(&clean);
                if cand2.exists() {
                    candidate = Some(cand2);
                }
            }
        }
        candidate
    } else {
        None
    };

    let target_file = resolved_path.ok_or_else(|| format!("文件不存在: {}", clean))?;

    let bytes = tokio::fs::read(&target_file)
        .await
        .map_err(|e| format!("读取图片文件失败: {e}"))?;

    let ext = target_file
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mime = crate::models::resolve_image_mime(&bytes, (!ext.is_empty()).then_some(ext.as_str()));

    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{mime};base64,{b64}"))
}

// ---------- 任务方案计划中枢 commands ----------

#[tauri::command]
pub fn get_active_plan(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<Option<Value>, String> {
    let db = state.db.lock();
    let session = crate::store::get_session(&db, &session_id)?.ok_or("会话不存在")?;
    if session.workspace_path.is_empty() {
        return Ok(None);
    }
    let ws = std::path::Path::new(&session.workspace_path);
    let plan_opt = state.with_session_db(&session_id, |conn| {
        Ok(crate::plan::find_plan_file(ws, &session_id, None, Some(conn)))
    }).unwrap_or(None);
    if let Some((path, meta, body)) = plan_opt {
        let filename = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let steps = crate::plan::parse_steps_from_markdown(&body);
        Ok(Some(serde_json::json!({
            "meta": meta,
            "filename": filename,
            "body": body,
            "steps": steps,
        })))
    } else {
        // 容错兜底：若当前会话无进行中活动计划，回退查找该会话名下最近更新过的计划（如 completed 或 suspended），防止浮窗断崖式清空
        let pdir = crate::plan::plans_dir(ws);
        if pdir.exists() {
            if let Ok(entries) = std::fs::read_dir(&pdir) {
                let mut session_plans = Vec::new();
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
                        if let Ok(content) = std::fs::read_to_string(&path) {
                            let (meta, body) = crate::plan::parse_frontmatter(&content);
                            if meta.session_id == session_id {
                                session_plans.push((path, meta, body));
                            }
                        }
                    }
                }
                session_plans.sort_by(|a, b| b.1.updated_at.cmp(&a.1.updated_at));
                if let Some((path, meta, body)) = session_plans.into_iter().next() {
                    let filename = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
                    let steps = crate::plan::parse_steps_from_markdown(&body);
                    return Ok(Some(serde_json::json!({
                        "meta": meta,
                        "filename": filename,
                        "body": body,
                        "steps": steps,
                    })));
                }
            }
        }
        Ok(None)
    }
}

#[tauri::command]
pub fn get_current_board(
    state: State<'_, crate::AppState>,
    session_id: String,
) -> Result<Option<crate::plan::CurrentBoard>, String> {
    let session = {
        let db = state.db.lock();
        crate::store::get_session(&db, &session_id)?.ok_or("会话不存在")?
    };
    let ws = std::path::Path::new(&session.workspace_path);
    state.with_session_db(&session_id, |conn| {
        Ok(crate::plan::derive_current_board(conn, ws, &session_id))
    })
}

#[tauri::command]
pub fn list_workspace_plans(
    state: State<'_, crate::AppState>,
    workspace_path: String,
    session_id: Option<String>,
    include_archived: Option<bool>,
) -> Result<Vec<crate::plan::PlanSummary>, String> {
    if workspace_path.is_empty() {
        return Ok(Vec::new());
    }
    let db = state.db.lock();
    let ws = std::path::Path::new(&workspace_path);
    crate::plan::list_plans(ws, session_id.as_deref(), include_archived.unwrap_or(false), Some(&db))
}

#[tauri::command]
pub fn backfill_plan_sources(
    state: State<'_, crate::AppState>,
    workspace_path: String,
    session_id: String,
    include_archived: Option<bool>,
    apply: Option<bool>,
) -> Result<crate::plan::PlanBackfillReport, String> {
    if workspace_path.is_empty() {
        return Err("工作区路径不能为空".into());
    }
    let db = state.db.lock();
    let ws = std::path::Path::new(&workspace_path);
    crate::plan::backfill_plan_sources(
        &db,
        ws,
        &session_id,
        include_archived.unwrap_or(false),
        apply.unwrap_or(false),
    )
}

#[tauri::command]
pub fn switch_plan(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    workspace_path: String,
    session_id: String,
    plan_id: String,
) -> Result<String, String> {
    if workspace_path.is_empty() {
        return Err("工作区路径不能为空".into());
    }
    let ws = std::path::Path::new(&workspace_path);
    let res = state.with_session_db(&session_id, |conn| {
        crate::plan::switch_plan(ws, &session_id, &plan_id, None, None, Some(conn))
    })?;
    crate::plan::emit_board_updated(&app, &state, &session_id);
    Ok(res)
}

// ---------- 文件与变更查看器 (File Viewer) commands ----------

#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FileTextContent {
    pub path: String,
    pub name: String,
    pub content: String,
    pub size_bytes: u64,
    pub lines_count: usize,
    pub is_binary: bool,
    pub is_truncated: bool,
    pub language: String,
}

fn detect_language_by_path(path: &str) -> String {
    let p = Path::new(path);
    match p.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("rs") => "rust",
        Some("ts") => "typescript",
        Some("tsx") => "typescript",
        Some("js") | Some("mjs") | Some("cjs") => "javascript",
        Some("jsx") => "javascript",
        Some("json") => "json",
        Some("md") | Some("markdown") => "markdown",
        Some("py") => "python",
        Some("html") | Some("htm") => "html",
        Some("css") | Some("scss") | Some("less") => "css",
        Some("toml") => "toml",
        Some("yaml") | Some("yml") => "yaml",
        Some("sh") | Some("bash") | Some("zsh") => "bash",
        Some("cmd") | Some("bat") => "bat",
        Some("sql") => "sql",
        Some("xml") => "xml",
        Some("c") | Some("h") | Some("cpp") | Some("hpp") | Some("cc") => "cpp",
        Some("go") => "go",
        Some("java") => "java",
        Some("kt") => "kotlin",
        Some("php") => "php",
        Some("rb") => "ruby",
        Some("swift") => "swift",
        Some("vue") => "vue",
        Some("svelte") => "svelte",
        _ => "plaintext",
    }.to_string()
}

#[tauri::command]
pub async fn open_file_viewer(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    payload: Option<serde_json::Value>,
) -> Result<(), String> {
    if let Some(ref p) = payload {
        *state.file_viewer_init_tab.lock() = Some(p.clone());
    }

    if let Some(win) = app.get_webview_window("file_viewer") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        if let Some(ref p) = payload {
            let _ = win.emit("file_viewer:open_tab", p);
        }
        return Ok(());
    }

    let win = tauri::WebviewWindowBuilder::new(
        &app,
        "file_viewer",
        tauri::WebviewUrl::App("index.html?window=file_viewer".into()),
    )
    .title("文件与变更查看器")
    .inner_size(1220.0, 800.0)
    .min_inner_size(800.0, 500.0)
    .center()
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .build()
    .map_err(|e| format!("创建文件查看器窗口失败: {e}"))?;

    let _ = win.show();
    let _ = win.set_focus();
    Ok(())
}

#[tauri::command]
pub fn get_file_viewer_init_tab(
    state: State<'_, crate::AppState>,
) -> Result<Option<serde_json::Value>, String> {
    let val = state.file_viewer_init_tab.lock().take();
    Ok(val)
}

/// 打开「浏览器调试」独立窗口（2026-12-03）。
///
/// 单例语义：窗口已存在则仅唤起并聚焦，不重复创建。
/// 窗口内展示哪些会话 tab、当前激活哪个会话，**不通过本命令传递** ——
/// 由前端共享的 localStorage（同一 index.html 源）与 `browser_panel:sync`
/// Tauri 事件在两窗口之间同步，后端无需参与状态管理。
///
/// 注意：本命令不校验 sessionId，因为面板可同时展示多个会话；
/// 浏览器的启动与否完全由窗口内用户的「地址栏启动」或 Agent 已启动实例决定。
#[tauri::command]
pub async fn open_browser_panel(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("browser_panel") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }

    let win = tauri::WebviewWindowBuilder::new(
        &app,
        "browser_panel",
        tauri::WebviewUrl::App("index.html?window=browser_panel".into()),
    )
    .title("网页调试工作台")
    .inner_size(1280.0, 860.0)
    .min_inner_size(900.0, 600.0)
    .center()
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .build()
    .map_err(|e| format!("创建浏览器调试窗口失败: {e}"))?;

    let _ = win.show();
    let _ = win.set_focus();
    Ok(())
}

/// 关闭「浏览器调试」独立窗口（2026-12-03）。
///
/// 用途：主窗口要重新以浮窗形态打开面板时，先关掉独立窗口，
/// 保证同一时刻只有一个宿主在轮询同一 CDP target
/// （两处同时轮询会对同一页面重复截图，每次几百 KB base64，既浪费又互相拖慢）。
///
/// 窗口不存在时视为成功（幂等），避免前端需要额外判断。
#[tauri::command]
pub async fn close_browser_panel(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("browser_panel") {
        win.close().map_err(|e| format!("关闭浏览器调试窗口失败: {e}"))?;
    }
    Ok(())
}

// ───────────────────── 虚拟桌面工作台（desktop_panel）─────────────────────
//
// 与 browser_panel 同构的一套独立窗口命令。为什么单独开一个窗口而不是复用
// 浏览器面板：两者的**感知对象**完全不同（DOM 树 vs 位图像素），复用会逼着 UI
// 在两套交互范式之间做妥协，最终两边都别扭。
//
// 【2026-12-24 多 Tab 改造后的形态】
//   · 主窗口浮窗（DesktopInspectorHost）已**删除**，本窗口是唯一宿主；
//   · 窗口内多 Tab：每个被控程序一个 Tab，**只刷新激活 Tab**
//     （前端只挂载一个 DesktopInspector 实例，切 Tab 靠 effect cleanup 停旧轮询）；
//   · Tab 数据源：`desktop_list_sessions` 探活 + `desktop:session_started/closed`
//     事件（`emit_to_host` 用 `app.emit()` 全局广播，窗口自己 listen，无需跨窗口转发）；
//   · 业务命令（desktop_probe / screenshot / click / type / key）由
//     `src/desktop-panel/bridge.ts` 直接 invoke，前端 `DESKTOP_BACKEND_READY` 已为 true。

/// 打开「虚拟桌面工作台」独立窗口（与 `open_browser_panel` 同构，单例语义）。
#[tauri::command]
pub async fn open_desktop_panel(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("desktop_panel") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }

    let win = tauri::WebviewWindowBuilder::new(
        &app,
        "desktop_panel",
        tauri::WebviewUrl::App("index.html?window=desktop_panel".into()),
    )
    .title("虚拟桌面工作台")
    .inner_size(1280.0, 860.0)
    .min_inner_size(900.0, 600.0)
    .center()
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .build()
    .map_err(|e| format!("创建虚拟桌面调试窗口失败: {e}"))?;

    let _ = win.show();
    let _ = win.set_focus();
    Ok(())
}

/// 关闭「虚拟桌面调试」独立窗口（幂等）。
#[tauri::command]
pub async fn close_desktop_panel(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("desktop_panel") {
        win.close()
            .map_err(|e| format!("关闭虚拟桌面调试窗口失败: {e}"))?;
    }
    Ok(())
}

// ───────────────────── 设计器面板（design_panel）─────────────────────
//
// 与 browser_panel / desktop_panel 同构的一套独立窗口命令。
//
// ## 单窗口 + 两层 Tab（2026-12-25 定稿）
//
// 设计器只有**一个**窗口（label 固定 `design_panel`），窗口内部是两层 Tab：
//
//   ┌ 项目 Tab：[harness_agent] [mygo_chat_agent]   ← 切项目
//   ├ 产物 Tab：[settings-models] [api.md]          ← 切当前项目的产物
//   └ 内容区（iframe 原型 / Markdown 文档）
//
// 演进史（两次转向，都记录在此以免后人再走弯路）：
//   1. 最初：窗口是单例，但**工作区靠前端猜**（listSessions + localStorage），
//      在项目 B 里点开设计器看到的还是项目 A 的内容 → 明显 bug。
//   2. 随后：改成「按 workspace 哈希分片」一项目一窗口。
//      副作用是开三个项目就有三个设计器窗口，与用户「像浏览器一样在一个弹窗里
//      加 tab 签」的预期相悖。
//   3. 现在：**回归单窗口**，但工作区不再靠猜 —— 由调用方显式传入，
//      窗口已存在时通过 `design_panel:open_project` 事件把新项目追加为 Tab。
//
// 关键取舍：为什么现在共用一个窗口也不会「ID 域错乱」？
//   因为两层 Tab 把「项目」显式隔离了 —— 产物 Tab 按项目分开存
//   （`tabsByProject`），切项目不会看到别的项目的产物列表，
//   每个项目仍然只有自己那一套 `[REQ-xxx]`。
//
// ## 刷新策略
// `file_viewer:file_changed` 命中 docs/design 时递增 refreshToken；
// 前端再按「事件 path 是否落在**当前激活项目**下」二次过滤 ——
// 事件是全局广播，A 项目的改动不该刷新正在看 B 项目的视图。
// 后端不新增轮询定时器，从根上避免后台空转。

/// 把工作区路径归一化为稳定的比较键。
///
/// 用于判断「两个路径是不是同一个项目」——前端切项目 Tab 时要做去重，
/// 避免 `F:\WorkSpace\A` 与 `f:/workspace/a/` 被当成两个不同项目各开一个 Tab。
///
/// 注：早期这里还配了一个 FNV-1a 哈希用于窗口 label 分片，
/// 现在改为单窗口多 Tab 后，哈希已不再需要（label 固定 `design_panel`），
/// 故一并移除，避免留下无人调用的死代码。
fn normalize_workspace_key(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.ends_with('/') && s.len() > 1 {
        s.pop();
    }
    s.to_lowercase()
}

/// 计算设计器窗口 label。
///
/// **单窗口设计（2026-12-24 修订）**：所有项目共用同一个设计器窗口，
/// 项目以「窗口内 Tab」的形式区分（与浏览器面板的会话 Tab 同构）。
///
/// 早期实现曾按 workspace 哈希分片成多个独立窗口，但那样会出现
/// 「开三个项目就有三个设计器窗口」，与用户「像浏览器一样在一个弹窗里加 tab」
/// 的预期相悖。现在统一为单窗口 + 项目 Tab。
fn design_window_label(_workspace_path: &str) -> String {
    "design_panel".to_string()
}

/// 从工作区路径取一个可读的项目名（窗口标题 / 项目 Tab 用）。
fn project_name_of(workspace_path: &str) -> String {
    let normalized = workspace_path.trim().replace('\\', "/");
    normalized
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// 打开「设计器」窗口，并把指定项目**作为一个 Tab 加入**。
///
/// 行为约定（与浏览器面板的多会话模型对齐）：
///   · 窗口不存在 → 创建（URL 带 `ws` 初始化首个项目）
///   · 窗口已存在 → **不重建**，改为 emit `design_panel:open_project` 事件，
///     由窗口内部把自己的项目 Tab 列表追加/激活该项目
///
/// 为什么用事件而不是重建窗口：单窗口多 Tab 的核心是「窗口持久、内容切换」。
/// 若每次都重建，用户已打开的其他项目 Tab 与产物 Tab 全丢，体验断裂。
#[tauri::command]
pub async fn open_design_panel(
    app: AppHandle,
    workspace_path: String,
) -> Result<String, String> {
    use tauri::Emitter;

    let label = design_window_label(&workspace_path);
    let project = project_name_of(&workspace_path);

    // ── 窗口已存在：只通知它追加项目 Tab，绝不重建 ──
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        // 广播给所有窗口；设计器窗口收到后自行判断是否处理（按 label 匹配）
        let _ = app.emit(
            "design_panel:open_project",
            serde_json::json!({
                "workspacePath": workspace_path,
                "projectName": project,
                "label": label,
            }),
        );
        return Ok(label);
    }

    // ── 窗口不存在：创建并以 ws 参数初始化首个项目 ──
    let url = if workspace_path.trim().is_empty() {
        "index.html?window=design_panel".to_string()
    } else {
        format!(
            "index.html?window=design_panel&ws={}",
            urlencode(&workspace_path)
        )
    };

    let win = tauri::WebviewWindowBuilder::new(&app, &label, tauri::WebviewUrl::App(url.into()))
        .title("设计器")
        .inner_size(1340.0, 900.0)
        .min_inner_size(960.0, 640.0)
        .center()
        .decorations(false)
        .transparent(true)
        .shadow(true)
        .build()
        .map_err(|e| format!("创建设计器窗口失败: {e}"))?;

    let _ = win.show();
    let _ = win.set_focus();
    Ok(label)
}

/// 最小的 URL query 编码（只保留 RFC3986 unreserved 字符）。
///
/// 不用外部 crate：这里只需处理路径里的空格/中文/`&`/`#`/`%` 等常见字符，
/// 手写一遍比引入依赖更可控，也避免编码规则差异带来的意外。
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b':' | b'/' => {
                // 路径分隔与盘符冒号保留原样，可读性更好且合法
                out.push(*b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 关闭「设计器」独立窗口（幂等；窗口不存在也算成功）。
///
/// 同样按工作区分片定位：只关当前项目那个窗口，不误关其它项目的设计器。
#[tauri::command]
pub async fn close_design_panel(app: AppHandle, workspace_path: String) -> Result<(), String> {
    let label = design_window_label(&workspace_path);
    if let Some(win) = app.get_webview_window(&label) {
        win.close()
            .map_err(|e| format!("关闭设计器窗口失败: {e}"))?;
    }
    Ok(())
}

/// 设计产物分类（前端据此分组展示 Tab 候选）。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignArtifact {
    /// **相对工作区**的 posix 风格路径，如 `docs/design/api.md`。
    ///
    /// 为什么相对工作区而不是相对 docs/design：前端把它原样回传给
    /// `design_read_artifact` 即可，读取侧只需一个明确的锚点（工作区），
    /// 不必关心 rootRel 的取值。
    pub rel_path: String,
    /// 展示名（文件名去掉扩展名）
    pub name: String,
    /// docs = 设计文档；screens = 界面 HTML；flows = 流程；reports = 校验报告
    pub category: String,
    pub size_bytes: u64,
    /// 界面编号（如 `SCREEN-001`），**仅 HTML 原型有值**。
    ///
    /// 从 HTML 首行注释 `<!-- [SCREEN-001] 页面名 -->` 提取。
    /// 用途：原型内部点击导航时，前端拿到的是「跳到 SCREEN-003」这样的语义，
    /// 必须靠它把 screenId → relPath 映射回具体文件才能切 Tab。
    /// 没有它就只能靠猜文件名，规则一改就断。
    pub screen_id: Option<String>,
}

/// 设计产物根目录（相对工作区）。**唯一标准目录，不做任何回退**。
///
/// 为什么不做 docs/ 回退：一旦允许多个来源，就会出现「同一份设计有两处事实源」，
/// 而校验与开工都要依赖单一事实源才能判定覆盖矩阵。宁可在目录缺失时
/// 给出一键创建引导，也不猜用户想要哪一份。
const DESIGN_DIR_REL: &str = "docs/design";

/// 列出工作区内 `docs/design/` 下的设计产物清单。
///
/// 返回体字段语义：
///   · `dirExists` —— `docs/design/` 是否存在（false → 前端展示「一键创建骨架」引导）
///   · `rootRel`   —— 固定为 `docs/design`
///   · `rootPath`  —— 绝对路径，**用于让用户在界面上核对「扫的到底是哪个工作区」**
///   · `workspacePath` —— 回显实际使用的工作区（排查路径指向错误的关键信息）
///   · `diagnostics`   —— 逐级存在性检查（工作区 / docs / docs/design），
///                        路径类故障几乎都是「上级目录没建」或「工作区指错项目」，
///                        逐级回显能让人一眼定位
///
/// 容错语义：目录不存在 **不是错误**，返回空清单 + `dirExists=false`，不弹错。
#[tauri::command]
pub fn design_list_artifacts(workspace_path: String) -> Result<serde_json::Value, String> {
    let root = std::path::Path::new(&workspace_path);
    if !root.is_dir() {
        return Err(format!("工作区不存在: {}", root.display()));
    }

    let docs_dir = root.join("docs");
    let design_dir = root.join(DESIGN_DIR_REL);

    // 逐级存在性：这是排查「明明建了目录却看不到」的第一手证据
    let diagnostics = serde_json::json!({
        "workspacePath": root.to_string_lossy().to_string(),
        "workspaceExists": root.is_dir(),
        "docsExists": docs_dir.is_dir(),
        "designExists": design_dir.is_dir(),
    });

    if !design_dir.is_dir() {
        return Ok(serde_json::json!({
            "dirExists": false,
            "rootRel": DESIGN_DIR_REL,
            "rootPath": design_dir.to_string_lossy().to_string(),
            "workspacePath": root.to_string_lossy().to_string(),
            "diagnostics": diagnostics,
            "artifacts": Vec::<DesignArtifact>::new(),
        }));
    }

    let mut out: Vec<DesignArtifact> = Vec::new();
    collect_design_artifacts(root, &design_dir, &mut out)?;
    sort_design_artifacts(&mut out);

    Ok(serde_json::json!({
        "dirExists": true,
        "rootRel": DESIGN_DIR_REL,
        "rootPath": design_dir.to_string_lossy().to_string(),
        "workspacePath": root.to_string_lossy().to_string(),
        "diagnostics": diagnostics,
        "artifacts": out,
    }))
}

/// 骨架自带的示例原型（最小但完整：含四态演示与真实可交互行为）。
///
/// 为什么内置它：设计器定位是「原型优先」，若一键创建骨架后 `screens/` 为空，
/// 用户第一次打开面板仍然看不到任何界面，等于没有验证到核心能力。
/// 这份样例同时充当「给 Agent 的写法范本」：token 用法、四态覆盖、原生交互。
const SAMPLE_PROTOTYPE_HTML: &str = r#"<!-- [SCREEN-001] 示例界面 -->
<!doctype html>
<html lang="zh-CN">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>[SCREEN-001] 示例界面</title>
    <style>
      :root {
        --color-primary: #2563eb;      /* [TOKEN-001] */
        --color-text: #111827;         /* [TOKEN-002] */
        --color-border: #e5e7eb;       /* [TOKEN-003] */
        --space-md: 16px;              /* [TOKEN-004] */
        --radius-md: 8px;              /* [TOKEN-005] */
      }
      * { box-sizing: border-box; }
      body {
        margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center;
        background: #f3f4f6; color: var(--color-text);
        font: 14px/1.6 system-ui, -apple-system, "Segoe UI", "Microsoft YaHei", sans-serif;
      }
      .card {
        width: 440px; background: #fff; border: 1px solid var(--color-border);
        border-radius: var(--radius-md); padding: var(--space-md);
        box-shadow: 0 1px 3px rgba(0,0,0,.1);
      }
      h1 { margin: 0 0 4px; font-size: 18px; }
      .hint { margin: 0 0 var(--space-md); font-size: 12px; color: #6b7280; }
      .row { display: flex; gap: 8px; margin-bottom: 12px; flex-wrap: wrap; }
      .btn {
        height: 32px; padding: 0 12px; border: 1px solid var(--color-border);
        border-radius: var(--radius-md); background: #fff; color: var(--color-text);
        font-size: 13px; cursor: pointer; transition: background .15s, opacity .15s;
      }
      .btn:hover:not(:disabled) { background: #f9fafb; }
      .btn:disabled { opacity: .5; cursor: not-allowed; }
      .btn-primary { border-color: var(--color-primary); background: var(--color-primary); color: #fff; }
      .btn-primary:hover:not(:disabled) { background: #1d4ed8; }
      .btn[aria-pressed="true"] { border-color: var(--color-primary); color: var(--color-primary); }
      .panel {
        border: 1px dashed var(--color-border); border-radius: var(--radius-md);
        padding: 20px; text-align: center; font-size: 13px; color: #6b7280;
        min-height: 92px; display: flex; align-items: center; justify-content: center;
      }
      .panel.error { border-color: #fecaca; background: #fef2f2; color: #dc2626; }
      .panel.empty { background: #f9fafb; }
      .spinner {
        width: 18px; height: 18px; border: 2px solid #e5e7eb; border-top-color: var(--color-primary);
        border-radius: 50%; animation: spin .8s linear infinite; margin-right: 8px;
      }
      @keyframes spin { to { transform: rotate(360deg); } }
    </style>
  </head>
  <body>
    <div class="card">
      <h1>示例界面</h1>
      <p class="hint">这是骨架自带的可交互样例。切换下方按钮可查看四种必备状态。</p>

      <div class="row">
        <button class="btn" id="s-default" aria-pressed="true">默认态</button>
        <button class="btn" id="s-loading">加载态</button>
        <button class="btn" id="s-empty">空态</button>
        <button class="btn" id="s-error">错误态</button>
      </div>

      <div class="panel" id="panel">内容区域 —— 默认态：展示实际数据</div>

      <div class="row" style="margin: var(--space-md) 0 0">
        <button class="btn btn-primary" id="act">模拟提交</button>
        <button class="btn" id="dis">禁用态按钮</button>
      </div>
    </div>

    <script>
      // 纯原生交互，不连后端：证明「交互能在界面上真实体现」
      const panel = document.getElementById("panel");
      const act = document.getElementById("act");
      const setState = (name) => {
        panel.className = "panel";
        panel.innerHTML = "";
        document.querySelectorAll(".row .btn[id^='s-']").forEach((b) => b.setAttribute("aria-pressed", "false"));
        document.getElementById("s-" + name).setAttribute("aria-pressed", "true");
        if (name === "loading") {
          const sp = document.createElement("span");
          sp.className = "spinner";
          panel.appendChild(sp);
          panel.appendChild(document.createTextNode("加载中…"));
        } else if (name === "empty") {
          panel.classList.add("empty");
          panel.textContent = "暂无数据（空态）";
        } else if (name === "error") {
          panel.classList.add("error");
          panel.textContent = "加载失败，请重试（错误态）";
        } else {
          panel.textContent = "内容区域 —— 默认态：展示实际数据";
        }
      };
      ["default", "loading", "empty", "error"].forEach((n) =>
        document.getElementById("s-" + n).addEventListener("click", () => setState(n)),
      );
      act.addEventListener("click", () => {
        setState("loading");
        act.disabled = true;
        setTimeout(() => { act.disabled = false; setState("default"); }, 1200);
      });
      // 永久禁用以演示禁用态
      document.getElementById("dis").disabled = true;
    </script>
  </body>
</html>
"#;

/// 一键创建 `docs/design/` 标准骨架（幂等，**绝不覆盖已有文件**）。
///
/// 为什么需要这个命令：用户手动建目录后经常忘记刷新、或建错层级
/// （建成 `doc/design`、`docs/Design`），导致面板一直空态。
/// 由后端统一创建可保证目录结构与 DESIGN_README 里的约定完全一致，
/// 并且返回实际路径供前端回显。
///
/// 返回：`{ created: [相对路径...], skipped: [已存在而跳过的...] , rootPath }`
#[tauri::command]
pub fn design_init_skeleton(workspace_path: String) -> Result<serde_json::Value, String> {
    let root = std::path::Path::new(&workspace_path);
    if !root.is_dir() {
        return Err(format!("工作区不存在: {}", root.display()));
    }
    let design_dir = root.join(DESIGN_DIR_REL);
    std::fs::create_dir_all(&design_dir)
        .map_err(|e| format!("创建 {} 失败: {e}", design_dir.display()))?;
    std::fs::create_dir_all(design_dir.join("screens"))
        .map_err(|e| format!("创建 screens 目录失败: {e}"))?;

    // 骨架文件：内容极简——真正的填充交给 Agent（/design:需求 等指令）
    let skeleton: Vec<(&str, &str)> = vec![
        (
            "requirements.md",
            "# 需求清单（requirements.md）\n\n> 约定见 `DESIGN_README.md`。每条需求一个 `[REQ-xxx]`，全局唯一、永不复用。\n\n## 待填写\n\n在对话框输入 `/design:需求 <业务描述>` 由 Agent 生成。\n",
        ),
        (
            "ui-spec.md",
            "# UI 规范（ui-spec.md）\n\n> 设计 token 与组件清单。token 用 `[TOKEN-xxx]` 标注，界面 HTML 引用它。\n\n## 设计 token\n\n| ID | 名称 | 值 | 用途 |\n|---|---|---|---|\n| [TOKEN-001] | color.primary | #2563eb | 主按钮、链接 |\n| [TOKEN-002] | color.text | #111827 | 正文 |\n| [TOKEN-003] | color.border | #e5e7eb | 分割线、输入框边框 |\n| [TOKEN-004] | space.md | 16px | 卡片内边距 |\n| [TOKEN-005] | radius.md | 8px | 按钮、输入框、卡片 |\n\n## 界面清单\n\n| ID | 页面名 | 文件 | 关联需求 |\n|---|---|---|---|\n| [SCREEN-001] | 示例界面 | `screens/example.html` | — |\n\n## 待填写\n\n在对话框输入 `/design:规范` 由 Agent 生成。\n",
        ),
        (
            "interactions.md",
            "# 交互设计（interactions.md）\n\n> 每个交互动作一个 `[ACT-xxx]`，必须可追溯到 SCREEN 与 API。\n\n## 待填写\n\n在对话框输入 `/design:校验` 复核完整性。\n",
        ),
        (
            "schema.md",
            "# 表结构设计（schema.md）\n\n> 每表一个 `[TBL-xxx]`，每字段一个 `[FIELD-xxx]`（字段的唯一身份）。\n\n## 待填写\n",
        ),
        (
            "api.md",
            "# 接口设计（api.md）\n\n> 每接口一个 `[API-xxx]`，出入参字段带 `[FIELD-xxx]`，错误码带 `[ERR-xxx]`。\n\n## 待填写\n",
        ),
        // 示例原型：必须真实可渲染，否则「一键创建骨架」后用户仍然看不到任何界面，
        // 而「原型优先」正是设计器的核心定位。这是一个最小但完整的可交互样例。
        (
            "screens/example.html",
            SAMPLE_PROTOTYPE_HTML,
        ),
    ];

    let mut created: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for (name, body) in skeleton {
        let p = design_dir.join(name);
        if p.exists() {
            skipped.push(format!("{DESIGN_DIR_REL}/{name}"));
            continue;
        }
        std::fs::write(&p, body).map_err(|e| format!("写入 {name} 失败: {e}"))?;
        created.push(format!("{DESIGN_DIR_REL}/{name}"));
    }

    Ok(serde_json::json!({
        "rootPath": design_dir.to_string_lossy().to_string(),
        "workspacePath": root.to_string_lossy().to_string(),
        "created": created,
        "skipped": skipped,
    }))
}

/// 统一排序：分类优先级 → 相对路径。顶层文档优先，便于固定阅读顺序。
fn sort_design_artifacts(out: &mut Vec<DesignArtifact>) {
    let rank = |c: &str| match c {
        "docs" => 0,
        "screens" => 1,
        "flows" => 2,
        "reports" => 3,
        _ => 4,
    };
    out.sort_by(|a, b| {
        rank(&a.category)
            .cmp(&rank(&b.category))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
}

/// 递归收集设计产物（仅纳入文本类扩展名，跳过隐藏文件）。
///
/// `rel_path` 相对 `rel_base`（工作区）。
fn collect_design_artifacts(
    rel_base: &std::path::Path,
    cur: &std::path::Path,
    out: &mut Vec<DesignArtifact>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(cur).map_err(|e| format!("读取目录失败 {}: {e}", cur.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_design_artifacts(rel_base, &path, out)?;
            continue;
        }
        push_design_artifact(rel_base, &path, &name, entry.metadata().map(|m| m.len()).unwrap_or(0), out);
    }
    Ok(())
}

/// 单个文件的纳入判断与结构组装。
fn push_design_artifact(
    rel_base: &std::path::Path,
    path: &std::path::Path,
    name: &str,
    size_bytes: u64,
    out: &mut Vec<DesignArtifact>,
) {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "md" | "html" | "htm" | "json" | "yaml" | "yml" | "sql" | "txt") {
        return;
    }
    let rel = path
        .strip_prefix(rel_base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| name.to_string());
    let category = design_category_of(&rel);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .to_string();
    // 仅 HTML 原型需要 screenId（用于原型内导航映射），且只读首 2KB，代价可忽略
    let screen_id = if matches!(ext.as_str(), "html" | "htm") {
        read_screen_id(path)
    } else {
        None
    };
    out.push(DesignArtifact {
        rel_path: rel,
        name: stem,
        category,
        size_bytes,
        screen_id,
    });
}

/// 从 HTML 首部注释里提取 `[SCREEN-xxx]` 编号。
///
/// 约定见 `docs/design/DESIGN_README.md`：HTML 首行必须是
/// `<!-- [SCREEN-001] 页面名 -->`，这是「文件 ↔ 界面编号」的唯一映射依据。
///
/// 只读前 2KB：编号必然在第一行，没必要整文件读取（原型可达几十 KB）。
/// 找不到就返回 None —— 原型内导航会退化为「按文件名匹配」，
/// 不会因为缺注释就完全失效。
fn read_screen_id(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 2048];
    let n = file.read(&mut buf).ok()?;
    let head = String::from_utf8_lossy(&buf[..n]);

    // 匹配 [SCREEN-001] / [screen-1] 等写法，统一成大写三位数
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\[\s*SCREEN[-_ ]*(\d+)\s*\]").expect("screen id 正则非法")
    });
    let caps = re.captures(&head)?;
    let num = caps.get(1)?.as_str();
    // 归一化为 3 位：SCREEN-1 → SCREEN-001，保证前端按字符串比对时能命中
    let n: u32 = num.parse().ok()?;
    Some(format!("SCREEN-{n:03}"))
}

/// 按**工作区相对路径**归类。
///
/// 规则（顺序敏感）：
///   · 文件名以 `review-` 开头 → reports（校验报告）
///   · 扩展名为 html/htm → screens（界面预览，可直接 iframe 渲染）
///   · 位于 `screens/` 目录 → screens
///   · 位于 `flows/` 目录 → flows
///   · 其余 → docs
fn design_category_of(rel: &str) -> String {
    let lower = rel.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if file_name.starts_with("review-") {
        return "reports".to_string();
    }
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        return "screens".to_string();
    }
    if lower.contains("/screens/") {
        return "screens".to_string();
    }
    if lower.contains("/flows/") {
        return "flows".to_string();
    }
    "docs".to_string()
}

/// 读取单个设计产物的文本内容。
///
/// `rel_path` 是**相对工作区**的路径（如 `docs/design/api.md`），
/// 与 `design_list_artifacts` 返回的 relPath 完全对应，前端原样回传即可。
///
/// 安全约束（必须保留，勿为了省事改成直接读任意路径）：
///   1. 拼接后必须 canonicalize，并校验前缀仍在 `<workspace>/docs/design/` 内，
///      挡住 `../../etc/passwd` 与任意源码文件读取；
///   2. 单文件大小上限 4MB，超出直接拒绝（设计文档不可能这么大，大概率是误操作）。
///
/// **HTML 自包含内联（2026-12-24）**：前端用 `iframe srcDoc` 渲染原型，
/// 而 srcdoc 文档的基址是 `about:srcdoc`，**相对路径一律无法解析**。
/// 设计原型普遍采用「HTML + 共享 _baseline.css」的组织方式（真实项目里 8 个界面
/// 共用一个 22KB 样式表），若不内联，预览就会退化成无样式裸文字。
/// 因此这里把 `link[rel=stylesheet]` / `script[src]` / `img[src]` 就地替换成
/// style / 内联脚本 / data URI，输出**完全自包含**的 HTML。
#[tauri::command]
pub fn design_read_artifact(
    workspace_path: String,
    rel_path: String,
) -> Result<serde_json::Value, String> {
    let root = std::path::Path::new(&workspace_path);
    if !root.is_dir() {
        return Err(format!("工作区不存在: {}", root.display()));
    }
    // 安全基准：严格的 docs/design 树（不做任何放宽）
    let design_root = root.join(DESIGN_DIR_REL);
    let design_root_canon = design_root
        .canonicalize()
        .map_err(|_| format!("设计目录不存在: {}", design_root.display()))?;

    // 兼容两种入参：工作区相对（docs/design/api.md）与 design 相对（api.md）
    let candidate = {
        let p = std::path::Path::new(&rel_path);
        let joined = root.join(p);
        if joined.exists() {
            joined
        } else {
            design_root.join(p)
        }
    };

    let target_canon = candidate
        .canonicalize()
        .map_err(|_| format!("设计产物不存在: {}", candidate.display()))?;

    if !target_canon.starts_with(&design_root_canon) {
        return Err("非法路径：设计产物必须位于工作区 docs/design/ 目录内".to_string());
    }
    if !target_canon.is_file() {
        return Err(format!("指定路径不是常规文件: {}", target_canon.display()));
    }

    const MAX_DESIGN_BYTES: u64 = 4 * 1024 * 1024;
    let meta = std::fs::metadata(&target_canon).map_err(|e| format!("获取文件信息失败: {e}"))?;
    if meta.len() > MAX_DESIGN_BYTES {
        return Err(format!(
            "设计产物过大（{} 字节，上限 {} 字节），拒绝读取",
            meta.len(),
            MAX_DESIGN_BYTES
        ));
    }

    let content = std::fs::read_to_string(&target_canon)
        .map_err(|e| format!("读取设计产物失败: {e}"))?;

    let ext = target_canon
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    // HTML 产物：内联外部资源，保证 iframe srcDoc 能完整渲染
    let (content, inlined) = if matches!(ext.as_str(), "html" | "htm") {
        inline_html_assets(&content, &target_canon, &design_root_canon)
    } else {
        (content, None)
    };

    let mut out = serde_json::json!({
        "relPath": rel_path,
        "content": content,
        "sizeBytes": meta.len(),
        "kind": ext,
    });
    // 内联摘要：告诉前端「内联了哪些资源 / 哪些没找到」，
    // 便于用户在预览异常时判断是样式没内联还是本来就没有样式。
    if let Some(summary) = inlined {
        out["inlined"] = summary;
    }
    Ok(out)
}

/// 把 HTML 中的外部资源就地内联，返回 (自包含 HTML, 内联摘要)。
///
/// 处理三类引用（这是设计原型实际会用的全部类型）：
///   · `<link rel="stylesheet" href="x.css">` → `<style>…</style>`
///   · `<script src="x.js"></script>`         → `<script>…</script>`
///   · `<img src="x.png">`                    → `src="data:…;base64,…"`
///
/// 安全约束：所有被读取的资源都必须 canonicalize 后仍在 `design_root` 内，
/// 否则跳过（不报错——预览要尽量渲染，不能因为一个越界引用就整页失败）。
/// 同理，找不到的资源也跳过并记录在摘要里，让页面其余部分照常显示。
fn inline_html_assets(
    html: &str,
    html_path: &std::path::Path,
    design_root: &std::path::Path,
) -> (String, Option<serde_json::Value>) {
    use base64::Engine;
    use std::sync::OnceLock;

    // 三个独立正则。用 OnceLock 避免每次预览都重新编译（原型切换很频繁）。
    static LINK_RE: OnceLock<regex::Regex> = OnceLock::new();
    static SCRIPT_RE: OnceLock<regex::Regex> = OnceLock::new();
    static IMG_RE: OnceLock<regex::Regex> = OnceLock::new();

    // rel 属性与 href 的先后顺序都可能出现，故用 (?P<..>) 命名组宽松匹配整段标签，
    // 再从标签文本里单独抽 href，保证两种写法都能命中。
    let link_re = LINK_RE.get_or_init(|| {
        regex::Regex::new(r#"(?is)<link\b[^>]*?>"#).expect("link 正则非法")
    });
    let script_re = SCRIPT_RE.get_or_init(|| {
        regex::Regex::new(r#"(?is)<script\b[^>]*\bsrc\s*=\s*["']([^"']+)["'][^>]*>\s*</script\s*>"#)
            .expect("script 正则非法")
    });
    let img_re = IMG_RE.get_or_init(|| {
        // Rust 的 regex crate **不支持反向引用**（\2），故用两个分支分别匹配
        // 双引号与单引号，再从捕获组区分。写成一个分支会直接 panic。
        regex::Regex::new(
            r#"(?is)(<img\b[^>]*?\bsrc\s*=\s*)("([^"]*)"|'([^']*)')"#,
        )
        .expect("img 正则非法")
    });

    let base_dir = html_path.parent().unwrap_or(design_root);
    let mut inlined: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut blocked: Vec<String> = Vec::new();

    /// 解析相对引用为受限于 design_root 的绝对路径。
    /// 返回 None 表示「越界 / 是绝对 URL / 是 data URI」，都应当原样跳过。
    fn resolve_in_root(
        href: &str,
        base_dir: &std::path::Path,
        design_root: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        let h = href.trim();
        if h.is_empty()
            || h.starts_with("http://")
            || h.starts_with("https://")
            || h.starts_with("//")
            || h.starts_with("data:")
            || h.starts_with('#')
            || h.starts_with("mailto:")
        {
            return None;
        }
        // 去掉 query / fragment
        let clean = h.split(['?', '#']).next().unwrap_or(h);
        let p = std::path::Path::new(clean);
        let joined = if p.is_absolute() { p.to_path_buf() } else { base_dir.join(p) };
        let canon = joined.canonicalize().ok()?;
        if !canon.starts_with(design_root) {
            return None;
        }
        Some(canon)
    }

    // ── 1) 外部样式表 ──
    let mut out = String::with_capacity(html.len() * 2);
    let mut last = 0usize;
    for m in link_re.find_iter(html) {
        let tag = m.as_str();
        let lower = tag.to_ascii_lowercase();
        // 只处理 stylesheet；其他 link（icon/preload）原样保留
        if !lower.contains("stylesheet") {
            continue;
        }
        let Some(href) = extract_attr(tag, "href") else { continue };
        let Some(path) = resolve_in_root(&href, base_dir, design_root) else {
            blocked.push(href.clone());
            continue;
        };
        let Ok(css) = std::fs::read_to_string(&path) else {
            missing.push(href.clone());
            continue;
        };
        out.push_str(&html[last..m.start()]);
        // 注：不处理 CSS 内部的 url()，因为设计原型的基线样式表通常只用
        // 颜色/间距/字体，不含图片引用（实测 22KB 的 _baseline.css 零 url()）。
        // 若将来出现，再按同样思路递归内联即可。
        out.push_str("<style data-inlined-from=\"");
        out.push_str(&html_escape_attr(&href));
        out.push_str("\">\n");
        out.push_str(&css);
        out.push_str("\n</style>");
        last = m.end();
        inlined.push(href);
    }
    out.push_str(&html[last..]);
    let mut result = out;

    // ── 2) 外部脚本 ──
    let mut after_script = String::with_capacity(result.len());
    let mut last = 0usize;
    for cap in script_re.captures_iter(&result.clone()) {
        let whole = cap.get(0).expect("整体匹配");
        let href = cap.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
        let Some(path) = resolve_in_root(&href, base_dir, design_root) else {
            blocked.push(href);
            continue;
        };
        let Ok(js) = std::fs::read_to_string(&path) else {
            missing.push(href);
            continue;
        };
        after_script.push_str(&result[last..whole.start()]);
        // `<` 转义成 \x3C，避免脚本内的 </script> 提前闭合
        after_script.push_str("<script data-inlined-from=\"");
        after_script.push_str(&html_escape_attr(&href));
        after_script.push_str("\">\n");
        after_script.push_str(&js.replace("</script", "<\\/script"));
        after_script.push_str("\n</script>");
        last = whole.end();
        inlined.push(href);
    }
    after_script.push_str(&result[last..]);
    result = after_script;

    // ── 3) 图片 → data URI ──
    let mut after_img = String::with_capacity(result.len());
    let mut last = 0usize;
    for cap in img_re.captures_iter(&result.clone()) {
        let whole = cap.get(0).expect("整体匹配");
        let prefix = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        // 组 3 = 双引号内值，组 4 = 单引号内值（两分支互斥）
        let (href, quote) = if let Some(v) = cap.get(3) {
            (v.as_str(), "\"")
        } else if let Some(v) = cap.get(4) {
            (v.as_str(), "'")
        } else {
            continue;
        };
        let Some(path) = resolve_in_root(href, base_dir, design_root) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            missing.push(href.to_string());
            continue;
        };
        // 位图 > 2MB 不内联（base64 会膨胀 33%，塞进 JSON 传输太重）
        if bytes.len() > 2 * 1024 * 1024 {
            continue;
        }
        let mime = mime_of(&path);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        after_img.push_str(&result[last..whole.start()]);
        after_img.push_str(prefix);
        after_img.push_str(quote);
        after_img.push_str(&format!("data:{mime};base64,{b64}"));
        after_img.push_str(quote);
        last = whole.end();
        inlined.push(href.to_string());
    }
    after_img.push_str(&result[last..]);
    result = after_img;

    if inlined.is_empty() && missing.is_empty() && blocked.is_empty() {
        return (result, None);
    }
    (
        result,
        Some(serde_json::json!({
            "inlined": inlined,
            "missing": missing,
            "blocked": blocked,
        })),
    )
}

/// 从单个 HTML 标签文本里抽取属性值（支持双引号 / 单引号 / 无引号）。
fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(name) {
        let at = search_from + rel;
        search_from = at + name.len();
        // 确保是完整属性名（前面是空白，后面是 = / 空白 / >）
        let before_ok = at == 0
            || tag.as_bytes()[at - 1].is_ascii_whitespace()
            || tag.as_bytes()[at - 1] == b'<';
        if !before_ok {
            continue;
        }
        let rest = &tag[at + name.len()..];
        let rest_trim = rest.trim_start();
        let Some(after_eq) = rest_trim.strip_prefix('=') else { continue };
        let val = after_eq.trim_start();
        let mut chars = val.chars();
        let first = chars.next()?;
        if first == '"' || first == '\'' {
            let q = first;
            let body = &val[1..];
            let end = body.find(q)?;
            return Some(body[..end].to_string());
        }
        // 无引号：读到空白或 >
        let end = val
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(val.len());
        return Some(val[..end].to_string());
    }
    None
}

/// HTML 属性值转义（仅用于 data-inlined-from 这类回显信息）。
fn html_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 按扩展名推断图片 MIME（内联 data URI 用）。
fn mime_of(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// 构造一个「仅用于前端面板命令」的最小 ToolCtx。
///
/// 为什么需要它：`desktop::api` 的入口签名统一吃 `&ToolCtx`（工具面与前端共用同一套实现，
/// 避免出现两份行为不一致的代码）。前端命令没有 Agent 上下文，故这里造一个
/// **无 host / 无 temp** 的 ctx：所有依赖 host 的逻辑（会话键回退）都会自然落到
/// 显式传入的 `session_key` 上，行为可预期。
fn desktop_panel_ctx(app: &AppHandle) -> crate::tools::ToolCtx {
    let state = app.state::<crate::AppState>();
    // 前端面板没有「会话工作区」的概念，用生效数据目录作为工作区兜底：
    // 它只影响相对 exe 路径的解析（如传入相对路径的可执行文件）。
    // 注意：截图/日志等**缓存落盘已不依赖 workspace**——桌面截图走
    // `paths::screenshot_dir("desktop")`（统一 tmp 根 <root>/screenshots/desktop），
    // 诊断日志走 `paths::app_tmp_dir(Logs)`。
    //
    // 分层原则：data_dir/artifacts 是**资产层**（CAS 去重 + 滚动配额 + 长期保真，
    // 浏览器截图走 ArtifactManager），tmp 根下的 screenshots/logs 是**缓存层**
    // （可被 `paths::sweep_tmp` 按 24h / 数量上限回收）。二者不可混用。
    let workspace = state
        .data_dir
        .lock()
        .clone()
        .unwrap_or_else(|| state.default_data_dir.clone());
    crate::tools::ToolCtx {
        workspace,
        sandbox_root: None,
        command_timeout: std::time::Duration::from_secs(60),
        temp: None,
        host: None,
        event_id: None,
        message_id: None,
        proxy_url: None,
    }
}

/// 前端面板：探测会话能力矩阵。
///
/// 返回结构与 `src/desktop-panel/types.ts` 的 `DesktopSessionInfo` 对齐（camelCase）。
#[tauri::command]
pub async fn desktop_probe(
    app: AppHandle,
    session_key: Option<String>,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({ "session_key": session_key });
    let raw = crate::desktop::desktop_probe(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 probe 结果失败: {e}"))?;

    // 失败也照常返回结构（面板需要能展示「会话不存在」而不是抛异常炸掉轮询）
    let session = v.get("session").cloned().unwrap_or(serde_json::Value::Null);
    let cap = v
        .get("capability")
        .cloned()
        .or_else(|| v.get("data").and_then(|d| d.get("capability")).cloned())
        .unwrap_or(serde_json::Value::Null);

    Ok(serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned(),
        "sessionKey": session.get("session_key").cloned().unwrap_or(serde_json::json!(session_key)),
        "pid": session.get("pid").cloned().unwrap_or(serde_json::Value::Null),
        "title": session.get("window_title").cloned().unwrap_or_else(|| serde_json::json!("(无窗口)")),
        "desktopName": session.get("desktop_name").cloned().unwrap_or(serde_json::Value::Null),
        "capability": to_camel_capability(&cap),
    }))
}

/// 能力矩阵 snake_case → camelCase。
///
/// 为什么在后端做：前端 `normalizeCapability` 只认 camelCase，而工具面返回的是
/// snake_case（Agent 侧更容易读）。转换集中在此，避免两边各自散落一份映射导致漂移。
fn to_camel_capability(cap: &serde_json::Value) -> serde_json::Value {
    if cap.is_null() {
        return serde_json::Value::Null;
    }
    let get = |k: &str| cap.get(k).cloned().unwrap_or(serde_json::Value::Null);
    let target = get("inject_target");
    serde_json::json!({
        "uiaAvailable": get("uia_available"),
        "uiaNamesUsable": get("uia_names_usable"),
        "captureChannel": get("capture_channel"),
        "injectTarget": target.get("kind").cloned().unwrap_or_else(|| serde_json::json!("root")),
        "injectTargetHwnd": target.get("hwnd").cloned().unwrap_or(serde_json::Value::Null),
        "cursorPosGuarded": get("cursor_pos_guarded"),
        "cdpAvailable": get("cdp_available"),
        // 前端只认 'cdp' | 'none'：把 'unknown'/'unsupported' 都归一到 'none'，
        // 因为对 UI 而言二者等价（都不能输入），区分只会让面板多写一个分支。
        "keyboardChannel": if get("keyboard_channel") == serde_json::json!("cdp") { "cdp" } else { "none" },
        "frameworkHint": get("framework_hint"),
        // 额外透出（面板可选展示，不影响旧字段）
        "isStandardHwnd": get("is_standard_hwnd"),
        "integrityMatch": get("integrity_match"),
        "injectEchoRate": get("inject_echo_rate"),
        "injectEchoSamples": get("inject_echo_samples"),
    })
}

/// 前端面板：列出当前所有活跃的隐藏桌面会话（供「探活兜底」使用）。
///
/// 为什么需要单独的 Tauri 命令：工具面的 `desktop_list_sessions` 走的是
/// `ToolCtx` 链路，前端拿不到；而面板需要在 `desktopInspectorSession` 为空时
/// （页面刷新丢状态、或 Agent 早已启动会话而后才点开面板）主动问一次「现在有哪些会话活着」。
///
/// 返回裸数组（camelCase），而不是工具面那层带 `ok`/`capability` 的信封 ——
/// 前端此处的语义是「探活」，只要能拿到列表即可；空数组表示「暂时没有可看的会话」，
/// 属正常态，不应让 UI 弹错。
#[tauri::command]
pub async fn desktop_list_sessions(app: AppHandle) -> Result<Vec<serde_json::Value>, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({});
    let raw = crate::desktop::desktop_list_sessions(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析会话列表失败: {e}"))?;
    let items = v
        .pointer("/data/sessions")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    // 工具面是 snake_case，前端只认 camelCase，在此集中转换一次，避免 UI 层大小写混战。
    Ok(items
        .into_iter()
        .filter_map(|it| {
            let key = it.get("session_key")?.as_str()?.to_string();
            Some(serde_json::json!({
                "sessionKey": key,
                "pid": it.get("pid").cloned().unwrap_or(serde_json::Value::Null),
                "windowTitle": it.get("window_title").cloned().unwrap_or(serde_json::Value::Null),
                "desktopName": it.get("desktop_name").cloned().unwrap_or(serde_json::Value::Null),
            }))
        })
        .collect())
}

/// 前端面板：拉一次 UIA 元素快照（元素列表 + 元素锚点点击的唯一数据源）。
///
/// ## 为什么必须单独开一个命令（不能靠 screenshot 顺带）
/// 1. 工具面 `desktop::desktop_snapshot` 的入口签名统一吃 `&ToolCtx`，前端拿不到该上下文，
///    只能由命令层造一个无 host/无 temp 的 ctx 再调用（见 [`desktop_panel_ctx`]）；
/// 2. 面板的核心交互是「关掉画面也能看元素树」—— 元素枚举与抓帧必须是两条独立链路，
///    否则用户只是想看控件名也要付一次 PrintWindow + PNG 编码的代价；
/// 3. 工具面入口会顺带把快照写进会话缓存（`click label=N` 的唯一数据来源），
///    面板点击元素正是走 label，所以必须真的调用它，而不是在命令层自己拼一份结构。
///
/// ## 失败语义（重要）
/// **不抛异常**，一律返回结构化 JSON（`ok:false` + `error` + `uiaElements:null`）：
/// 面板每 2.5s 轮询一次，若会话刚关/窗口还没建就 reject，用户会被一条红色错误反复打断。
/// `uiaElements` 为 `null` 的语义是「本次没拿到元素树」，与 `count:0`（拿到了但确实没控件）区分。
///
/// 返回结构与前端 `src/desktop-panel/types.ts` 的 `DesktopSnapshot` 对齐（camelCase）。
#[tauri::command]
pub async fn desktop_snapshot(
    app: AppHandle,
    session_key: Option<String>,
    max_elements: Option<usize>,
    include_title_bar: Option<bool>,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let mut args = serde_json::json!({
        "session_key": session_key,
        // 面板**必须**用完整序列化：它要在画面上按 bounds/frameBounds 画元素高亮框，
        // 而工具面默认的 compact 为了省 token 已砍掉两组矩形。
        // 面板是本地 UI，不消耗 token，两者取向不同（与 desktop_screenshot 命令默认给图同理）。
        "element_detail": "full",
    });
    // 只透传显式给定的可选项：不传即用后端默认（80 条 / 不含标题栏），避免前端把默认值钉死。
    if let Some(n) = max_elements {
        args["max_elements"] = serde_json::json!(n);
    }
    if let Some(b) = include_title_bar {
        args["include_title_bar"] = serde_json::json!(b);
    }

    match crate::desktop::desktop_snapshot(&args, &ctx).await {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) => Ok(panel_snapshot_payload(v, session_key)),
            // 理论上不会发生（工具面统一返回 JSON 字符串），但绝不让它变成前端异常
            Err(e) => Ok(serde_json::json!({
                "ok": false,
                "error": format!("解析 snapshot 结果失败: {e}"),
                "sessionKey": session_key,
                "uiaElements": serde_json::Value::Null,
            })),
        },
        // 工具面失败时返回的同样是 JSON 字符串（`err_json` 信封，含 error/capability），
        // 解析成功就按同一套结构透出；解析不出来（极端情况）才包一层最简信封。
        Err(err_envelope) => {
            let v = serde_json::from_str::<serde_json::Value>(&err_envelope)
                .unwrap_or_else(|_| serde_json::json!({ "ok": false, "error": err_envelope }));
            Ok(panel_snapshot_payload(v, session_key))
        }
    }
}

/// 把工具面 `desktop_snapshot` 的信封（`{ ok, tool, data:{...} }`）拍平成面板用的 camelCase 载荷。
///
/// 为什么集中在一个纯函数里：成功与失败两条路径必须返回**同一形状**，否则面板要写两套分支。
fn panel_snapshot_payload(v: serde_json::Value, session_key: Option<String>) -> serde_json::Value {
    let null = serde_json::Value::Null;
    let data = v.get("data").cloned().unwrap_or(null.clone());
    // uia_elements 正常在 data 里；失败信封可能整体缺失 → 保持 null（≠ 空数组）
    let block = v
        .pointer("/data/uia_elements")
        .cloned()
        .or_else(|| v.get("uia_elements").cloned())
        .unwrap_or(null.clone());

    let items: Vec<serde_json::Value> = block
        .get("items")
        .and_then(|i| i.as_array())
        .map(|arr| arr.iter().map(to_camel_uia_element).collect())
        .unwrap_or_default();

    let uia_elements = if block.is_null() {
        null.clone()
    } else {
        let g = |k: &str| block.get(k).cloned().unwrap_or(null.clone());
        // `a11y_force_enabled` / `uia_names_usable` 唯一保留位置是 `data` 顶层
        //（api.rs 的 desktop_snapshot 已把 `uia_elements` 内的重复项删掉，
        //  每个信息只出现一次以压 token），这里跟随改读顶层，缺失时保留原兜底。
        let top = |k: &str| data.get(k).cloned().unwrap_or(null.clone());
        serde_json::json!({
            "implemented": g("implemented"),
            "count": g("count"),
            "descendantCount": g("descendant_count"),
            "namedCount": g("named_count"),
            "rawElementCount": g("raw_element_count"),
            "includeTitleBar": g("include_title_bar"),
            "maxElements": g("max_elements"),
            "a11yForced": top("a11y_force_enabled"),
            "a11yForceEnabled": top("a11y_force_enabled"),
            "uiaAvailable": g("uia_available"),
            "uiaNamesUsable": top("uia_names_usable"),
            "snapshotTtlMs": g("snapshot_ttl_ms"),
            "coordinateNote": g("coordinate_note"),
            "warnings": g("warnings"),
            "items": items,
        })
    };

    // inject_target 是面板「点击打到哪个子窗口」的唯一线索，顺带转 camelCase
    let inject = data.get("inject_target").cloned().unwrap_or(null.clone());
    let inject_target = if inject.is_null() {
        null.clone()
    } else {
        serde_json::json!({
            "kind": inject.get("kind").cloned().unwrap_or(null.clone()),
            "hwnd": inject.get("hwnd").cloned().unwrap_or(null.clone()),
            "class": inject.get("class").cloned().unwrap_or(null.clone()),
            "area": inject.get("area").cloned().unwrap_or(null.clone()),
            "note": inject.get("note").cloned().unwrap_or(null.clone()),
        })
    };

    // 能力矩阵同源冗余，复用 probe 命令那份转换，避免两边漂移
    let cap = v
        .get("capability")
        .cloned()
        .or_else(|| data.get("capability").cloned())
        .unwrap_or(null.clone());

    serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned(),
        "tool": v.get("tool").cloned(),
        "sessionKey": session_key,
        "windowTitle": data.get("window_title").cloned().unwrap_or(null.clone()),
        "windows": data.get("windows").cloned().unwrap_or(serde_json::json!([])),
        "windowCount": data.get("window_count").cloned().unwrap_or(serde_json::json!(0)),
        "rootHwnd": data.get("root_hwnd").cloned().unwrap_or(null.clone()),
        "rootRect": data.get("root_rect").cloned().unwrap_or(null.clone()),
        "injectTarget": inject_target,
        "frameworkHint": data.get("framework_hint").cloned().unwrap_or(null.clone()),
        "captureChannel": data.get("capture_channel").cloned().unwrap_or(null.clone()),
        "a11yForceEnabled": data.get("a11y_force_enabled").cloned().unwrap_or(null.clone()),
        // 元素条数唯一来源：`data.uia_elements.count`（api.rs 已删除外层 `uia_elements_count` 重复项）
        "uiaElementsCount": data
            .pointer("/uia_elements/count")
            .cloned()
            .unwrap_or(null.clone()),
        "uiaNamesUsable": data.get("uia_names_usable").cloned().unwrap_or(null.clone()),
        "coordinateOnly": data.get("coordinate_only").cloned().unwrap_or(null.clone()),
        "capability": to_camel_capability(&cap),
        "uiaElements": uia_elements,
    })
}

/// 单个 UIA 元素 snake_case → camelCase（字段与 `UiaElement::to_json` 逐项对应）。
fn to_camel_uia_element(el: &serde_json::Value) -> serde_json::Value {
    let g = |k: &str| el.get(k).cloned().unwrap_or(serde_json::Value::Null);
    serde_json::json!({
        "label": g("label"),
        "name": g("name"),
        "controlType": g("control_type"),
        "role": g("role"),
        "automationId": g("automation_id"),
        "className": g("class_name"),
        "bounds": g("bounds"),
        "frameBounds": g("frame_bounds"),
        "center": g("center"),
        "enabled": g("enabled"),
        "offscreen": g("offscreen"),
        "isInvokable": g("is_invokable"),
        "isKeyboardFocusable": g("is_keyboard_focusable"),
        "depth": g("depth"),
        "inTitleBar": g("in_title_bar"),
    })
}

/// 前端面板：抓一帧，返回 `DesktopFrame`（camelCase + data URL）。
///
/// `include_image` 默认 **true**（与工具面的默认 false 相反，这是有意的）：
/// 工具面的「默认不给图」是**模型 token 策略**（图会进上下文）；而这里是
/// 人工调试面板按需拉图，图片只渲染在本地 UI，不消耗任何 token，所以保持给图。
/// 保留成可选参数是为了让面板将来能做「按需加载」，不传则行为与改造前完全一致。
///
/// ## ⚠️ 与工具面的关键差异（2026-12-18 改造后）
///
/// 工具面 `crate::desktop::desktop_screenshot` 在 `include_image:true` 时**不再返回
/// `data_url`**（base64 会撑爆模型上下文，实测单张 65,499 字符 ≈ 43,900 tokens），
/// 改为落盘 + 返回 `image.saved_path` + 查看指引。
///
/// 但**面板必须拿到图**（UI 要渲染预览）。因此这里由命令层自己补这一步：
/// 读 `saved_path` 指向的文件 → 本地编码成 data URL → 仅返回给前端渲染。
///
/// 这样两侧各取所需：
/// - 模型侧：只拿路径，不占上下文（token 治理目标）
/// - 面板侧：拿到图，但图片**只在前端内存里渲染**，不进任何 prompt
#[tauri::command]
pub async fn desktop_screenshot(
    app: AppHandle,
    session_key: Option<String>,
    include_image: Option<bool>,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({
        "session_key": session_key,
        // 面板必须拿到图：显式 include_image=true；同时关掉元素枚举，
        // 因为面板只看画面，元素列表走独立的 desktop_snapshot 命令。
        "include_image": include_image.unwrap_or(true),
        "use_ui_tree": false,
    });
    let raw = crate::desktop::desktop_screenshot(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 screenshot 结果失败: {e}"))?;
    let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);

    // 工具面已不返回 data_url，改从落盘文件自行编码（详见函数文档「与工具面的关键差异」）。
    // 落盘失败或文件读不到时保持 Null —— 前端会走「未返回图片」分支提示，不会静默白屏。
    let image_meta = data.get("image").cloned().unwrap_or(serde_json::Value::Null);
    let data_url = panel_data_url_from_saved_path(&image_meta);

    Ok(serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned(),
        "dataUrl": data_url,
        "width": data.get("width").cloned().unwrap_or(serde_json::Value::Null),
        "height": data.get("height").cloned().unwrap_or(serde_json::Value::Null),
        "capturedAt": data.get("captured_at").cloned().unwrap_or(serde_json::Value::Null),
        // 门禁统计透出：面板可显示「distinctColors 偏低 → 可能还没绘制完」，比单纯报错有用
        "gate": data.get("gate").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

/// 从 `image.saved_path` 读文件并编码成 data URL（**仅供前端面板渲染**）。
///
/// 返回 `Null` 表示拿不到图（未落盘 / 文件不存在 / 读取失败），前端据此走
/// 「后端未返回图片数据」提示分支——这比返回半张图或假路径更诚实。
///
/// 不校验路径越界：`saved_path` 由本进程自己的 `paths::session_screenshot_dir` 生成，
/// 不是外部输入，且本函数只读不写、不删。
fn panel_data_url_from_saved_path(image_meta: &serde_json::Value) -> serde_json::Value {
    use base64::Engine;
    let Some(path_str) = image_meta.get("saved_path").and_then(|p| p.as_str()) else {
        return serde_json::Value::Null;
    };
    let Ok(bytes) = std::fs::read(path_str) else {
        return serde_json::Value::Null;
    };
    let mime = crate::models::detect_image_mime_and_ext(&bytes)
        .map(|(m, _)| m)
        .unwrap_or("image/png");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    serde_json::json!(format!("data:{mime};base64,{b64}"))
}

/// 前端面板：按帧坐标点击一次，返回 `DesktopClickResult`（camelCase）。
#[tauri::command]
pub async fn desktop_click(
    app: AppHandle,
    session_key: Option<String>,
    x: i32,
    y: i32,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({
        "session_key": session_key,
        "steps": [{ "op": "click", "x": x, "y": y, "desc": "面板人工点击" }],
    });
    let raw = crate::desktop::desktop_batch(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 click 结果失败: {e}"))?;
    let step = v
        .get("data")
        .and_then(|d| d.get("steps"))
        .and_then(|s| s.get(0))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let click = step
        .get("click")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let diff = click.get("diff").cloned().unwrap_or(serde_json::json!(0.0));
    let changed = click
        .get("effective")
        .cloned()
        .unwrap_or(serde_json::json!(false));

    Ok(serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned().or_else(|| step.get("error").cloned()),
        // diff 在工具面是 0~1 的比例，面板要百分比（types.ts 的字段名就叫 diffPercent）
        "diffPercent": diff.as_f64().map(|d| d * 100.0).unwrap_or(0.0),
        "changed": changed,
        "verdict": click.get("verdict").cloned(),
        "reason": click.get("reason").cloned(),
        "targetHwnd": click.get("target_hwnd").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

/// 前端面板：文本输入（仅当 `capability.keyboardChannel === 'cdp'` 时可用）。
#[tauri::command]
pub async fn desktop_type(
    app: AppHandle,
    session_key: Option<String>,
    text: String,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({
        "session_key": session_key,
        "steps": [{ "op": "type", "text": text, "desc": "面板人工输入" }],
    });
    let raw = crate::desktop::desktop_batch(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 type 结果失败: {e}"))?;
    let step = v
        .get("data")
        .and_then(|d| d.get("steps"))
        .and_then(|s| s.get(0))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned().or_else(|| step.get("error").cloned()),
        "result": step.get("type").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

/// 前端面板：单键/组合键（仅 CDP 通道可用）。
#[tauri::command]
pub async fn desktop_key(
    app: AppHandle,
    session_key: Option<String>,
    key: String,
) -> Result<serde_json::Value, String> {
    let ctx = desktop_panel_ctx(&app);
    let args = serde_json::json!({
        "session_key": session_key,
        "steps": [{ "op": "press_key", "key": key, "desc": "面板人工按键" }],
    });
    let raw = crate::desktop::desktop_batch(&args, &ctx).await?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 press_key 结果失败: {e}"))?;
    let step = v
        .get("data")
        .and_then(|d| d.get("steps"))
        .and_then(|s| s.get(0))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({
        "ok": v.get("ok").cloned().unwrap_or(serde_json::json!(false)),
        "error": v.get("error").cloned().or_else(|| step.get("error").cloned()),
        "result": step.get("press_key").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

#[tauri::command]
pub fn read_text_file(
    path: String,
    max_bytes: Option<usize>,
) -> Result<FileTextContent, String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    if !p.exists() {
        return Err(format!("文件不存在: {}", p.display()));
    }
    if !p.is_file() {
        return Err(format!("指定路径不是常规文件: {}", p.display()));
    }

    let meta = std::fs::metadata(p).map_err(|e| format!("获取文件信息失败: {e}"))?;
    let size_bytes = meta.len();
    let limit = max_bytes.unwrap_or(2 * 1024 * 1024);

    let mut file = std::fs::File::open(p).map_err(|e| format!("打开文件失败: {e}"))?;
    use std::io::Read;

    let mut check_buf = [0u8; 8192];
    let n = file.read(&mut check_buf).unwrap_or(0);
    let is_binary = check_buf[..n].contains(&0);

    if is_binary {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let language = detect_language_by_path(raw_trimmed);
        return Ok(FileTextContent {
            path: p.to_string_lossy().to_string(),
            name,
            content: String::new(),
            size_bytes,
            lines_count: 0,
            is_binary: true,
            is_truncated: false,
            language,
        });
    }

    use std::io::Seek;
    let _ = file.seek(std::io::SeekFrom::Start(0));

    let to_read = std::cmp::min(size_bytes, limit as u64) as usize;
    let mut buf = vec![0u8; to_read];
    let actual_read = file.read(&mut buf).map_err(|e| format!("读取内容失败: {e}"))?;
    buf.truncate(actual_read);

    let is_truncated = size_bytes > (actual_read as u64);
    let content = String::from_utf8_lossy(&buf).to_string();
    let lines_count = content.lines().count();
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let language = detect_language_by_path(raw_trimmed);

    Ok(FileTextContent {
        path: p.to_string_lossy().to_string(),
        name,
        content,
        size_bytes,
        lines_count,
        is_binary: false,
        is_truncated,
        language,
    })
}

#[tauri::command]
pub fn save_text_file(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    path: String,
    content: String,
    session_id: Option<String>,
) -> Result<(), String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    if let Some(parent) = p.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败: {e}"))?;
        }
    }
    std::fs::write(p, &content).map_err(|e| format!("保存文件失败: {e}"))?;

    let _ = app.emit("file_viewer:file_changed", serde_json::json!({
        "path": p.to_string_lossy().to_string()
    }));

    // 如果保存的是计划 Markdown 文件，重新广播当前权威看板状态
    let norm_path = raw_trimmed.replace('\\', "/");
    if norm_path.contains("/.harness/plans/") || norm_path.starts_with(".harness/plans/") {
        if let Some(ref sid) = session_id {
            if !sid.is_empty() {
                crate::plan::emit_board_updated(&app, &state, sid);
            }
        }
    }

    Ok(())
}

pub fn compute_unified_split_diff(
    old_text: &str,
    new_text: &str,
    project_key: &str,
    project_name: &str,
    path: &str,
    name: &str,
) -> TempFileDiff {
    let diff = similar::TextDiff::from_lines(old_text, new_text);
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut total_lines = 0usize;
    let mut truncated = false;
    let mut hunks = Vec::new();

    const DIFF_MAX_LINES: usize = 4000;

    'outer: for ops in diff.grouped_ops(3) {
        let mut lines: Vec<DiffLine> = Vec::new();
        for op in &ops {
            for ch in diff.iter_changes(op) {
                let tag = match ch.tag() {
                    similar::ChangeTag::Delete => "del",
                    similar::ChangeTag::Insert => "add",
                    similar::ChangeTag::Equal => "same",
                };
                match ch.tag() {
                    similar::ChangeTag::Insert => added += 1,
                    similar::ChangeTag::Delete => removed += 1,
                    similar::ChangeTag::Equal => {}
                }
                lines.push(DiffLine {
                    tag: tag.to_string(),
                    old_no: ch.old_index().map(|i| i + 1),
                    new_no: ch.new_index().map(|i| i + 1),
                    text: ch.value().trim_end_matches('\n').trim_end_matches('\r').to_string(),
                });
            }
        }
        if lines.is_empty() {
            continue;
        }
        if total_lines + lines.len() > DIFF_MAX_LINES {
            truncated = true;
            break 'outer;
        }
        let old_start = lines.iter().find_map(|l| l.old_no).unwrap_or(0);
        let new_start = lines.iter().find_map(|l| l.new_no).unwrap_or(0);
        let old_lines = lines.iter().filter(|l| l.old_no.is_some()).count();
        let new_lines = lines.iter().filter(|l| l.new_no.is_some()).count();
        total_lines += lines.len();

        hunks.push(DiffHunk {
            old_start,
            old_lines,
            new_start,
            new_lines,
            lines,
        });
    }

    let change = if added > 0 && removed == 0 {
        "added"
    } else if removed > 0 && added == 0 {
        "deleted"
    } else {
        "modified"
    };

    TempFileDiff {
        project_key: project_key.to_string(),
        project_name: project_name.to_string(),
        path: path.to_string(),
        name: name.to_string(),
        change: change.to_string(),
        binary: false,
        too_large: false,
        added,
        removed,
        truncated,
        hunks,
    }
}

#[tauri::command]
pub fn get_file_diff(
    path: String,
    old_content: Option<String>,
    new_content: Option<String>,
    workspace_path: Option<String>,
) -> Result<TempFileDiff, String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();

    if let (Some(ref old_str), Some(ref new_str)) = (&old_content, &new_content) {
        return Ok(compute_unified_split_diff(
            old_str,
            new_str,
            "custom",
            "变更比对",
            raw_trimmed,
            &name,
        ));
    }

    let disk_content = if p.is_file() {
        std::fs::read_to_string(p).unwrap_or_default()
    } else if let Some(ref ws) = workspace_path {
        let abs_p = Path::new(ws).join(raw_trimmed);
        if abs_p.is_file() {
            std::fs::read_to_string(&abs_p).unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let actual_new = new_content.unwrap_or(disk_content);

    let actual_old = if let Some(o) = old_content {
        o
    } else {
        let ws_dir = workspace_path
            .as_deref()
            .map(Path::new)
            .or_else(|| p.parent())
            .unwrap_or_else(|| Path::new("."));

        let rel_path = if let Ok(rel) = p.strip_prefix(ws_dir) {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            raw_trimmed.replace('\\', "/")
        };

        let output = std::process::Command::new("git")
            .args(["show", &format!("HEAD:{}", rel_path)])
            .current_dir(ws_dir)
            .output();

        match output {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).to_string()
            }
            _ => String::new(),
        }
    };

    Ok(compute_unified_split_diff(
        &actual_old,
        &actual_new,
        "workspace",
        "工作区",
        raw_trimmed,
        &name,
    ))
}

#[tauri::command]
pub fn get_plan_detail(
    state: State<'_, crate::AppState>,
    workspace_path: String,
    session_id: Option<String>,
    plan_id: Option<String>,
) -> Result<Option<Value>, String> {
    if workspace_path.is_empty() {
        return Ok(None);
    }
    let ws = Path::new(&workspace_path);
    let sid = session_id.unwrap_or_default();
    let plan_opt = if !sid.is_empty() {
        state.with_session_db(&sid, |conn| {
            Ok(crate::plan::find_plan_file(ws, &sid, plan_id.as_deref(), Some(conn)))
        }).unwrap_or(None)
    } else {
        let db = state.db.lock();
        crate::plan::find_plan_file(ws, &sid, plan_id.as_deref(), Some(&db))
    };
    if let Some((path, meta, body)) = plan_opt {
        let filename = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let steps = crate::plan::parse_steps_from_markdown(&body);
        Ok(Some(serde_json::json!({
            "meta": meta,
            "filename": filename,
            "body": body,
            "steps": steps,
        })))
    } else {
        Ok(None)
    }
}

#[tauri::command]
pub fn open_in_external_editor(path: String, line: Option<usize>) -> Result<(), String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    if !p.exists() {
        return Err(format!("文件不存在: {}", p.display()));
    }

    let line_num = line.unwrap_or(1);
    let target_arg = format!("{}:{}", raw_trimmed, line_num);

    // 1. 尝试使用 VS Code 打开并定位行
    if std::process::Command::new("code")
        .args(["--goto", &target_arg])
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    // 2. 尝试使用 Cursor 打开并定位行
    if std::process::Command::new("cursor")
        .args(["--goto", &target_arg])
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    // 3. 回退为操作系统默认程序打开
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(raw_trimmed)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(raw_trimmed)
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(raw_trimmed)
            .spawn();
    }

    Ok(())
}

#[tauri::command]
pub fn update_plan_step_status(
    app: AppHandle,
    state: State<'_, crate::AppState>,
    workspace_path: String,
    session_id: Option<String>,
    plan_id: Option<String>,
    step_index: usize,
    status: String,
) -> Result<(), String> {
    if workspace_path.is_empty() {
        return Err("工作区路径不能为空".into());
    }
    let ws = Path::new(&workspace_path);
    if let Some(ref sid) = session_id {
        state.with_session_db(sid, |conn| {
            crate::plan::update_plan_step_status(
                ws,
                Some(sid),
                plan_id.as_deref(),
                step_index,
                &status,
                Some(conn),
            )
        })?;
        crate::plan::emit_board_updated(&app, &state, sid);
    } else {
        let db = state.db.lock();
        crate::plan::update_plan_step_status(
            ws,
            None,
            plan_id.as_deref(),
            step_index,
            &status,
            Some(&db),
        )?;
    }

    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileOutlineItem {
    pub line: usize,
    pub symbol: String,
    pub kind: String,
}

#[tauri::command]
pub fn get_file_outline(path: String) -> Result<Vec<FileOutlineItem>, String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    if !p.is_file() {
        return Err(format!("文件不存在: {}", p.display()));
    }

    let text = std::fs::read_to_string(p).map_err(|e| format!("读取文件失败: {e}"))?;
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();

    let mut items = Vec::new();

    for (i, raw_line) in text.lines().enumerate() {
        let lineno = i + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let (is_match, kind) = match ext.as_str() {
            "rs" => {
                if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                    (false, "")
                } else {
                    let words: Vec<&str> = trimmed.split_whitespace().collect();
                    if words.iter().any(|&w| w == "fn") {
                        (true, "fn")
                    } else if words.iter().any(|&w| w == "struct") {
                        (true, "struct")
                    } else if words.iter().any(|&w| w == "enum") {
                        (true, "enum")
                    } else if words.iter().any(|&w| w == "trait") {
                        (true, "interface")
                    } else if words.iter().any(|&w| w == "impl") {
                        (true, "impl")
                    } else if words.iter().any(|&w| w == "type") {
                        (true, "type")
                    } else {
                        (false, "")
                    }
                }
            }
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
                if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                    (false, "")
                } else {
                    let t = if trimmed.starts_with("export default ") {
                        &trimmed["export default ".len()..]
                    } else if trimmed.starts_with("export ") {
                        &trimmed["export ".len()..]
                    } else {
                        trimmed
                    };

                    if t.starts_with("class ") {
                        (true, "class")
                    } else if t.starts_with("interface ") {
                        (true, "interface")
                    } else if t.starts_with("type ") {
                        (true, "type")
                    } else if t.starts_with("enum ") {
                        (true, "enum")
                    } else if t.starts_with("function ") || t.starts_with("async function ") {
                        (true, "fn")
                    } else if (t.starts_with("const ") || t.starts_with("let "))
                        && (t.contains("=>") || t.contains("function(") || t.contains("function ("))
                    {
                        (true, "fn")
                    } else {
                        (false, "")
                    }
                }
            }
            "py" => {
                if trimmed.starts_with('#') {
                    (false, "")
                } else if trimmed.starts_with("class ") {
                    (true, "class")
                } else if trimmed.starts_with("def ") || trimmed.starts_with("async def ") {
                    (true, "fn")
                } else {
                    (false, "")
                }
            }
            "go" => {
                if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                    (false, "")
                } else if trimmed.starts_with("func ") {
                    (true, "fn")
                } else if trimmed.starts_with("type ") && trimmed.contains("struct") {
                    (true, "struct")
                } else if trimmed.starts_with("type ") && trimmed.contains("interface") {
                    (true, "interface")
                } else if trimmed.starts_with("type ") {
                    (true, "type")
                } else {
                    (false, "")
                }
            }
            "java" | "cs" | "cpp" | "c" | "h" | "hpp" => {
                if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                    (false, "")
                } else if trimmed.starts_with("class ") || trimmed.contains(" class ") {
                    (true, "class")
                } else if trimmed.starts_with("interface ") || trimmed.contains(" interface ") {
                    (true, "interface")
                } else if trimmed.starts_with("enum ") || trimmed.contains(" enum ") {
                    (true, "enum")
                } else if trimmed.starts_with("struct ") || trimmed.contains(" struct ") {
                    (true, "struct")
                } else if trimmed.contains('(') && trimmed.contains(')') && !trimmed.ends_with(';') {
                    (true, "fn")
                } else {
                    (false, "")
                }
            }
            "md" | "markdown" => {
                if trimmed.starts_with('#') && trimmed.chars().take_while(|&c| c == '#').count() <= 6 {
                    (true, "heading")
                } else {
                    (false, "")
                }
            }
            _ => {
                if !raw_line.starts_with(' ')
                    && !raw_line.starts_with('\t')
                    && !trimmed.starts_with("//")
                    && !trimmed.starts_with('#')
                {
                    if trimmed.contains("fn ") || trimmed.contains("func ") || trimmed.contains("def ") {
                        (true, "fn")
                    } else if trimmed.contains("class ") {
                        (true, "class")
                    } else if trimmed.contains("interface ") {
                        (true, "interface")
                    } else if trimmed.contains("struct ") {
                        (true, "struct")
                    } else {
                        (false, "")
                    }
                } else {
                    (false, "")
                }
            }
        };

        if is_match {
            let clean_symbol = trimmed
                .trim_end_matches('{')
                .trim_end_matches(';')
                .trim()
                .chars()
                .take(120)
                .collect::<String>();

            items.push(FileOutlineItem {
                line: lineno,
                symbol: clean_symbol,
                kind: kind.to_string(),
            });

            if items.len() >= 300 {
                break;
            }
        }
    }

    Ok(items)
}

#[tauri::command]
pub fn revert_file_hunk(path: String, hunk: DiffHunk) -> Result<(), String> {
    let raw_trimmed = path.trim().trim_start_matches("file:///");
    let p = Path::new(raw_trimmed);
    if !p.is_file() {
        return Err(format!("目标文件不存在或无法写入: {}", p.display()));
    }

    let content = std::fs::read_to_string(p).map_err(|e| format!("读取文件失败: {e}"))?;
    let is_crlf = content.contains("\r\n");

    let expected_lines: Vec<String> = hunk
        .lines
        .iter()
        .filter(|l| l.tag != "del")
        .map(|l| l.text.clone())
        .collect();

    let replacement_lines: Vec<String> = hunk
        .lines
        .iter()
        .filter(|l| l.tag != "add")
        .map(|l| l.text.clone())
        .collect();

    let file_lines: Vec<String> = content
        .lines()
        .map(|s| s.to_string())
        .collect();

    if expected_lines.is_empty() {
        return Err("差异块内容为空，无法撤销".into());
    }

    let exp_len = expected_lines.len();
    let mut match_idx: Option<usize> = None;

    let target_hint = hunk.new_start.saturating_sub(1);
    if target_hint + exp_len <= file_lines.len()
        && file_lines[target_hint..target_hint + exp_len] == expected_lines[..]
    {
        match_idx = Some(target_hint);
    } else {
        let search_start = target_hint.saturating_sub(150);
        let search_end = (target_hint + 150).min(file_lines.len().saturating_sub(exp_len));
        for i in search_start..=search_end {
            if i + exp_len <= file_lines.len() && file_lines[i..i + exp_len] == expected_lines[..] {
                match_idx = Some(i);
                break;
            }
        }
    }

    let Some(start) = match_idx else {
        return Err("在当前文件中未匹配到该差异块内容，可能文件已被改动，请刷新后再试".into());
    };

    let mut new_file_lines = Vec::with_capacity(file_lines.len() - exp_len + replacement_lines.len());
    new_file_lines.extend_from_slice(&file_lines[..start]);
    new_file_lines.extend(replacement_lines);
    new_file_lines.extend_from_slice(&file_lines[start + exp_len..]);

    let sep = if is_crlf { "\r\n" } else { "\n" };
    let mut result_text = new_file_lines.join(sep);
    if content.ends_with('\n') && !result_text.ends_with('\n') {
        result_text.push_str(sep);
    }

    std::fs::write(p, result_text).map_err(|e| format!("写入撤销修改失败: {e}"))?;
    Ok(())
}

// ==================== 长任务（Long-Running Task）Commands ====================

#[tauri::command]
pub async fn start_long_task(
    app: AppHandle,
    session_id: String,
    goal: String,
    max_budget_tokens: Option<u64>,
) -> Result<LongTask, String> {
    crate::task::start_long_task(app, session_id, goal, max_budget_tokens)
}

#[tauri::command]
pub async fn pause_long_task(app: AppHandle, task_id: String) -> Result<(), String> {
    crate::task::pause_long_task(&app, &task_id)
}

#[tauri::command]
pub async fn resume_long_task(app: AppHandle, task_id: String) -> Result<LongTask, String> {
    crate::task::resume_long_task(&app, &task_id)
}

#[tauri::command]
pub async fn cancel_long_task(app: AppHandle, task_id: String) -> Result<(), String> {
    crate::task::cancel_long_task(&app, &task_id)
}

#[tauri::command]
pub async fn complete_long_task(
    app: AppHandle,
    task_id: String,
    summary: Option<String>,
    evidence: Option<String>,
) -> Result<LongTask, String> {
    crate::task::complete_long_task(&app, &task_id, summary.as_deref(), evidence.as_deref())
}

#[tauri::command]
pub fn get_active_task(app: AppHandle, session_id: String) -> Result<Option<LongTask>, String> {
    crate::task::get_active_task(&app, &session_id)
}

#[tauri::command]
pub fn list_task_checkpoints(app: AppHandle, task_id: String) -> Result<Vec<TaskCheckpoint>, String> {
    crate::task::list_task_checkpoints(&app, &task_id)
}

#[tauri::command]
pub fn rollback_to_checkpoint(app: AppHandle, checkpoint_id: String) -> Result<LongTask, String> {
    crate::task::rollback_to_checkpoint(&app, &checkpoint_id)
}

#[tauri::command]
pub fn update_task_subtasks(
    app: AppHandle,
    task_id: String,
    subtasks: Vec<TaskSubItem>,
) -> Result<LongTask, String> {
    crate::task::update_task_subtasks(&app, &task_id, subtasks)
}

// ---------- 影子快照与时光机（多轮撤回/重做/Diff审查） ----------

/// 撤回会话到指定消息（从该消息起，后续所有消息及执行过程置灰，代码物理还原到该消息发起前）
#[tauri::command]
pub async fn revert_to_message(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    message_id: String,
    force: Option<bool>,
) -> Result<RevertResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    if is_run_active(&state, &session_id) {
        return Err("Agent 正在运行中，无法撤回对话".into());
    }
    let (ws, data_dir, snapshots, target_seq) = {
        let (ws, dir) = {
            let db = state.db.lock();
            let session = store::get_session(&db, &session_id)?
                .ok_or_else(|| format!("会话未找到: {session_id}"))?;
            let dir = {
                let lock = state.data_dir.lock();
                lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
            };
            (PathBuf::from(session.workspace_path), dir)
        };
        let (snaps, seq) = state.with_session_db(&session_id, |conn| {
            let msg = store::get_message(conn, &message_id)?
                .ok_or_else(|| format!("消息未找到: {message_id}"))?;
            let snaps = store::list_snapshots_after_seq(conn, &session_id, msg.seq)?;
            Ok((snaps, msg.seq))
        })?;
        (ws, dir, snaps, seq)
    };

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::revert_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success {
        let now = store::now();
        let (affected_msgs, active_plan_opt) = state.with_session_db(&session_id, |conn| {
            let affected_ids = store::mark_messages_and_snapshots_reverted_after_seq(conn, &session_id, target_seq, Some(&now))?;
            let mut msgs = Vec::new();
            for mid in &affected_ids {
                if let Ok(Some(msg)) = store::get_message(conn, mid) {
                    msgs.push(msg);
                }
            }
            let active_plan_opt = crate::plan::sync_session_plans_after_revert(conn, &ws, &session_id).unwrap_or(None);
            Ok((msgs, active_plan_opt))
        })?;
        for msg in affected_msgs {
            let _ = app.emit("message:update", &msg);
        }
        let _ = app.emit("session:plans", &serde_json::json!({
            "sessionId": session_id,
            "activePlanId": active_plan_opt,
        }));
        let _ = app.emit("file_viewer:file_changed", serde_json::json!({
            "path": format!("{}/.harness/plans", ws.to_string_lossy())
        }));
        let _ = app.emit("file_viewer:file_changed", serde_json::json!({
            "path": format!("{}/.harness/memory", ws.to_string_lossy())
        }));
        let _ = app.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
        crate::plan::emit_board_updated(&app, &state, &session_id);
    }

    Ok(res)
}

/// 重新应用（恢复）从指定消息开始的所有修改（消息取消置灰，代码正序物理写回最新）
#[tauri::command]
pub async fn reapply_from_message(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    message_id: String,
    force: Option<bool>,
) -> Result<ReapplyResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    if is_run_active(&state, &session_id) {
        return Err("Agent 正在运行中，无法重新应用对话".into());
    }
    let (ws, data_dir, snapshots, target_seq) = {
        let (ws, dir) = {
            let db = state.db.lock();
            let session = store::get_session(&db, &session_id)?
                .ok_or_else(|| format!("会话未找到: {session_id}"))?;
            let dir = {
                let lock = state.data_dir.lock();
                lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
            };
            (PathBuf::from(session.workspace_path), dir)
        };
        let (snaps, seq) = state.with_session_db(&session_id, |conn| {
            let msg = store::get_message(conn, &message_id)?
                .ok_or_else(|| format!("消息未找到: {message_id}"))?;
            let snaps = store::list_reverted_snapshots_after_seq(conn, &session_id, msg.seq)?;
            Ok((snaps, msg.seq))
        })?;
        (ws, dir, snaps, seq)
    };

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::reapply_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success {
        let (affected_msgs, active_plan_opt) = state.with_session_db(&session_id, |conn| {
            let affected_ids = store::mark_messages_and_snapshots_reverted_after_seq(conn, &session_id, target_seq, None)?;
            let mut msgs = Vec::new();
            for mid in &affected_ids {
                if let Ok(Some(msg)) = store::get_message(conn, mid) {
                    msgs.push(msg);
                }
            }
            let active_plan_opt = crate::plan::sync_session_plans_after_revert(conn, &ws, &session_id).unwrap_or(None);
            Ok((msgs, active_plan_opt))
        })?;
        for msg in affected_msgs {
            let _ = app.emit("message:update", &msg);
        }
        let _ = app.emit("session:plans", &serde_json::json!({
            "sessionId": session_id,
            "activePlanId": active_plan_opt,
        }));
        let _ = app.emit("file_viewer:file_changed", serde_json::json!({
            "path": format!("{}/.harness/plans", ws.to_string_lossy())
        }));
        let _ = app.emit("file_viewer:file_changed", serde_json::json!({
            "path": format!("{}/.harness/memory", ws.to_string_lossy())
        }));
        let _ = app.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
        crate::plan::emit_board_updated(&app, &state, &session_id);
    }

    Ok(res)
}

/// 删除已撤回内容的结果
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PurgeResult {
    /// 被物理删除的消息条数
    pub deleted_messages: usize,
    /// 被物理删除的工具事件条数
    pub deleted_tool_events: usize,
    /// 被物理删除的快照元数据条数
    pub deleted_snapshots: usize,
    /// 被物理删除的运行记录条数
    pub deleted_runs: usize,
    /// 被物理删除的快照 blob 文件数
    pub deleted_blobs: usize,
}

/// 物理删除会话中所有已撤回的对话内容（不可恢复）。
///
/// 删除范围：撤回点（最早一条已撤回消息）及其之后的 messages / tool_events /
/// tool_file_snapshots / llm_requests / session_compactions / runs 残留，
/// 以及不再被任何快照引用的 CAS blob 实体文件。
/// 工作区文件在撤回阶段已被还原，此处不再改动文件内容。
#[tauri::command]
pub async fn purge_withdrawn_messages(
    state: State<'_, crate::AppState>,
    app: AppHandle,
    session_id: String,
) -> Result<PurgeResult, String> {
    if is_run_active(&state, &session_id) {
        return Err("Agent 正在运行中，无法删除已撤回内容".into());
    }
    let data_dir = {
        let lock = state.data_dir.lock();
        lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
    };
    let ws = {
        let db = state.db.lock();
        store::get_session(&db, &session_id)?
            .map(|s| PathBuf::from(s.workspace_path))
            .ok_or_else(|| format!("会话未找到: {session_id}"))?
    };

    // 1. 物理清除本会话分库中的已撤回内容
    let stats = state.with_session_db(&session_id, |conn| {
        store::purge_withdrawn_messages(conn, &session_id)
    })?;

    // 2. CAS blob 引用计数：仅删除不再被任何会话快照引用的实体文件
    let mut deleted_blobs = 0usize;
    if !stats.candidate_blob_hashes.is_empty() {
        // 收集所有其他活跃会话库中的引用情况
        let active_sids = state.session_pool.active_session_ids();
        for hash in &stats.candidate_blob_hashes {
            let mut referenced = false;
            for sid in &active_sids {
                if sid == &session_id {
                    continue;
                }
                if let Ok(n) = state.with_session_db(sid, |conn| {
                    store::count_snapshot_blob_references(conn, hash)
                }) {
                    if n > 0 {
                        referenced = true;
                        break;
                    }
                }
            }
            if referenced {
                continue;
            }
            let path = crate::snapshot_fs::blob_path(&data_dir, hash);
            if path.is_file() && std::fs::remove_file(&path).is_ok() {
                deleted_blobs += 1;
            }
        }
    }

    // 3. 清理 message_id → session_id 缓存，避免已删消息残留陈旧映射
    {
        let mut cache = state.message_session_cache.lock();
        for mid in &stats.message_ids {
            cache.remove(mid);
        }
    }

    // 4. 刷新界面
    let _ = app.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
    emit_session(&state, &app, &session_id);
    if let Ok(active_plan_opt) = state.with_session_db(&session_id, |conn| {
        crate::plan::sync_session_plans_after_revert(conn, &ws, &session_id)
    }) {
        let _ = app.emit("session:plans", &serde_json::json!({
            "sessionId": session_id,
            "activePlanId": active_plan_opt,
        }));
    }
    crate::plan::emit_board_updated(&app, &state, &session_id);

    Ok(PurgeResult {
        deleted_messages: stats.messages,
        deleted_tool_events: stats.tool_events,
        deleted_snapshots: stats.snapshots,
        deleted_runs: stats.runs,
        deleted_blobs,
    })
}

#[tauri::command]
pub async fn revert_message_turn(
    state: State<'_, crate::AppState>,
    message_id: String,
    force: Option<bool>,
) -> Result<RevertResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        store::list_snapshots_for_turn(conn, &message_id)
    })?;

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::revert_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success {
        let now = store::now();
        let (affected_msgs, active_plan_opt) = state.with_session_db(&session_id, |conn| {
            let affected_ids = store::mark_snapshots_reverted_for_turn(conn, &message_id, Some(&now))?;
            let mut msgs = Vec::new();
            for mid in &affected_ids {
                if let Ok(Some(msg)) = store::get_message(conn, mid) {
                    msgs.push(msg);
                }
            }
            let active_plan_opt = crate::plan::sync_session_plans_after_revert(conn, &ws, &session_id).unwrap_or(None);
            Ok((msgs, active_plan_opt))
        })?;
        for msg in affected_msgs {
            state.emit("message:update", &msg);
        }
        state.emit("session:plans", &serde_json::json!({
            "sessionId": session_id,
            "activePlanId": active_plan_opt,
        }));
        state.emit("file_viewer:file_changed", &serde_json::json!({
            "path": format!("{}/.harness/plans", ws.to_string_lossy())
        }));
        state.emit("file_viewer:file_changed", &serde_json::json!({
            "path": format!("{}/.harness/memory", ws.to_string_lossy())
        }));
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
        if let Some(app) = state.app.get() {
            crate::plan::emit_board_updated(app, &state, &session_id);
        }
    }

    Ok(res)
}

#[tauri::command]
pub async fn reapply_message_turn(
    state: State<'_, crate::AppState>,
    message_id: String,
    force: Option<bool>,
) -> Result<ReapplyResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        store::list_snapshots_for_turn(conn, &message_id)
    })?;

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::reapply_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success {
        let (affected_msgs, active_plan_opt) = state.with_session_db(&session_id, |conn| {
            let affected_ids = store::mark_snapshots_reverted_for_turn(conn, &message_id, None)?;
            let mut msgs = Vec::new();
            for mid in &affected_ids {
                if let Ok(Some(msg)) = store::get_message(conn, mid) {
                    msgs.push(msg);
                }
            }
            let active_plan_opt = crate::plan::sync_session_plans_after_revert(conn, &ws, &session_id).unwrap_or(None);
            Ok((msgs, active_plan_opt))
        })?;
        for msg in affected_msgs {
            state.emit("message:update", &msg);
        }
        state.emit("session:plans", &serde_json::json!({
            "sessionId": session_id,
            "activePlanId": active_plan_opt,
        }));
        state.emit("file_viewer:file_changed", &serde_json::json!({
            "path": format!("{}/.harness/plans", ws.to_string_lossy())
        }));
        state.emit("file_viewer:file_changed", &serde_json::json!({
            "path": format!("{}/.harness/memory", ws.to_string_lossy())
        }));
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
        if let Some(app) = state.app.get() {
            crate::plan::emit_board_updated(app, &state, &session_id);
        }
    }

    Ok(res)
}

#[tauri::command]
pub async fn revert_tool_event(
    state: State<'_, crate::AppState>,
    tool_event_id: String,
    force: Option<bool>,
) -> Result<RevertResult, String> {
    let session_id = state.find_session_by_tool_event_id(&tool_event_id)
        .ok_or_else(|| format!("工具事件未找到: {tool_event_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        store::list_snapshots_for_event(conn, &tool_event_id)
    })?;
    if snapshots.is_empty() {
        return Ok(RevertResult {
            success: true,
            reverted_files: vec![],
            has_conflict: false,
            conflicted_files: vec![],
            message: "该工具调用无文件修改快照".into(),
        });
    }
    let message_id = snapshots[0].message_id.clone();
    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::revert_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success && !snapshots.is_empty() {
        let now = store::now();
        let msg_opt = state.with_session_db(&session_id, |conn| {
            store::mark_snapshot_reverted_for_event(conn, &tool_event_id, Some(&now))?;
            store::get_message(conn, &message_id)
        })?;
        if let Some(msg) = msg_opt {
            state.emit("message:update", &msg);
        }
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
    }

    Ok(res)
}

#[tauri::command]
pub async fn reapply_tool_event(
    state: State<'_, crate::AppState>,
    tool_event_id: String,
    force: Option<bool>,
) -> Result<ReapplyResult, String> {
    let session_id = state.find_session_by_tool_event_id(&tool_event_id)
        .ok_or_else(|| format!("工具事件未找到: {tool_event_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        store::list_snapshots_for_event(conn, &tool_event_id)
    })?;
    if snapshots.is_empty() {
        return Ok(ReapplyResult {
            success: true,
            reapplied_files: vec![],
            has_conflict: false,
            conflicted_files: vec![],
            message: "该工具调用无文件修改快照".into(),
        });
    }
    let message_id = snapshots[0].message_id.clone();
    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::reapply_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success && !snapshots.is_empty() {
        let msg_opt = state.with_session_db(&session_id, |conn| {
            store::mark_snapshot_reverted_for_event(conn, &tool_event_id, None)?;
            store::get_message(conn, &message_id)
        })?;
        if let Some(msg) = msg_opt {
            state.emit("message:update", &msg);
        }
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
    }

    Ok(res)
}

#[tauri::command]
pub async fn revert_turn_file(
    state: State<'_, crate::AppState>,
    message_id: String,
    file_path: String,
    force: Option<bool>,
) -> Result<RevertResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        let snaps = store::list_snapshots_for_turn(conn, &message_id)?;
        Ok(snaps.into_iter().filter(|s| s.file_path == file_path).collect::<Vec<_>>())
    })?;

    if snapshots.is_empty() {
        return Ok(RevertResult {
            success: true,
            reverted_files: vec![],
            has_conflict: false,
            conflicted_files: vec![],
            message: "该文件在本轮无修改快照".into(),
        });
    }

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::revert_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success && !snapshots.is_empty() {
        let now = store::now();
        let snap_ids: Vec<String> = snapshots.iter().map(|s| s.id.clone()).collect();
        let msg_opt = state.with_session_db(&session_id, |conn| {
            store::mark_snapshots_reverted_by_ids(conn, &snap_ids, Some(&now))?;
            store::get_message(conn, &message_id)
        })?;
        if let Some(msg) = msg_opt {
            state.emit("message:update", &msg);
        }
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
    }

    Ok(res)
}

#[tauri::command]
pub async fn reapply_turn_file(
    state: State<'_, crate::AppState>,
    message_id: String,
    file_path: String,
    force: Option<bool>,
) -> Result<ReapplyResult, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    let (ws, data_dir) = {
        let db = state.db.lock();
        let session = store::get_session(&db, &session_id)?
            .ok_or_else(|| format!("会话未找到: {session_id}"))?;
        let dir = {
            let lock = state.data_dir.lock();
            lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
        };
        (PathBuf::from(session.workspace_path), dir)
    };
    let snapshots = state.with_session_db(&session_id, |conn| {
        let snaps = store::list_snapshots_for_turn(conn, &message_id)?;
        Ok(snaps.into_iter().filter(|s| s.file_path == file_path).collect::<Vec<_>>())
    })?;

    if snapshots.is_empty() {
        return Ok(ReapplyResult {
            success: true,
            reapplied_files: vec![],
            has_conflict: false,
            conflicted_files: vec![],
            message: "该文件在本轮无修改快照".into(),
        });
    }

    let force = force.unwrap_or(false);
    let res = crate::snapshot_revert::reapply_snapshots(&ws, &data_dir, &snapshots, force).await?;

    if res.success && !snapshots.is_empty() {
        let snap_ids: Vec<String> = snapshots.iter().map(|s| s.id.clone()).collect();
        let msg_opt = state.with_session_db(&session_id, |conn| {
            store::mark_snapshots_reverted_by_ids(conn, &snap_ids, None)?;
            store::get_message(conn, &message_id)
        })?;
        if let Some(msg) = msg_opt {
            state.emit("message:update", &msg);
        }
        state.emit("messages:changed", &serde_json::json!({ "sessionId": session_id }));
    }

    Ok(res)
}

#[tauri::command]
pub async fn get_turn_diff(
    state: State<'_, crate::AppState>,
    message_id: String,
) -> Result<Vec<SnapshotFileDiff>, String> {
    let session_id = state.find_session_by_message_id(&message_id)
        .ok_or_else(|| format!("消息未找到: {message_id}"))?;
    let data_dir = {
        let lock = state.data_dir.lock();
        lock.clone().unwrap_or_else(|| state.default_data_dir.clone())
    };
    let mut snapshots = state.with_session_db(&session_id, |conn| {
        store::list_snapshots_for_turn(conn, &message_id)
    })?;

    if snapshots.is_empty() {
        let db = state.db.lock();
        if let Ok(snaps) = store::list_snapshots_for_turn(&db, &message_id) {
            if !snaps.is_empty() {
                snapshots = snaps;
            }
        }
        if snapshots.is_empty() {
            if let Ok(snaps) = store::list_snapshots_for_message(&db, &message_id) {
                if !snaps.is_empty() {
                    snapshots = snaps;
                }
            }
        }
    }

    crate::snapshot_revert::get_snapshots_diff_details(&data_dir, &snapshots).await
}

#[tauri::command]
pub async fn query_tool_logs(
    state: State<'_, crate::AppState>,
    filter: crate::models::ToolLogFilter,
) -> Result<crate::models::ToolLogQueryResult, String> {
    if let Some(ref sid) = filter.session_id {
        let mut session_filter = filter.clone();
        session_filter.project_id = None;
        return state.with_session_db(sid, |conn| {
            store::query_tool_logs(conn, &session_filter)
        });
    }

    let storage_mode = state.storage_mode.load(std::sync::atomic::Ordering::Relaxed);
    if storage_mode == crate::store::core::MODE_SINGLE {
        let db = state.db.lock();
        return store::query_tool_logs(&db, &filter);
    }

    struct SessionTarget {
        id: String,
        title: String,
        project_id: Option<String>,
    }

    let target_sessions: Vec<SessionTarget> = {
        let db = state.db.lock();
        let mut sql = "SELECT id, title, project_id FROM sessions WHERE 1=1".to_string();
        if let Some(ref pid) = filter.project_id {
            let trimmed = pid.trim();
            if !trimmed.is_empty() && trimmed != "all" {
                if trimmed == "unassigned" {
                    sql.push_str(" AND (project_id IS NULL OR project_id = '')");
                } else {
                    sql.push_str(&format!(" AND project_id = '{trimmed}'"));
                }
            }
        }
        let category = filter.category.as_deref().unwrap_or("all");
        if category == "tool" {
            sql.push_str(" AND tool_event_count > 0");
        } else if category == "conversation" || category == "message" {
            sql.push_str(" AND msg_count > 0");
        } else {
            sql.push_str(" AND (tool_event_count > 0 OR msg_count > 0)");
        }
        if let Some(ref sd) = filter.start_date {
            let trimmed = sd.trim();
            if !trimmed.is_empty() {
                let d = crate::text::clip_head(trimmed, 10).0;
                sql.push_str(&format!(" AND substr(COALESCE(last_message_at, created_at), 1, 10) >= '{d}'"));
            }
        }
        sql.push_str(" ORDER BY last_message_at DESC, id DESC");
        let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionTarget {
                id: r.get(0)?,
                title: r.get(1)?,
                project_id: r.get(2)?,
            })
        }).map_err(|e| e.to_string())?;
        rows.filter_map(|r| r.ok()).collect()
    };

    let page = filter.page.unwrap_or(1).max(1) as usize;
    let page_size = filter.page_size.unwrap_or(30).clamp(1, 200) as usize;

    let mut all_items = Vec::new();
    let mut total_count: u32 = 0;
    let mut error_count: u32 = 0;

    for s in target_sessions {
        let mut session_filter = filter.clone();
        session_filter.session_id = Some(s.id.clone());
        session_filter.project_id = None;
        session_filter.page = Some(1);
        session_filter.page_size = Some((page * page_size) as u32);
        let res = state.with_session_db(&s.id, |conn| {
            store::query_tool_logs(conn, &session_filter)
        });
        if let Ok(r) = res {
            total_count += r.total_count;
            error_count += r.error_count;
            for mut item in r.items {
                if item.session_title.is_empty() {
                    item.session_title = s.title.clone();
                }
                if item.project_id.is_none() {
                    item.project_id = s.project_id.clone();
                }
                all_items.push(item);
            }
        }
    }

    all_items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let total_pages = if total_count == 0 {
        1
    } else {
        ((total_count as f64) / (page_size as f64)).ceil() as u32
    };
    let start = ((page - 1) * page_size).min(all_items.len());
    let end = (start + page_size).min(all_items.len());
    let paged_items = all_items[start..end].to_vec();

    Ok(crate::models::ToolLogQueryResult {
        total_count,
        error_count,
        items: paged_items,
        top_errors: vec![],
        page: page as u32,
        page_size: page_size as u32,
        total_pages,
    })
}

#[tauri::command]
pub async fn get_llm_request_trace(
    state: State<'_, crate::AppState>,
    message_id: String,
) -> Result<Option<crate::models::LlmRequestTrace>, String> {
    // 优先读日志库（三库分离后新写入落 logs-YYYYMM.db，payload 大字段懒加载回读）
    {
        let dir = state.data_dir.lock().clone();
        if let Some(ref d) = dir {
            let trace = crate::store::logs::load_llm_trace(&crate::store::logs::logs_root(d), &message_id)?;
            if trace.is_some() {
                return Ok(trace);
            }
        }
    }
    // 回退：历史数据仍在会话库 / 主库（hybrid 兼容读路径）
    if let Some(sid) = state.find_session_by_message_id(&message_id) {
        state.with_session_db(&sid, |conn| crate::store::get_llm_request_trace(conn, &message_id))
    } else {
        let db = state.db.lock();
        crate::store::get_llm_request_trace(&db, &message_id)
    }
}

#[tauri::command]
pub async fn list_mcp_servers(state: State<'_, crate::AppState>) -> Result<Vec<crate::mcp::McpServerConfig>, String> {
    let db = state.db.lock();
    crate::store::list_mcp_servers(&db)
}

#[tauri::command]
pub async fn save_mcp_server(
    cfg: crate::mcp::McpServerConfig,
    state: State<'_, crate::AppState>,
) -> Result<Vec<crate::mcp::McpToolDefinition>, String> {
    {
        let db = state.db.lock();
        crate::store::save_mcp_server(&db, &cfg)?;
    }
    crate::mcp::global_mcp_manager().start_server(&cfg).await
}

#[tauri::command]
pub async fn delete_mcp_server(
    id: String,
    state: State<'_, crate::AppState>,
) -> Result<bool, String> {
    crate::mcp::global_mcp_manager().stop_server(&id).await;
    let db = state.db.lock();
    crate::store::delete_mcp_server(&db, &id)
}

#[tauri::command]
pub async fn test_mcp_server(
    command: String,
    args: Vec<String>,
    env: std::collections::HashMap<String, String>,
) -> Result<Vec<crate::mcp::McpToolDefinition>, String> {
    crate::mcp::global_mcp_manager().test_connection(&command, &args, &env).await
}

#[tauri::command]
pub async fn reload_mcp_servers(state: State<'_, crate::AppState>) -> Result<(), String> {
    let servers = {
        let db = state.db.lock();
        crate::store::list_mcp_servers(&db)?
    };
    crate::mcp::global_mcp_manager().reload_from_db(servers).await;
    Ok(())
}

#[tauri::command]
pub async fn get_browser_debug_state(
    session_id: String,
) -> Result<crate::browser::BrowserDebugState, String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    session.get_debug_state().await
}

#[tauri::command]
pub async fn browser_user_interact(
    session_id: String,
    action: String,
    x: Option<f64>,
    y: Option<f64>,
    text: Option<String>,
) -> Result<serde_json::Value, String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;

    match action.as_str() {
        "click" => {
            if let Some(ref t) = text {
                let clean = t.trim();
                if clean.starts_with('@') || !clean.is_empty() {
                    let _ = session.interact("click", clean, None).await?;
                    // @ref 路径无坐标，无法做 elementFromPoint 判定；焦点来源按 native 处理
                    let focus = session.query_focused_element(None, None, false).await;
                    return Ok(serde_json::json!({ "clicked": true, "focus": focus }));
                }
            }
            let px = x.unwrap_or(0.0);
            let py = y.unwrap_or(0.0);
            // user_click 返回「是否执行了精确兜底聚焦」，用于标记 focus.source
            let fallback_applied = session.user_click(px, py).await?;
            // 点击后查询焦点元素：前端据此判断是否把键盘焦点切到面板输入框
            // （聚焦语义重构，2026-12-02）
            let focus = session
                .query_focused_element(Some(px), Some(py), fallback_applied)
                .await;
            Ok(serde_json::json!({ "clicked": true, "focus": focus }))
        }
        "type" => {
            let t = text.unwrap_or_default();
            session.user_type_text(&t).await?;
            Ok(serde_json::json!({ "typed": true }))
        }
        // 【2026-12-02】按键穿透：把 Backspace / Delete 等按键真实派发进网页。
        //
        // 使用场景：外层输入框为空时按退格，用户意图是「删网页里的字」而非「删外层空框」。
        // 底层能力由 `session.dispatch_key()` 提供（已支持 Backspace/Delete/Tab/方向键等）。
        "key" => {
            let k = text.unwrap_or_default();
            let key = k.trim();
            if key.is_empty() {
                return Err("缺少按键名".to_string());
            }
            let ok = session.dispatch_key(key).await;
            if !ok {
                return Err(format!("不支持的按键: {key}"));
            }
            Ok(serde_json::json!({ "keySent": key }))
        }
        // 【2026-12-02】一次性清空网页当前聚焦输入框（Ctrl+Backspace 使用）。
        //
        // 为什么不用逐次 Backspace：长文本要按几十次，体验不可接受。
        // 为什么不用简单的 `el.value = ''`：React/Vue 受控组件会拦截直接赋值，
        // 必须走原型链原生 setter 并派发 input/change 事件，双向绑定才会同步。
        "clear" => {
            let script = r#"(() => {
    try {
        const a = document.activeElement;
        if (!a || a === document.body || a === document.documentElement) {
            return { cleared: false, reason: 'no-focus' };
        }
        const tag = (a.tagName || '').toUpperCase();
        if (tag === 'INPUT' || tag === 'TEXTAREA') {
            const proto = tag === 'INPUT' ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
            if (desc && desc.set) {
                desc.set.call(a, '');
            } else {
                a.value = '';
            }
            a.dispatchEvent(new Event('input', { bubbles: true }));
            a.dispatchEvent(new Event('change', { bubbles: true }));
            return { cleared: true };
        }
        if (a.isContentEditable === true) {
            a.textContent = '';
            a.dispatchEvent(new InputEvent('input', { bubbles: true }));
            return { cleared: true };
        }
        return { cleared: false, reason: 'not-editable' };
    } catch (e) {
        return { cleared: false, reason: String(e) };
    }
})()"#;
            let res = session
                .cdp()
                .send(
                    "Runtime.evaluate",
                    Some(serde_json::json!({
                        "expression": script,
                        "returnByValue": true
                    })),
                    Some(session.target_session_id()),
                    std::time::Duration::from_secs(3),
                )
                .await?;
            let cleared = res
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.get("cleared"))
                .and_then(|c| c.as_bool())
                .unwrap_or(false);
            Ok(serde_json::json!({ "cleared": cleared }))
        }
        _ => Err(format!("不支持的人工交互动作: {action}")),
    }
}

#[tauri::command]
pub async fn browser_navigate_url(
    state: State<'_, crate::AppState>,
    session_id: String,
    url: String,
) -> Result<crate::browser::BrowserDebugState, String> {
    crate::browser::diag::log(
        "command",
        format!("browser_navigate_url 进入: session_id={session_id}, url={url}"),
    );
    let clean_url = url.trim();
    if clean_url.is_empty() {
        crate::browser::diag::log("command", "URL 为空，直接返回错误");
        return Err("URL 不能为空".to_string());
    }
    let ws_path = {
        let db = state.db.lock();
        store::get_session(&db, &session_id)
            .ok()
            .flatten()
            .map(|s| std::path::PathBuf::from(s.workspace_path))
    };
    crate::browser::diag::log("command", format!("解析到 workspace: {ws_path:?}"));
    let manager = crate::browser::global_browser_manager();
    // 与 Agent 工具侧共用同一 key 解析，避免「人看 A、Agent 操作 B」
    let s_key = crate::browser::resolve_session_key(None, Some(&session_id));
    crate::browser::diag::log("command", format!("session_key={s_key}，开始 get_or_create"));
    let session = match manager.get_or_create(&s_key, true, ws_path).await {
        Ok(s) => {
            crate::browser::diag::log("command", "get_or_create 成功，开始 navigate");
            s
        }
        Err(e) => {
            crate::browser::diag::log("command", format!("get_or_create 失败: {e}"));
            return Err(e);
        }
    };
    let res = session.navigate(clean_url).await;
    match &res {
        Ok(st) => crate::browser::diag::log(
            "command",
            format!("navigate 成功: url={}, 元素数={}", st.url, st.elements.len()),
        ),
        Err(e) => crate::browser::diag::log("command", format!("navigate 失败: {e}")),
    }
    res
}

#[tauri::command]
pub async fn browser_capture_screenshot(
    session_id: String,
    full_page: Option<bool>,
) -> Result<String, String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    let raw = session.capture_screenshot(full_page.unwrap_or(false)).await?;
    if raw.starts_with("data:") {
        Ok(raw)
    } else {
        Ok(format!("data:image/jpeg;base64,{raw}"))
    }
}

#[tauri::command]
pub async fn close_browser_session(
    session_id: String,
) -> Result<(), String> {
    crate::browser::global_browser_manager().close(&session_id).await;
    Ok(())
}

#[tauri::command]
pub async fn browser_user_wheel(
    session_id: String,
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    session.user_wheel(x, y, delta_x, delta_y).await
}

#[tauri::command]
pub async fn browser_scroll_viewport(
    session_id: String,
    direction: Option<String>,
    distance: Option<f64>,
    target: Option<String>,
) -> Result<crate::browser::BrowserDebugState, String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    session
        .scroll(
            direction.as_deref(),
            distance,
            target.as_deref(),
        )
        .await
}

#[tauri::command]
pub async fn browser_reload_page(
    session_id: String,
) -> Result<crate::browser::BrowserDebugState, String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    session.reload_page().await
}

#[tauri::command]
pub async fn browser_open_devtools_window(
    session_id: String,
) -> Result<(), String> {
    let session = crate::browser::global_browser_manager()
        .get(&session_id)
        .await
        .ok_or_else(|| "当前会话暂无活动的浏览器调试实例".to_string())?;
    session.open_devtools_window().await
}

#[tauri::command]
pub fn list_agent_sops() -> Result<Vec<crate::sop_catalog::SopItem>, String> {
    Ok(crate::sop_catalog::get_sop_catalog())
}

// ==================== 浏览器调试日志（Browser Journal） ====================

/// 开启/关闭调试日志（默认关闭；每次启动强制回归关闭）
#[tauri::command]
pub async fn browser_journal_set_enabled(enabled: bool) -> Result<bool, String> {
    Ok(crate::browser::journal::set_enabled(enabled))
}

/// 分页查询调试日志（列表级，仅元数据 + 首行标题）
#[tauri::command]
pub async fn browser_journal_query(
    q: crate::browser::journal::types::JournalQuery,
) -> Result<crate::browser::journal::types::JournalPage, String> {
    tauri::async_runtime::spawn_blocking(move || crate::browser::journal::query(&q))
        .await
        .map_err(|e| format!("查询调试日志失败: {e}"))?
}

/// 读取单条事件完整内容（点击详情时才调用）
#[tauri::command]
pub async fn browser_journal_event(
    id: u64,
) -> Result<crate::browser::journal::types::JournalEvent, String> {
    tauri::async_runtime::spawn_blocking(move || crate::browser::journal::read_event(id))
        .await
        .map_err(|e| format!("读取调试日志详情失败: {e}"))?
}

/// 读取被截断事件的完整原文分片
#[tauri::command]
pub async fn browser_journal_text(id: u64) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || crate::browser::journal::read_text(id))
        .await
        .map_err(|e| format!("读取完整原文失败: {e}"))?
}

/// 清空调试日志（含 texts 分片）
#[tauri::command]
pub async fn browser_journal_clear() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(crate::browser::journal::clear)
        .await
        .map_err(|e| format!("清空调试日志失败: {e}"))?
}

/// 导出调试日志，返回导出文件路径
#[tauri::command]
pub async fn browser_journal_export(target: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = target.map(std::path::PathBuf::from);
        crate::browser::journal::export(p.as_deref())
    })
    .await
    .map_err(|e| format!("导出调试日志失败: {e}"))?
}

/// 调试日志运行状态与统计
#[tauri::command]
pub async fn browser_journal_stats(
) -> Result<crate::browser::journal::types::JournalStats, String> {
    Ok(crate::browser::journal::stats())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 设计器产物收集与分类回归护栏（2026-12-24）。
    ///
    /// 背景：设计器曾出现「目录建好了但面板一直空态」。排查发现两类真实原因：
    ///   1. 扫描根目录与约定不一致（曾短暂支持过 docs/ 回退，导致事实源分散）；
    ///   2. `rel_path` 的基准不统一，前端回传后读取失败。
    ///
    /// 本用例锁住三条不可动摇的约定：
    ///   · 扫描根**只有** `<workspace>/docs/design`，`docs/` 下的文件不得混入；
    ///   · `rel_path` 一律**相对工作区**（`docs/design/...` 前缀）；
    ///   · 分类规则：html→screens、review-*→reports、其余→docs。
    #[test]
    fn test_design_artifacts_scan_and_category() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let design = tmp.join("docs").join("design");
        std::fs::create_dir_all(design.join("screens")).unwrap();
        std::fs::write(design.join("requirements.md"), "# req").unwrap();
        std::fs::write(design.join("screens").join("login.html"), "<html></html>").unwrap();
        std::fs::write(design.join("review-20261224.md"), "# report").unwrap();
        // 干扰项：docs/ 顶层文件绝不能出现在设计器清单里
        std::fs::write(tmp.join("docs").join("unrelated.md"), "# no").unwrap();

        let out = design_list_artifacts(tmp.to_string_lossy().to_string()).unwrap();
        assert_eq!(out["dirExists"], serde_json::json!(true), "docs/design 存在应报 true");
        assert_eq!(out["rootRel"], serde_json::json!("docs/design"));

        let items = out["artifacts"].as_array().unwrap();
        let paths: Vec<&str> = items.iter().map(|a| a["relPath"].as_str().unwrap()).collect();
        assert!(paths.contains(&"docs/design/requirements.md"), "实际: {paths:?}");
        assert!(paths.contains(&"docs/design/screens/login.html"), "实际: {paths:?}");
        assert!(paths.contains(&"docs/design/review-20261224.md"), "实际: {paths:?}");
        assert!(
            !paths.iter().any(|p| p.contains("unrelated.md")),
            "docs/ 顶层文件不得混入设计器清单（唯一标准目录原则）: {paths:?}"
        );

        // relPath 必须相对工作区，带 docs/design 前缀
        assert!(paths.iter().all(|p| p.starts_with("docs/design/")), "实际: {paths:?}");

        // 分类
        let cat_of = |rel: &str| -> String {
            items
                .iter()
                .find(|a| a["relPath"].as_str() == Some(rel))
                .map(|a| a["category"].as_str().unwrap().to_string())
                .unwrap()
        };
        assert_eq!(cat_of("docs/design/requirements.md"), "docs");
        assert_eq!(cat_of("docs/design/screens/login.html"), "screens");
        assert_eq!(cat_of("docs/design/review-20261224.md"), "reports");

        // 目录缺失时必须是「空态」而非报错
        let missing = tmp.join("no_such_ws");
        std::fs::create_dir_all(&missing).unwrap();
        let empty = design_list_artifacts(missing.to_string_lossy().to_string()).unwrap();
        assert_eq!(empty["dirExists"], serde_json::json!(false));
        assert_eq!(empty["artifacts"].as_array().unwrap().len(), 0);
        assert_eq!(empty["diagnostics"]["docsExists"], serde_json::json!(false));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 骨架创建必须幂等且不覆盖用户已有内容。
    ///
    /// 为什么重要：一键创建会在用户已经写了一部分设计后再次被点击，
    /// 若覆盖则直接摧毁用户成果（不可接受）。
    #[test]
    fn test_design_init_skeleton_idempotent() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_skeleton_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // 第一次：应创建全部骨架（5 份文档 + 1 份示例原型 = 6）
        let first = design_init_skeleton(tmp.to_string_lossy().to_string()).unwrap();
        let created = first["created"].as_array().unwrap();
        assert_eq!(created.len(), 6, "实际: {created:?}");
        assert_eq!(first["skipped"].as_array().unwrap().len(), 0);
        // 示例原型必须真的存在：这是「原型优先」定位的最低保障，
        // 否则用户一键创建后仍然看不到任何界面。
        let sample = tmp
            .join("docs")
            .join("design")
            .join("screens")
            .join("example.html");
        assert!(sample.is_file(), "示例原型未生成: {}", sample.display());
        let sample_html = std::fs::read_to_string(&sample).unwrap();
        assert!(
            sample_html.starts_with("<!-- [SCREEN-001]"),
            "示例原型首行必须是 SCREEN 编号注释"
        );

        // 用户改写其中一个文件
        let req = tmp.join("docs").join("design").join("requirements.md");
        std::fs::write(&req, "# 我的真实需求，不能被覆盖").unwrap();

        // 第二次：全部跳过，且用户内容原样保留
        let second = design_init_skeleton(tmp.to_string_lossy().to_string()).unwrap();
        assert_eq!(second["created"].as_array().unwrap().len(), 0);
        assert_eq!(second["skipped"].as_array().unwrap().len(), 6);
        let kept = std::fs::read_to_string(&req).unwrap();
        assert!(kept.contains("不能被覆盖"), "已有内容被覆盖了: {kept}");

        // 创建后清单必须立即可见（这是「建了目录却空态」的直接回归护栏）
        let listed = design_list_artifacts(tmp.to_string_lossy().to_string()).unwrap();
        assert_eq!(listed["dirExists"], serde_json::json!(true));
        let items = listed["artifacts"].as_array().unwrap();
        assert_eq!(items.len(), 6);
        // 示例原型必须被归类为 screens（前端据此在「界面原型」分组下展示 + iframe 渲染）
        let sample_item = items
            .iter()
            .find(|a| a["relPath"].as_str() == Some("docs/design/screens/example.html"))
            .expect("清单里必须有示例原型");
        assert_eq!(sample_item["category"], serde_json::json!("screens"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 设计器窗口是**单窗口**（所有项目共用，项目以窗口内 Tab 区分）。
    ///
    /// 这条不变量曾经是「一项目一窗口」，后按用户要求改回单窗口多 Tab：
    /// 「像浏览器一样只是在同一个弹窗内新增一个 tab 签」。
    /// 若有人又把 label 改成分片，用户就会看到多个设计器窗口 —— 用测试拦住。
    #[test]
    fn test_design_window_label_is_single() {
        // 不论传什么工作区，label 恒为 design_panel
        assert_eq!(design_window_label(""), "design_panel");
        assert_eq!(
            design_window_label(r"F:\WorkSpace\Other\harness_agent"),
            "design_panel"
        );
        assert_eq!(
            design_window_label(r"F:\WorkSpace\Other\mygo_chat_agent"),
            "design_panel",
            "不同项目必须共用同一个窗口（项目靠窗口内 Tab 区分）"
        );
        assert_eq!(
            design_window_label("f:/workspace/other/harness_agent/"),
            design_window_label(r"F:\WorkSpace\Other\harness_agent"),
            "同一项目的不同写法当然也是同一窗口"
        );
    }

    /// 路径归一化：前端切项目 Tab 靠它做去重，避免同一项目开出两个 Tab。
    #[test]
    fn test_normalize_workspace_key() {
        assert_eq!(
            normalize_workspace_key(r"F:\WorkSpace\A"),
            normalize_workspace_key("f:/workspace/a/"),
            "分隔符/大小写/尾斜杠必须归一"
        );
        assert_eq!(
            normalize_workspace_key("  F:\\WorkSpace\\A  "),
            "f:/workspace/a",
            "首尾空白必须去掉"
        );
        assert_ne!(
            normalize_workspace_key(r"F:\WorkSpace\A"),
            normalize_workspace_key(r"F:\WorkSpace\B"),
            "不同项目不能归一成同一个键"
        );
        // 中文路径同样稳定
        assert_eq!(
            normalize_workspace_key(r"F:\项目\我的应用"),
            normalize_workspace_key("f:/项目/我的应用/")
        );
    }

    /// 项目名回显（窗口标题用）：取路径最后一段，兼容正反斜杠与尾斜杠。
    #[test]
    fn test_project_name_of() {
        assert_eq!(project_name_of(r"F:\WorkSpace\Other\harness_agent"), "harness_agent");
        assert_eq!(project_name_of("F:/WorkSpace/Other/harness_agent/"), "harness_agent");
        assert_eq!(project_name_of(r"F:\项目\我的应用"), "我的应用");
        assert_eq!(project_name_of(""), "");
    }

    /// URL 查询编码：路径里的特殊字符必须被转义，否则会破坏 query 结构。
    #[test]
    fn test_urlencode_keeps_path_readable() {
        let enc = urlencode(r"F:\WorkSpace\a b");
        assert!(enc.starts_with("F:"), "盘符冒号应保留: {enc}");
        assert!(enc.contains("%20"), "空格必须编码: {enc}");
        let tricky = urlencode("x&y#z%w");
        assert!(!tricky.contains('&'), "& 必须编码: {tricky}");
        assert!(!tricky.contains('#'), "# 必须编码: {tricky}");
        assert!(tricky.contains("%25"), "% 必须编码: {tricky}");
    }

    /// 内联外部样式表与脚本（正文注释见实现）。
    #[test]
    fn test_design_read_artifact_inlines_external_assets() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_inline_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let screens = tmp.join("docs").join("design").join("screens");
        std::fs::create_dir_all(&screens).unwrap();
        // 共享样式表（真实项目的组织方式：多个界面共用一份 _baseline.css）
        std::fs::write(screens.join("_baseline.css"), ".modal{color:red}").unwrap();
        std::fs::write(screens.join("app.js"), "window.__x=1;").unwrap();
        std::fs::write(
            screens.join("page.html"),
            r#"<!doctype html><html><head><link rel="stylesheet" href="_baseline.css" /></head>
<body><div class="modal">hi</div><script src="app.js"></script></body></html>"#,
        )
        .unwrap();

        let out = design_read_artifact(
            tmp.to_string_lossy().to_string(),
            "docs/design/screens/page.html".to_string(),
        )
        .unwrap();
        let html = out["content"].as_str().unwrap();

        // 样式必须已内联：外链 link 消失，出现 <style> 且含原 CSS 内容
        assert!(
            !html.contains(r#"<link rel="stylesheet""#),
            "外部样式表 link 应被替换掉: {html}"
        );
        assert!(html.contains("<style"), "应生成内联 style: {html}");
        assert!(
            html.contains(".modal{color:red}"),
            "内联的 CSS 内容必须原样保留: {html}"
        );

        // 脚本内联
        assert!(!html.contains("src=\"app.js\""), "外部脚本 src 应被替换: {html}");
        assert!(html.contains("window.__x=1;"), "脚本内容应内联: {html}");

        // 摘要字段告知内联了哪些资源
        let inlined = out["inlined"]["inlined"].as_array().unwrap();
        let names: Vec<&str> = inlined.iter().map(|x| x.as_str().unwrap()).collect();
        assert!(names.contains(&"_baseline.css"), "实际: {names:?}");
        assert!(names.contains(&"app.js"), "实际: {names:?}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 内联不得越出 docs/design：越界引用应被跳过（blocked），而不是被读出来。
    #[test]
    fn test_design_inline_blocks_outside_assets() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_inline_block_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let screens = tmp.join("docs").join("design").join("screens");
        std::fs::create_dir_all(&screens).unwrap();
        // 放在 docs/design 之外（但在工作区内）的敏感文件
        std::fs::write(tmp.join("secret.css"), ".leak{color:red}").unwrap();
        std::fs::write(
            screens.join("page.html"),
            r#"<!doctype html><html><head><link rel="stylesheet" href="../../../secret.css" /></head><body>ok</body></html>"#,
        )
        .unwrap();

        let out = design_read_artifact(
            tmp.to_string_lossy().to_string(),
            "docs/design/screens/page.html".to_string(),
        )
        .unwrap();
        let html = out["content"].as_str().unwrap();

        // 关键：越界 CSS **不得**被内联进页面（内容绝不能泄漏）
        assert!(
            !html.contains(".leak{color:red}"),
            "越界样式表内容绝不能进入页面: {html}"
        );
        let blocked = out["inlined"]["blocked"].as_array().unwrap();
        assert!(
            blocked.iter().any(|x| x.as_str().unwrap_or("").contains("secret.css")),
            "越界引用应记录在 blocked"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// screenId 提取：原型内导航靠它把「跳到 SCREEN-003」映射回具体文件。
    ///
    /// 这个能力一旦坏掉，用户点原型里的菜单就毫无反应 —— 且没有任何报错，
    /// 属于「静默失效」，必须用测试锁住。
    #[test]
    fn test_read_screen_id_variants() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_screenid_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // 1) 标准写法
        let p1 = tmp.join("a.html");
        std::fs::write(&p1, "<!-- [SCREEN-003] 网络代理 -->\n<!doctype html>").unwrap();
        assert_eq!(read_screen_id(&p1).as_deref(), Some("SCREEN-003"));

        // 2) 一位数字归一化为三位（否则前端字符串比对会漏）
        let p2 = tmp.join("b.html");
        std::fs::write(&p2, "<!-- [SCREEN-8] 诊断 -->").unwrap();
        assert_eq!(read_screen_id(&p2).as_deref(), Some("SCREEN-008"));

        // 3) 小写 / 下划线写法也要认
        let p3 = tmp.join("c.html");
        std::fs::write(&p3, "<!-- [screen_012] 主题 -->").unwrap();
        assert_eq!(read_screen_id(&p3).as_deref(), Some("SCREEN-012"));

        // 4) 没有编号 → None（导航退化为按文件名匹配，不崩）
        let p4 = tmp.join("d.html");
        std::fs::write(&p4, "<!doctype html><html><body>无编号</body></html>").unwrap();
        assert_eq!(read_screen_id(&p4), None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 清单里 HTML 产物必须携带 screenId，非 HTML 不应有（省一次无谓读盘）。
    #[test]
    fn test_design_list_attaches_screen_id_only_for_html() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_screenid_list_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let screens = tmp.join("docs").join("design").join("screens");
        std::fs::create_dir_all(&screens).unwrap();
        std::fs::write(
            screens.join("settings-shell.html"),
            "<!-- [SCREEN-001] 设置弹窗外壳 -->\n<!doctype html><html></html>",
        )
        .unwrap();
        std::fs::write(
            tmp.join("docs").join("design").join("api.md"),
            "# 接口\n",
        )
        .unwrap();

        let out = design_list_artifacts(tmp.to_string_lossy().to_string()).unwrap();
        let items = out["artifacts"].as_array().unwrap();

        let html_item = items
            .iter()
            .find(|a| a["relPath"].as_str() == Some("docs/design/screens/settings-shell.html"))
            .expect("HTML 产物必须存在");
        assert_eq!(html_item["screenId"], serde_json::json!("SCREEN-001"));

        let md_item = items
            .iter()
            .find(|a| a["relPath"].as_str() == Some("docs/design/api.md"))
            .expect("md 产物必须存在");
        assert!(
            md_item["screenId"].is_null(),
            "非 HTML 不该有 screenId: {:?}",
            md_item["screenId"]
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 读取必须拒绝越过 docs/design 的路径穿越。
    #[test]
    fn test_design_read_artifact_blocks_traversal() {
        let tmp = std::env::temp_dir().join(format!(
            "harness_design_traversal_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let design = tmp.join("docs").join("design");
        std::fs::create_dir_all(&design).unwrap();
        std::fs::write(design.join("api.md"), "# api").unwrap();
        // 工作区外/设计目录外的敏感文件
        std::fs::write(tmp.join("secret.txt"), "TOPSECRET").unwrap();

        // 合法读取
        let ok = design_read_artifact(
            tmp.to_string_lossy().to_string(),
            "docs/design/api.md".to_string(),
        )
        .unwrap();
        assert_eq!(ok["content"], serde_json::json!("# api"));

        // 穿越读取必须失败
        let bad = design_read_artifact(
            tmp.to_string_lossy().to_string(),
            "docs/design/../../secret.txt".to_string(),
        );
        assert!(bad.is_err(), "路径穿越必须被拒绝");
        assert!(
            bad.unwrap_err().contains("非法路径"),
            "错误信息应明确说明非法路径"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 面板入口的耦合点回归护栏（2026-12-18）
    ///
    /// 背景：`desktop_screenshot` Tauri command 内部直接复用工具面函数
    /// `crate::desktop::desktop_screenshot`。工具面为治 token 已**不再返回 `data_url`**，
    /// 若面板入口仍读 `data["data_url"]`，预览会**静默白屏**（拿到 Null 但不报错）。
    ///
    /// 本用例锁住「面板从 `image.saved_path` 自行编码」这条通路：
    /// | 输入 image_meta          | 期望输出 |
    /// |---|---|
    /// | 无 saved_path             | Null（前端走"未返回图片"提示分支） |
    /// | saved_path 指向不存在的文件 | Null（不 panic、不返回假路径） |
    /// | saved_path 指向真实 PNG    | `data:image/png;base64,...` |
    #[test]
    fn test_panel_data_url_from_saved_path() {
        // 1) 缺 saved_path → Null
        let empty = serde_json::json!({});
        assert!(
            panel_data_url_from_saved_path(&empty).is_null(),
            "无 saved_path 时必须返回 Null（让前端走提示分支，而不是白屏不报错）"
        );

        // 2) 文件不存在 → Null（绝不能 panic）
        let missing = serde_json::json!({ "saved_path": "D:/non_existent_shot_xyz_123.png" });
        assert!(
            panel_data_url_from_saved_path(&missing).is_null(),
            "文件读不到时必须返回 Null，不得 panic"
        );

        // 3) 真实 PNG → data URL
        let dir = std::env::temp_dir().join(format!(
            "harness_panel_url_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("shot.png");
        // 最小合法 PNG 魔数（detect_image_mime_and_ext 依据魔数识别，无需完整图）
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        let meta = serde_json::json!({
            "saved_path": png_path.to_string_lossy().replace('\\', "/")
        });
        let url = panel_data_url_from_saved_path(&meta);
        let s = url.as_str().unwrap_or_default();
        assert!(
            s.starts_with("data:image/png;base64,"),
            "真实 PNG 必须编码成 data URL，实际得到: {s}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_read_file_base64_logic() {
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_read_base64.png");
        let sample_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        tokio::fs::write(&test_file, sample_bytes).await.unwrap();

        let path_str = test_file.to_string_lossy().to_string();

        // 1. 原生路径读取
        let res = read_file_base64_inner(None, &path_str).await.unwrap();
        assert!(res.starts_with("data:image/png;base64,"));

        // 2. 带 file:/// 前缀读取
        let file_url = format!("file:///{}", path_str.replace('\\', "/"));
        let res2 = read_file_base64_inner(None, &file_url).await.unwrap();
        assert_eq!(res, res2);

        // 3. 不存在的文件测试
        let bad = read_file_base64_inner(None, "D:/non_existent_file_xyz_123.png").await;
        assert!(bad.is_err());

        // 4. 真实混合分隔符路径测试（若存在）
        let real_path = "D:\\WorkSpace\\IDEA\\yx-medical-manager\\generated_images/tech_dark_background.png";
        if std::path::Path::new(real_path).exists() {
            let res_real = read_file_base64_inner(None, real_path).await.unwrap();
            assert!(res_real.starts_with("data:image/png;base64,"));
        }

        let _ = tokio::fs::remove_file(test_file).await;
    }

    #[test]
    fn test_get_file_outline_and_revert_hunk() {
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join(format!("test_hunk_revert_{}.rs", uuid::Uuid::new_v4()));
        let initial_code = "pub struct Account {\n    pub id: String,\n}\n\nimpl Account {\n    pub fn new() -> Self {\n        Self { id: \"1\".into() }\n    }\n}\n";
        std::fs::write(&test_file, initial_code).unwrap();
        let path_str = test_file.to_string_lossy().to_string();

        // 1. 测试大纲提取
        let outline = get_file_outline(path_str.clone()).unwrap();
        assert!(outline.iter().any(|item| item.symbol.contains("struct Account")));
        assert!(outline.iter().any(|item| item.symbol.contains("impl Account")));
        assert!(outline.iter().any(|item| item.symbol.contains("fn new")));

        // 2. 修改代码模拟局部变动
        let modified_code = "pub struct Account {\n    pub id: String,\n}\n\nimpl Account {\n    pub fn new() -> Self {\n        Self { id: \"2_modified\".into() }\n    }\n}\n";
        std::fs::write(&test_file, modified_code).unwrap();

        // 3. 计算 diff 并获取 hunk
        let diff = get_file_diff(path_str.clone(), Some(initial_code.into()), Some(modified_code.into()), None).unwrap();
        assert_eq!(diff.hunks.len(), 1);

        // 4. 执行撤销 revert_file_hunk
        let res = revert_file_hunk(path_str.clone(), diff.hunks[0].clone());
        assert!(res.is_ok());

        // 5. 验证文件恢复回 initial_code
        let reverted_code = std::fs::read_to_string(&test_file).unwrap();
        assert!(reverted_code.contains("id: \"1\".into()"));
        assert!(!reverted_code.contains("id: \"2_modified\".into()"));

        let _ = std::fs::remove_file(test_file);
    }

    /// `panel_snapshot_payload` 必须把工具面 snake_case 信封拍平成面板 camelCase 载荷，
    /// 且**保留 items 数组**（前端 `desktopSnapshot()` 能否拿到元素列表全看这一步）。
    #[test]
    fn test_panel_snapshot_payload_flattens_and_camelizes() {
        // 用 raw JSON 字面量构造信封：嵌套层数较多，`json!` 宏会撞到 serde 的递归上限
        let raw = r#"{
            "ok": true,
            "tool": "desktop_snapshot",
            "data": {
                "window_title": "记事本",
                "window_count": 1,
                "root_hwnd": 131072,
                "inject_target": { "kind": "child", "hwnd": 131074, "class": "Edit", "area": 100, "note": "n" },
                "framework_hint": "win32",
                "capture_channel": "printwindow",
                "a11y_force_enabled": false,
                "uia_elements_count": 1,
                "uia_names_usable": true,
                "coordinate_only": false,
                "uia_elements": {
                    "implemented": true,
                    "count": 1,
                    "descendant_count": 2,
                    "named_count": 1,
                    "raw_element_count": 5,
                    "include_title_bar": false,
                    "max_elements": 80,
                    "a11y_forced": false,
                    "a11y_force_enabled": false,
                    "uia_available": true,
                    "uia_names_usable": true,
                    "snapshot_ttl_ms": 30000,
                    "warnings": [],
                    "items": [{
                        "label": 1,
                        "name": "确定",
                        "control_type": "Button",
                        "role": "button",
                        "automation_id": "btnOk",
                        "class_name": "Button",
                        "bounds": { "left": 0, "top": 0, "right": 10, "bottom": 10 },
                        "frame_bounds": { "left": 1, "top": 1, "right": 9, "bottom": 9 },
                        "center": { "x": 5, "y": 5 },
                        "enabled": true,
                        "offscreen": false,
                        "is_invokable": true,
                        "is_keyboard_focusable": true,
                        "depth": 3,
                        "in_title_bar": false
                    }]
                }
            }
        }"#;
        let envelope: serde_json::Value = serde_json::from_str(raw).expect("测试信封必须是合法 JSON");

        let out = panel_snapshot_payload(envelope, Some("s-1".to_string()));
        assert_eq!(out["ok"], serde_json::json!(true));
        assert_eq!(out["sessionKey"], serde_json::json!("s-1"));
        assert_eq!(out["windowTitle"], serde_json::json!("记事本"));
        assert_eq!(out["rootHwnd"], serde_json::json!(131072));
        assert_eq!(out["injectTarget"]["kind"], serde_json::json!("child"));
        assert_eq!(out["uiaElements"]["descendantCount"], serde_json::json!(2));
        let items = out["uiaElements"]["items"].as_array().expect("items 必须是数组");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["controlType"], serde_json::json!("Button"));
        assert_eq!(items[0]["automationId"], serde_json::json!("btnOk"));
        assert_eq!(items[0]["frameBounds"]["left"], serde_json::json!(1));
        assert_eq!(items[0]["inTitleBar"], serde_json::json!(false));
        // snake_case 键不得泄漏到面板层
        assert!(items[0].get("control_type").is_none());
    }

    /// 失败信封（工具面 `err_json`）也必须产出同形载荷：`uiaElements` 为 null（≠空数组），
    /// 面板据此显示「暂无数据」而不是「0 个元素」。
    #[test]
    fn test_panel_snapshot_payload_failure_keeps_null_block() {
        let envelope = serde_json::json!({
            "ok": false,
            "tool": "desktop_snapshot",
            "error": "会话 s-x 不存在或已结束",
        });
        let out = panel_snapshot_payload(envelope, Some("s-x".to_string()));
        assert_eq!(out["ok"], serde_json::json!(false));
        assert!(out["uiaElements"].is_null());
        assert_eq!(out["injectTarget"], serde_json::Value::Null);
    }
}






