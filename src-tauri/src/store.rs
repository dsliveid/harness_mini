use crate::models::*;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;

pub mod blob;
pub mod core;
pub mod logs;

pub fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;
         PRAGMA auto_vacuum = INCREMENTAL;",
    )
    .map_err(|e| e.to_string())?;
    // 老库修复（实测结论 5/6）：auto_vacuum=NONE 的老库必须 VACUUM 一次才能切换为
    // INCREMENTAL。仅首次启动发生一次（之后模式已持久化），代价约 39MB/933ms。
    match core::ensure_auto_vacuum_effective(&conn) {
        Ok(true) => eprintln!("[Core] 老库 auto_vacuum 修复完成（VACUUM 一次，空间回收模式已生效）"),
        Ok(false) => {}
        Err(e) => eprintln!("[Core] auto_vacuum 修复失败（不影响启动）: {e}"),
    }
    init_schema(&conn)?;
    // 仅在无活跃后台守护进程时才执行遗留状态清理，避免误杀正在运行的 Agent
    let is_daemon_alive = path.parent().and_then(|dir| {
        let p = dir.join("daemon.json");
        let s = std::fs::read_to_string(p).ok()?;
        let info: serde_json::Value = serde_json::from_str(&s).ok()?;
        let port = info.get("port")?.as_u64()? as u16;
        let stream = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_millis(200),
        );
        Some(stream.is_ok())
    }).unwrap_or(false);

    if !is_daemon_alive {
        let _ = cleanup_orphaned_running_states(&conn);
    }
    Ok(conn)
}

/// 初始化表结构（可在内存库上复用，供测试）
pub fn init_schema(conn: &Connection) -> Result<(), String> {
    init(conn)
}

fn init(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode=WAL;
        PRAGMA foreign_keys=ON;

        CREATE TABLE IF NOT EXISTS settings (
          key TEXT PRIMARY KEY,
          value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS projects (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          path TEXT,
          pinned INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL,
          constraints TEXT NOT NULL DEFAULT '',
          sop_verify_cmd TEXT,
          sop_enabled INTEGER NOT NULL DEFAULT 1,
          plan_mode TEXT NOT NULL DEFAULT 'standard'
        );

        CREATE TABLE IF NOT EXISTS project_links (
          id TEXT PRIMARY KEY,
          project_id TEXT NOT NULL,
          path TEXT NOT NULL,
          description TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_project_links_project ON project_links(project_id);

        CREATE TABLE IF NOT EXISTS sessions (
          id TEXT PRIMARY KEY,
          title TEXT NOT NULL,
          workspace_path TEXT NOT NULL,
          access_mode TEXT,
          project_id TEXT,
          status TEXT NOT NULL DEFAULT 'active',
          last_message_at TEXT,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS messages (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          run_id TEXT,
          seq INTEGER NOT NULL,
          role TEXT NOT NULL,
          content TEXT,
          reasoning TEXT,
          tool_calls_json TEXT,
          tool_call_id TEXT,
          queued INTEGER NOT NULL DEFAULT 0,
          usage_json TEXT,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, seq);

        CREATE TABLE IF NOT EXISTS session_rules_t (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          kind TEXT NOT NULL,
          pattern TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_session_rules_session ON session_rules_t(session_id);

        CREATE TABLE IF NOT EXISTS tool_events (
          id TEXT PRIMARY KEY,
          message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
          tool_name TEXT NOT NULL,
          tool_call_id TEXT,
          params_json TEXT NOT NULL,
          result_text TEXT,
          status TEXT NOT NULL,
          approval_scope TEXT,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_tool_events_message ON tool_events(message_id);

        CREATE TABLE IF NOT EXISTS runs (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL,
          trigger_type TEXT NOT NULL DEFAULT 'manual',
          status TEXT NOT NULL,
          started_at TEXT NOT NULL,
          ended_at TEXT
        );

        -- 权威单一事实源约束：runs 状态变更时自动对齐 sessions.last_run_status，消灭应用层漏改/误改
        -- 三库分离（步骤12）：runs 表随会话迁入 session.db 后，跨库触发器已失效，
        -- last_run_status 改由应用层在 run 状态变更的同一操作内回写（agent.rs / set_session_last_run_status）。
        -- 老库中已存在的触发器在此一次性摘除，避免与 app 层双写。
        DROP TRIGGER IF EXISTS trg_runs_status_sync_insert;
        DROP TRIGGER IF EXISTS trg_runs_status_sync_update;

        CREATE TABLE IF NOT EXISTS session_kv (
          session_id TEXT NOT NULL,
          key TEXT NOT NULL,
          value TEXT NOT NULL,
          PRIMARY KEY (session_id, key)
        );

        -- 运行诊断证据链（可诊断性基础设施，2026-12-23）
        --
        -- ## 为什么需要这张表
        -- 排查「长任务莫名中断 / 思考消失」时，决定性信息（run 结束原因、守护进程注入脉冲时
        -- 四条守卫各取什么值、流式重试有没有清空 reasoning）**全部只存在于内存里，一过就没**：
        --   · runs 表只有 done/failed，区分不了 delivered / 截断 / 空回复 / 传输超时；
        --   · session_kv.termination_cause 是单键覆盖写，只留最后一次，历史全丢；
        --   · 脉冲注入决策完全无痕 —— 这正是用户感受「莫名」的根源。
        -- 本表把这些决策点结构化落库，使问题可 SQL 复盘、可跨会话对比、可自动归因。
        --
        -- ## 纪律
        -- 纯旁路：所有写入必须 `let _ =` 吞错，诊断失败绝不能影响主流程。
        CREATE TABLE IF NOT EXISTS run_diagnostics (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id TEXT NOT NULL,
          run_id TEXT,
          kind TEXT NOT NULL,
          severity TEXT NOT NULL DEFAULT 'info',
          detail TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_run_diag_session ON run_diagnostics(session_id, id DESC);
        CREATE INDEX IF NOT EXISTS idx_run_diag_kind ON run_diagnostics(kind, severity);

        CREATE TABLE IF NOT EXISTS secrets (
          id TEXT PRIMARY KEY,
          enc TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS agent_growths (
          id TEXT PRIMARY KEY,
          project_id TEXT,
          session_id TEXT,
          message_id TEXT,
          run_id TEXT,
          trigger_type TEXT NOT NULL,
          trigger_context TEXT NOT NULL,
          reflection_thought TEXT NOT NULL,
          category TEXT NOT NULL,
          title TEXT NOT NULL,
          rule_content TEXT NOT NULL,
          status TEXT NOT NULL DEFAULT 'proposed',
          applied_count INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_growths_project ON agent_growths(project_id, status);
        CREATE INDEX IF NOT EXISTS idx_growths_session ON agent_growths(session_id);

        CREATE TABLE IF NOT EXISTS session_compactions (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          start_seq INTEGER NOT NULL,
          end_seq INTEGER NOT NULL,
          summary_markdown TEXT NOT NULL,
          tokens_before INTEGER NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_session_compactions_session ON session_compactions(session_id);

        CREATE TABLE IF NOT EXISTS long_tasks (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          workspace_path TEXT NOT NULL,
          goal TEXT NOT NULL,
          status TEXT NOT NULL,
          current_subtask_index INTEGER NOT NULL DEFAULT 0,
          subtasks_json TEXT NOT NULL DEFAULT '[]',
          max_budget_tokens INTEGER,
          total_tokens_used INTEGER NOT NULL DEFAULT 0,
          current_step INTEGER NOT NULL DEFAULT 0,
          max_steps INTEGER NOT NULL DEFAULT 50,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_long_tasks_session ON long_tasks(session_id, status);

        CREATE TABLE IF NOT EXISTS task_checkpoints (
          id TEXT PRIMARY KEY,
          task_id TEXT NOT NULL REFERENCES long_tasks(id) ON DELETE CASCADE,
          step_number INTEGER NOT NULL,
          subtask_id TEXT,
          status TEXT NOT NULL,
          summary TEXT NOT NULL,
          working_memory TEXT NOT NULL,
          git_commit_hash TEXT,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_task_checkpoints_task ON task_checkpoints(task_id, step_number);

        CREATE TABLE IF NOT EXISTS tool_file_snapshots (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
          tool_event_id TEXT NOT NULL REFERENCES tool_events(id) ON DELETE CASCADE,
          file_path TEXT NOT NULL,
          before_hash TEXT,
          after_hash TEXT NOT NULL,
          is_new_file INTEGER NOT NULL DEFAULT 0,
          reverted_at TEXT,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_snapshots_event ON tool_file_snapshots(tool_event_id);
        CREATE INDEX IF NOT EXISTS idx_snapshots_message ON tool_file_snapshots(message_id);
        CREATE INDEX IF NOT EXISTS idx_snapshots_session ON tool_file_snapshots(session_id, created_at);

        CREATE TABLE IF NOT EXISTS mcp_servers (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL UNIQUE,
          command TEXT NOT NULL,
          args TEXT NOT NULL,
          env TEXT NOT NULL,
          enabled INTEGER NOT NULL DEFAULT 1,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS llm_requests (
          id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          message_id TEXT NOT NULL,
          run_id TEXT,
          model TEXT NOT NULL,
          endpoint TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_llm_requests_msg ON llm_requests(message_id);
        CREATE INDEX IF NOT EXISTS idx_llm_requests_session ON llm_requests(session_id);

        CREATE TABLE IF NOT EXISTS daily_token_stats (
          date TEXT NOT NULL,
          session_id TEXT NOT NULL,
          project_id TEXT,
          prompt_tokens INTEGER NOT NULL DEFAULT 0,
          completion_tokens INTEGER NOT NULL DEFAULT 0,
          total_tokens INTEGER NOT NULL DEFAULT 0,
          cached_tokens INTEGER NOT NULL DEFAULT 0,
          message_count INTEGER NOT NULL DEFAULT 0,
          PRIMARY KEY (date, session_id)
        );
        CREATE INDEX IF NOT EXISTS idx_daily_tokens_date ON daily_token_stats(date);
        CREATE INDEX IF NOT EXISTS idx_daily_tokens_project ON daily_token_stats(project_id);
        "#,
    )
    .map_err(|e| e.to_string())?;
    // 旧库迁移：会话访问模式回填为具体值。访问模式已改为纯会话级（无“跟随全局”
    // 状态），遗留的 NULL 用当前全局默认值填充，未设置过则用 confirm。
    // 回填后运行时代码不再遇到 NULL；此语句在无 NULL 时不影响任何行。
    let global_mode: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![SETTINGS_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<SettingsData>(&s).ok())
        .map(|s| s.global_access_mode)
        .unwrap_or_else(|| "confirm".into());
    conn.execute(
        "UPDATE sessions SET access_mode = ?1 WHERE access_mode IS NULL",
        params![normalize_access_mode(&global_mode)],
    )
    .map_err(|e| e.to_string())?;
    // 审批规则已改为会话级（session_rules_t）：旧的全局限用规则表整体丢弃
    // （规则不再跨对话生效，保留后又无法归属到具体对话，因此不迁移）
    conn.execute("DROP TABLE IF EXISTS approval_rules_t", [])
        .map_err(|e| e.to_string())?;
    // 旧库迁移：projects 补 path / pinned / constraints 列（新建库的 CREATE TABLE 已含该列时跳过）
    ensure_column(conn, "projects", "path", "path TEXT")?;
    ensure_column(conn, "projects", "pinned", "pinned INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "projects", "constraints", "constraints TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "projects", "sop_verify_cmd", "sop_verify_cmd TEXT")?;
    ensure_column(conn, "projects", "sop_enabled", "sop_enabled INTEGER NOT NULL DEFAULT 1")?;
    ensure_column(conn, "projects", "plan_mode", "plan_mode TEXT NOT NULL DEFAULT 'standard'")?;
    // 临时空间对话字段
    ensure_column(conn, "sessions", "is_temp", "is_temp INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "sessions", "temp_code", "temp_code TEXT")?;
    ensure_column(conn, "sessions", "temp_root", "temp_root TEXT")?;
    ensure_column(conn, "sessions", "source_workspace", "source_workspace TEXT")?;
    ensure_column(conn, "sessions", "merged_seq", "merged_seq INTEGER")?;
    ensure_column(conn, "sessions", "merged_pending", "merged_pending INTEGER NOT NULL DEFAULT 0")?;
    // 旧库迁移：messages 补 reasoning 列（模型思考过程）
    ensure_column(conn, "messages", "reasoning", "reasoning TEXT")?;
    // 不可变前缀缓存：消息尾部运行时环境附注字段（存储生成时刻的计划与运行时状态，避免污染 System Prompt）
    ensure_column(conn, "messages", "runtime_anchor", "runtime_anchor TEXT")?;
    // Token 消耗与耗时统计字段
    ensure_column(conn, "messages", "prompt_tokens", "prompt_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "completion_tokens", "completion_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "total_tokens", "total_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "cached_tokens", "cached_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "is_estimated", "is_estimated INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "duration_ms", "duration_ms INTEGER DEFAULT 0")?;
    ensure_column(conn, "messages", "turn_duration_ms", "turn_duration_ms INTEGER DEFAULT 0")?;
    ensure_column(conn, "runs", "trigger_message_id", "trigger_message_id TEXT")?;
    ensure_column(conn, "runs", "duration_ms", "duration_ms INTEGER DEFAULT 0")?;
    ensure_column(conn, "runs", "total_tokens", "total_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "runs", "prompt_tokens", "prompt_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "runs", "completion_tokens", "completion_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "runs", "cached_tokens", "cached_tokens INTEGER DEFAULT 0")?;
    // 子 Agent 会话关联与角色任务字段
    ensure_column(conn, "sessions", "parent_session_id", "parent_session_id TEXT")?;
    ensure_column(conn, "sessions", "session_type", "session_type TEXT NOT NULL DEFAULT 'main'")?;
    ensure_column(conn, "sessions", "subagent_role", "subagent_role TEXT")?;
    ensure_column(conn, "sessions", "subagent_task", "subagent_task TEXT")?;
    ensure_column(conn, "sessions", "context_token_limit", "context_token_limit INTEGER")?;
    ensure_column(conn, "sessions", "last_reported_msg_id", "last_reported_msg_id TEXT")?;
    ensure_column(conn, "sessions", "auto_report", "auto_report INTEGER DEFAULT 1")?;
    ensure_column(conn, "sessions", "trigger_tool_event_id", "trigger_tool_event_id TEXT")?;
    ensure_column(conn, "sessions", "provider_id", "provider_id TEXT")?;
    ensure_column(conn, "sessions", "model_id", "model_id TEXT")?;
    ensure_column(conn, "sessions", "dispatch_rule", "dispatch_rule TEXT")?;
    ensure_column(conn, "sessions", "image_provider_id", "image_provider_id TEXT")?;
    ensure_column(conn, "sessions", "image_model_id", "image_model_id TEXT")?;
    ensure_column(conn, "sessions", "vision_provider_id", "vision_provider_id TEXT")?;
    ensure_column(conn, "sessions", "vision_model_id", "vision_model_id TEXT")?;
    ensure_column(conn, "sessions", "decision_provider_id", "decision_provider_id TEXT")?;
    ensure_column(conn, "sessions", "decision_model_id", "decision_model_id TEXT")?;
    ensure_column(conn, "sessions", "forked_from_session_id", "forked_from_session_id TEXT")?;
    ensure_column(conn, "sessions", "forked_from_message_id", "forked_from_message_id TEXT")?;
    ensure_column(conn, "sessions", "reasoning_effort", "reasoning_effort TEXT")?;
    ensure_column(conn, "sessions", "max_steps", "max_steps INTEGER")?;
    ensure_column(conn, "messages", "attachments_json", "attachments_json TEXT")?;
    ensure_column(conn, "tool_events", "subprocess_id", "subprocess_id TEXT")?;
    ensure_column(conn, "messages", "reverted_at", "reverted_at TEXT")?;
    ensure_column(conn, "tool_file_snapshots", "reverted_at", "reverted_at TEXT")?;
    // 持久化 session 级别 Token 累计与最新运行状态
    ensure_column(conn, "sessions", "total_tokens", "total_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "sessions", "prompt_tokens", "prompt_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "sessions", "completion_tokens", "completion_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "sessions", "cached_tokens", "cached_tokens INTEGER DEFAULT 0")?;
    ensure_column(conn, "sessions", "last_run_status", "last_run_status TEXT")?;
    // 未读标记（单值三态）：NULL = 无未读；'completed' = 正常完成待查看；'aborted' = 中断待查看。
    // 用单列而非「布尔 + 原因」两列：状态机更简洁，且写 'aborted' 天然覆盖 'completed'（黄点优先）。
    ensure_column(conn, "sessions", "unread_kind", "unread_kind TEXT")?;
    ensure_column(conn, "daily_token_stats", "message_count", "message_count INTEGER NOT NULL DEFAULT 0")?;

    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_sessions_trigger_tool ON sessions(trigger_tool_event_id)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_sessions_forked_from ON sessions(forked_from_session_id)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_tool_events_subprocess ON tool_events(subprocess_id)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_sessions_status_parent ON sessions(status, parent_session_id)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id, started_at DESC, id DESC)", []);
    let _ = backfill_message_tokens(conn);
    let _ = backfill_session_tokens_and_last_runs(conn);
    // 三库分离（阶段2）：sessions 分库元数据列 + 首屏覆盖索引（幂等）
    core::ensure_core_evolution(conn)?;
    Ok(())
}

/// 若表中不存在指定列则补齐（用于旧库升级）
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({})", table))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let name: String = row.get(1).map_err(|e| e.to_string())?;
        if name == column {
            return Ok(());
        }
    }
    drop(rows);
    drop(stmt);
    conn.execute(&format!("ALTER TABLE {} ADD COLUMN {}", table, decl), [])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 兼容回填：解析既有消息中的 usage_json 并填入结构化 token / duration / cached 列
fn backfill_message_tokens(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, usage_json, cached_tokens FROM messages \
             WHERE usage_json IS NOT NULL \
               AND usage_json != ''",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String, Option<i64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    for (id, uj, existing_cached) in rows {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&uj) {
            let pt = v
                .get("promptTokens")
                .or_else(|| v.get("prompt_tokens"))
                .or_else(|| v.get("inputEst"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let ct = v
                .get("completionTokens")
                .or_else(|| v.get("completion_tokens"))
                .or_else(|| v.get("outputEst"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let tt = v
                .get("totalTokens")
                .or_else(|| v.get("total_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(pt + ct);
            let cached = v
                .get("cachedTokens")
                .or_else(|| v.get("cached_tokens"))
                .or_else(|| v.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")))
                .or_else(|| v.get("prompt_cache_hit_tokens"))
                .or_else(|| v.get("cache_read_input_tokens"))
                .or_else(|| {
                    v.get("rawUsage").and_then(|u| {
                        u.get("prompt_tokens_details")
                            .and_then(|d| d.get("cached_tokens"))
                            .or_else(|| u.get("prompt_cache_hit_tokens"))
                            .or_else(|| u.get("cache_read_input_tokens"))
                    })
                })
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let dur = v
                .get("durationMs")
                .or_else(|| v.get("duration_ms"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let is_est = v
                .get("isEstimated")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);

            if existing_cached.unwrap_or(0) == 0 && cached > 0 {
                let _ = conn.execute(
                    "UPDATE messages SET cached_tokens = ?2, is_estimated = ?3 WHERE id = ?1",
                    params![id, cached as i64, is_est as i64],
                );
            }
            if tt > 0 || dur > 0 {
                let _ = conn.execute(
                    "UPDATE messages SET prompt_tokens = CASE WHEN prompt_tokens > 0 THEN prompt_tokens ELSE ?2 END, \
                                        completion_tokens = CASE WHEN completion_tokens > 0 THEN completion_tokens ELSE ?3 END, \
                                        total_tokens = CASE WHEN total_tokens > 0 THEN total_tokens ELSE ?4 END, \
                                        duration_ms = CASE WHEN duration_ms > 0 THEN duration_ms ELSE ?5 END \
                     WHERE id = ?1",
                    params![id, pt as i64, ct as i64, tt as i64, dur as i64],
                );
            }
        }
    }
    Ok(())
}

/// 兼容旧库：回填 sessions 表的 token 统计与 last_run_status（仅首次迁移执行）
fn backfill_session_tokens_and_last_runs(conn: &Connection) -> Result<(), String> {
    let migrated: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'migration_session_tokens_v1'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    if migrated.is_some() {
        return Ok(());
    }

    // 1. 先计算每个会话自身的 tokens
    let _ = conn.execute(
        "UPDATE sessions SET             total_tokens = COALESCE((SELECT SUM(m.total_tokens) FROM messages m WHERE m.session_id = sessions.id), 0),             prompt_tokens = COALESCE((SELECT SUM(m.prompt_tokens) FROM messages m WHERE m.session_id = sessions.id), 0),             completion_tokens = COALESCE((SELECT SUM(m.completion_tokens) FROM messages m WHERE m.session_id = sessions.id), 0),             cached_tokens = COALESCE((SELECT SUM(m.cached_tokens) FROM messages m WHERE m.session_id = sessions.id), 0)",
        [],
    );

    // 2. 将子任务（subprocess、subagent、collaborator）的 token 向上累加到父会话
    let _ = conn.execute(
        "UPDATE sessions          SET             total_tokens = total_tokens + COALESCE((                 SELECT SUM(child.total_tokens) FROM sessions child WHERE child.parent_session_id = sessions.id             ), 0),             prompt_tokens = prompt_tokens + COALESCE((                 SELECT SUM(child.prompt_tokens) FROM sessions child WHERE child.parent_session_id = sessions.id             ), 0),             completion_tokens = completion_tokens + COALESCE((                 SELECT SUM(child.completion_tokens) FROM sessions child WHERE child.parent_session_id = sessions.id             ), 0),             cached_tokens = cached_tokens + COALESCE((                 SELECT SUM(child.cached_tokens) FROM sessions child WHERE child.parent_session_id = sessions.id             ), 0)          WHERE id IN (SELECT DISTINCT parent_session_id FROM sessions WHERE parent_session_id IS NOT NULL AND parent_session_id != '')",
        [],
    );

    // 3. 回填 last_run_status
    let _ = conn.execute(
        "UPDATE sessions SET last_run_status = (             SELECT status FROM runs WHERE runs.session_id = sessions.id ORDER BY started_at DESC, id DESC LIMIT 1         ) WHERE last_run_status IS NULL",
        [],
    );

    let _ = conn.execute(
        "INSERT OR REPLACE INTO settings(key, value) VALUES('migration_session_tokens_v1', 'done')",
        [],
    );

    Ok(())
}

/// 增量累加会话 Token 统计，若为子任务则递归累加至父会话
pub fn increment_session_tokens(
    conn: &Connection,
    session_id: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_tokens: u64,
) -> Result<(), String> {
    if prompt_tokens == 0 && completion_tokens == 0 && total_tokens == 0 && cached_tokens == 0 {
        return Ok(());
    }

    conn.execute(
        "UPDATE sessions SET             prompt_tokens = COALESCE(prompt_tokens, 0) + ?2,             completion_tokens = COALESCE(completion_tokens, 0) + ?3,             total_tokens = COALESCE(total_tokens, 0) + ?4,             cached_tokens = COALESCE(cached_tokens, 0) + ?5          WHERE id = ?1",
        params![
            session_id,
            prompt_tokens as i64,
            completion_tokens as i64,
            total_tokens as i64,
            cached_tokens as i64
        ],
    )
    .map_err(|e| e.to_string())?;

    let now_s = now();
    let today = if now_s.len() >= 10 { &now_s[0..10] } else { "" };
    let proj_id: Option<String> = conn
        .query_row("SELECT project_id FROM sessions WHERE id = ?1", params![session_id], |r| r.get(0))
        .optional()
        .unwrap_or(None)
        .flatten();
    let _ = conn.execute(
        "INSERT INTO daily_token_stats (date, session_id, project_id, prompt_tokens, completion_tokens, total_tokens, cached_tokens, message_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)
         ON CONFLICT(date, session_id) DO UPDATE SET
           prompt_tokens = prompt_tokens + excluded.prompt_tokens,
           completion_tokens = completion_tokens + excluded.completion_tokens,
           total_tokens = total_tokens + excluded.total_tokens,
           cached_tokens = cached_tokens + excluded.cached_tokens,
           message_count = message_count + 1",
        params![
            today,
            session_id,
            proj_id,
            prompt_tokens as i64,
            completion_tokens as i64,
            total_tokens as i64,
            cached_tokens as i64
        ],
    );

    let parent_id: Option<String> = conn
        .query_row(
            "SELECT parent_session_id FROM sessions WHERE id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
        .flatten();

    if let Some(pid) = parent_id {
        if !pid.is_empty() && pid != session_id {
            increment_session_tokens(conn, &pid, prompt_tokens, completion_tokens, total_tokens, cached_tokens)?;
        }
    }
    Ok(())
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

// ---------- settings ----------

const SETTINGS_KEY: &str = "app_settings";

pub fn get_settings(conn: &Connection) -> Result<SettingsData, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![SETTINGS_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let mut data: SettingsData = match raw {
        Some(s) => serde_json::from_str(&s).unwrap_or_default(),
        None => SettingsData::default(),
    };
    data.normalize();
    Ok(data)
}

/// 读取设置并注入加密 secrets 表中的 API Key（Agent 调用 LLM / UI 显示 / 连接测试用）。
/// 注意：JSON 中的 apiKey 已在保存时清空（真 Key 加密存于 secrets 表），直接用 get_settings 会拿到空 Key。
pub fn get_settings_with_secrets(conn: &Connection, master: &[u8; 32]) -> Result<SettingsData, String> {
    let mut s = get_settings(conn)?;
    for p in s.providers.iter_mut() {
        if p.api_key.is_empty() {
            if let Ok(Some(k)) = secret_get(conn, master, &p.id) {
                p.api_key = k;
            }
        }
    }
    if s.jev.api_key.is_empty() {
        if let Ok(Some(k)) = secret_get(conn, master, crate::secrets::JEV_API_KEY_ID) {
            s.jev.api_key = k;
        }
    }
    Ok(s)
}

pub fn save_settings(conn: &Connection, data: &SettingsData) -> Result<(), String> {
    let mut clean = data.clone();
    clean.normalize();
    let json = serde_json::to_string(&clean).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO settings(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![SETTINGS_KEY, json],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- approval rules（会话级：仅对所属对话生效） ----------

pub fn list_session_rules(conn: &Connection, session_id: &str) -> Result<Vec<ApprovalRule>, String> {
    let mut stmt = conn
        .prepare("SELECT id, session_id, kind, pattern, created_at FROM session_rules_t WHERE session_id = ?1 ORDER BY created_at")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            Ok(ApprovalRule {
                id: r.get(0)?,
                session_id: r.get(1)?,
                kind: r.get(2)?,
                pattern: r.get(3)?,
                created_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 新增会话规则；同一对话下 kind+pattern 已存在时直接返回已有规则，避免重复堆积
pub fn add_session_rule(
    conn: &Connection,
    session_id: &str,
    kind: &str,
    pattern: &str,
) -> Result<ApprovalRule, String> {
    if let Some(existing) = list_session_rules(conn, session_id)?
        .into_iter()
        .find(|r| r.kind == kind && r.pattern == pattern)
    {
        return Ok(existing);
    }
    let rule = ApprovalRule {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        kind: kind.to_string(),
        pattern: pattern.to_string(),
        created_at: now(),
    };
    conn.execute(
        "INSERT INTO session_rules_t(id, session_id, kind, pattern, created_at) VALUES(?1,?2,?3,?4,?5)",
        params![rule.id, rule.session_id, rule.kind, rule.pattern, rule.created_at],
    )
    .map_err(|e| e.to_string())?;
    Ok(rule)
}

/// 删除单条会话规则；返回该对话剩余的规则列表
pub fn delete_session_rule(
    conn: &Connection,
    session_id: &str,
    id: &str,
) -> Result<Vec<ApprovalRule>, String> {
    conn.execute(
        "DELETE FROM session_rules_t WHERE id = ?1 AND session_id = ?2",
        params![id, session_id],
    )
    .map_err(|e| e.to_string())?;
    list_session_rules(conn, session_id)
}

// ---------- projects ----------

/// 路径比较键：去掉尾部分隔符；Windows 下统一分隔符并忽略大小写
fn path_key(p: &str) -> String {
    let t = p.trim_end_matches(|c| c == '/' || c == '\\');
    if cfg!(windows) {
        t.replace('\\', "/").to_lowercase()
    } else {
        t.to_string()
    }
}

pub fn same_path(a: &str, b: &str) -> bool {
    path_key(a) == path_key(b)
}

/// 取路径最后一段非空目录名作为项目名
pub fn dir_name_of(p: &str) -> String {
    let t = p.trim_end_matches(|c| c == '/' || c == '\\');
    let name = t
        .rsplit(|c| c == '/' || c == '\\')
        .find(|s| !s.is_empty())
        .unwrap_or(t);
    if name.is_empty() {
        t.to_string()
    } else {
        name.to_string()
    }
}

pub fn list_projects(conn: &Connection) -> Result<Vec<Project>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT p.id, p.name, p.path, p.pinned, p.created_at, p.constraints,
                    p.sop_verify_cmd, p.sop_enabled,
                    (SELECT MAX(s.last_message_at) FROM sessions s WHERE s.project_id = p.id),
                    COALESCE(p.plan_mode, 'standard')
             FROM projects p",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Project {
                id: r.get(0)?,
                name: r.get(1)?,
                path: r.get(2)?,
                pinned: r.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                created_at: r.get(4)?,
                constraints: r.get(5)?,
                sop_verify_cmd: r.get(6)?,
                sop_enabled: r.get::<_, Option<i64>>(7)?.unwrap_or(1) != 0,
                last_activity_at: r.get(8)?,
                plan_mode: r.get::<_, Option<String>>(9)?.unwrap_or_else(|| "standard".into()),
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_project(conn: &Connection, id: &str) -> Result<Option<Project>, String> {
    conn.query_row(
        "SELECT id, name, path, pinned, created_at, constraints, sop_verify_cmd, sop_enabled, COALESCE(plan_mode, 'standard') FROM projects WHERE id = ?1",
        params![id],
        |r| {
            Ok(Project {
                id: r.get(0)?,
                name: r.get(1)?,
                path: r.get(2)?,
                pinned: r.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                created_at: r.get(4)?,
                constraints: r.get(5)?,
                sop_verify_cmd: r.get(6)?,
                sop_enabled: r.get::<_, Option<i64>>(7)?.unwrap_or(1) != 0,
                last_activity_at: None,
                plan_mode: r.get::<_, Option<String>>(8)?.unwrap_or_else(|| "standard".into()),
            })
        },
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub fn create_project(conn: &Connection, name: &str, path: Option<&str>) -> Result<Project, String> {
    let p = Project {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_string(),
        path: path.map(|s| s.to_string()),
        pinned: false,
        created_at: now(),
        last_activity_at: None,
        constraints: String::new(),
        sop_verify_cmd: None,
        sop_enabled: true,
        plan_mode: "standard".to_string(),
    };
    conn.execute(
        "INSERT INTO projects(id, name, path, pinned, created_at, constraints, sop_verify_cmd, sop_enabled, plan_mode) VALUES(?1,?2,?3,0,?4,'',NULL,1,'standard')",
        params![p.id, p.name, p.path, p.created_at],
    )
    .map_err(|e| e.to_string())?;
    Ok(p)
}

/// 按路径查找项目（只读，不创建；路径比较同 same_path）
pub fn find_project_by_path(conn: &Connection, path: &str) -> Result<Option<Project>, String> {
    for p in list_projects(conn)? {
        if let Some(pp) = p.path.as_deref() {
            if same_path(pp, path) {
                return Ok(Some(p));
            }
        }
    }
    Ok(None)
}

/// 工作区即项目：按路径查找项目，不存在则自动创建（项目名取目录名）
pub fn find_or_create_project_by_path(conn: &Connection, path: &str) -> Result<Project, String> {
    if let Some(p) = find_project_by_path(conn, path)? {
        return Ok(p);
    }
    create_project(conn, &dir_name_of(path), Some(path))
}

/// 保存项目约束（Markdown 原文）；首尾空白裁剪，空串表示清除
pub fn set_project_constraints(conn: &Connection, id: &str, constraints: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE projects SET constraints = ?2 WHERE id = ?1",
        params![id, constraints.trim()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置项目交付 SOP 自检命令与启用状态
pub fn set_project_sop(
    conn: &Connection,
    id: &str,
    verify_cmd: Option<&str>,
    enabled: bool,
) -> Result<(), String> {
    let cmd = verify_cmd.map(|s| s.trim()).filter(|s| !s.is_empty());
    conn.execute(
        "UPDATE projects SET sop_verify_cmd = ?2, sop_enabled = ?3 WHERE id = ?1",
        params![id, cmd, if enabled { 1 } else { 0 }],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置项目任务规划与执行策略模式："standard" | "always_plan" | "always_proceed"
pub fn set_project_plan_mode(
    conn: &Connection,
    id: &str,
    mode: &str,
) -> Result<(), String> {
    let m = match mode {
        "always_plan" | "always_proceed" => mode,
        _ => "standard",
    };
    conn.execute(
        "UPDATE projects SET plan_mode = ?2 WHERE id = ?1",
        params![id, m],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_existing_project_by_path() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let p = create_project(&conn, "harness_mini", Some("D:\\WorkSpace\\harness_mini")).unwrap();
        let found = find_or_create_project_by_path(&conn, "d:/workspace/harness_mini/").unwrap();
        assert_eq!(found.id, p.id);

        // 不同路径创建不同项目，项目名取目录名
        let p2 = find_or_create_project_by_path(&conn, "D:/WorkSpace/other").unwrap();
        assert_ne!(p2.id, p.id);
        assert_eq!(p2.name, "other");
        assert_eq!(p2.path.as_deref(), Some("D:/WorkSpace/other"));

        // 再次查找复用，不重复创建
        let again = find_or_create_project_by_path(&conn, "D:\\WorkSpace\\other").unwrap();
        assert_eq!(again.id, p2.id);
        assert_eq!(list_projects(&conn).unwrap().len(), 2);
    }

    #[test]
    fn dir_name_handles_trailing_separators() {
        assert_eq!(dir_name_of("D:\\a\\b\\"), "b");
        assert_eq!(dir_name_of("/home/user/proj"), "proj");
        assert_eq!(dir_name_of("D:\\"), "D:");
    }

    #[test]
    fn migrate_adds_path_column_to_legacy_projects_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (
               id TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               pinned INTEGER NOT NULL DEFAULT 0,
               created_at TEXT NOT NULL
             );",
        )
        .unwrap();
        ensure_column(&conn, "projects", "path", "path TEXT").unwrap();
        ensure_column(&conn, "projects", "constraints", "constraints TEXT NOT NULL DEFAULT ''").unwrap();
        ensure_column(&conn, "projects", "sop_verify_cmd", "sop_verify_cmd TEXT").unwrap();
        ensure_column(&conn, "projects", "sop_enabled", "sop_enabled INTEGER NOT NULL DEFAULT 1").unwrap();
        ensure_column(&conn, "projects", "plan_mode", "plan_mode TEXT NOT NULL DEFAULT 'standard'").unwrap();
        let p = create_project(&conn, "demo", Some("D:\\demo")).unwrap();
        assert_eq!(p.path.as_deref(), Some("D:\\demo"));
        assert_eq!(p.plan_mode, "standard");
    }

    #[test]
    fn test_project_sop_crud() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let p = create_project(&conn, "sop_demo", None).unwrap();
        assert!(p.sop_enabled);
        assert_eq!(p.sop_verify_cmd, None);

        set_project_sop(&conn, &p.id, Some("cargo check"), true).unwrap();
        let updated = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(updated.sop_verify_cmd.as_deref(), Some("cargo check"));
        assert!(updated.sop_enabled);

        set_project_sop(&conn, &p.id, None, false).unwrap();
        let updated2 = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(updated2.sop_verify_cmd, None);
        assert!(!updated2.sop_enabled);
    }

    #[test]
    fn test_query_tool_logs_filtering_and_aggregation() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let proj = create_project(&conn, "demo_proj", Some("D:\\demo")).unwrap();
        let sess1 = create_session(&conn, "D:\\demo", Some(&proj.id), "Session 1", "confirm").unwrap();
        let sess2 = create_session(&conn, "D:\\demo", Some(&proj.id), "Session 2", "confirm").unwrap();

        let msg1 = new_message(&conn, &sess1.id, "assistant", Some("test1".into()), false).unwrap();
        let msg2 = new_message(&conn, &sess2.id, "assistant", Some("test2".into()), false).unwrap();

        let ev1 = ToolEvent {
            id: "ev1".into(),
            message_id: msg1.id.clone(),
            tool_name: "read_file".into(),
            tool_call_id: Some("call1".into()),
            params: serde_json::json!({ "path": "non_exist.txt" }),
            result_text: Some("工具执行失败：读取失败: 系统找不到指定的文件。 (os error 2)".into()),
            status: "failed".into(),
            approval_scope: None,
            created_at: "2026-09-30T10:00:00Z".into(),
            subprocess_id: None,
            reverted_at: None,
        };
        let ev2 = ToolEvent {
            id: "ev2".into(),
            message_id: msg2.id.clone(),
            tool_name: "read_file".into(),
            tool_call_id: Some("call2".into()),
            params: serde_json::json!({ "path": "another_non_exist.txt" }),
            result_text: Some("工具执行失败：读取失败: 系统找不到指定的文件。 (os error 2)".into()),
            status: "failed".into(),
            approval_scope: None,
            created_at: "2026-09-30T10:01:00Z".into(),
            subprocess_id: None,
            reverted_at: None,
        };
        let ev3 = ToolEvent {
            id: "ev3".into(),
            message_id: msg1.id.clone(),
            tool_name: "write_file".into(),
            tool_call_id: Some("call3".into()),
            params: serde_json::json!({ "path": "ok.txt", "content": "hello" }),
            result_text: Some("写入成功".into()),
            status: "success".into(),
            approval_scope: None,
            created_at: "2026-09-30T10:02:00Z".into(),
            subprocess_id: None,
            reverted_at: None,
        };

        insert_tool_event(&conn, &ev1).unwrap();
        insert_tool_event(&conn, &ev2).unwrap();
        insert_tool_event(&conn, &ev3).unwrap();

        // 1. 工具日志查询
        let tool_res = query_tool_logs(&conn, &ToolLogFilter {
            category: Some("tool".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(tool_res.total_count, 3);
        assert_eq!(tool_res.error_count, 2);
        assert_eq!(tool_res.items.len(), 3);
        // 验证聚类聚合
        assert_eq!(tool_res.top_errors.len(), 1);
        assert_eq!(tool_res.top_errors[0].tool_name, "read_file");
        assert_eq!(tool_res.top_errors[0].count, 2);
        assert_eq!(tool_res.top_errors[0].session_count, 2);

        // 1.1 对话日志查询 (数据库中有 msg1 和 msg2 共 2 条消息)
        let conv_res = query_tool_logs(&conn, &ToolLogFilter {
            category: Some("conversation".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(conv_res.total_count, 2);
        assert_eq!(conv_res.items.len(), 2);

        // 1.2 全量联合日志查询 (3 个工具事件 + 2 条对话消息 = 5 条)
        let all_res = query_tool_logs(&conn, &ToolLogFilter {
            category: Some("all".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(all_res.total_count, 5);
        assert_eq!(all_res.items.len(), 5);

        // 2. 仅看异常
        let err_res = query_tool_logs(&conn, &ToolLogFilter {
            status: Some("error_only".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(err_res.items.len(), 2);
        assert!(err_res.items.iter().all(|it| it.status == "failed"));

        // 3. 关键词过滤
        let kw_res = query_tool_logs(&conn, &ToolLogFilter {
            keyword: Some("another_non_exist".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(kw_res.items.len(), 1);
        assert_eq!(kw_res.items[0].id, "ev2");

        // 5. 日期范围过滤
        let date_match_res = query_tool_logs(&conn, &ToolLogFilter {
            category: Some("tool".into()),
            start_date: Some("2026-09-30".into()),
            end_date: Some("2026-09-30".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(date_match_res.items.len(), 3);

        let date_miss_res = query_tool_logs(&conn, &ToolLogFilter {
            category: Some("tool".into()),
            start_date: Some("2026-10-01".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(date_miss_res.items.len(), 0);
    }

    #[test]
    fn test_get_token_stats_with_date_range() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let proj = create_project(&conn, "token_demo_proj", None).unwrap();
        let sess = create_session(&conn, "D:\\demo", Some(&proj.id), "Session Token", "confirm").unwrap();

        // 插入不同日期的助手消息
        let mut msg1 = new_message(&conn, &sess.id, "assistant", Some("hello 1".into()), false).unwrap();
        msg1.created_at = "2026-09-15T12:00:00Z".into();
        msg1.prompt_tokens = Some(100);
        msg1.completion_tokens = Some(50);
        msg1.total_tokens = Some(150);
        msg1.cached_tokens = Some(20);
        conn.execute(
            "UPDATE messages SET created_at = ?1, prompt_tokens = ?2, completion_tokens = ?3, total_tokens = ?4, cached_tokens = ?5 WHERE id = ?6",
            rusqlite::params![msg1.created_at, msg1.prompt_tokens, msg1.completion_tokens, msg1.total_tokens, msg1.cached_tokens, msg1.id],
        ).unwrap();

        let mut msg2 = new_message(&conn, &sess.id, "assistant", Some("hello 2".into()), false).unwrap();
        msg2.created_at = "2026-09-20T12:00:00Z".into();
        msg2.prompt_tokens = Some(200);
        msg2.completion_tokens = Some(100);
        msg2.total_tokens = Some(300);
        msg2.cached_tokens = Some(50);
        conn.execute(
            "UPDATE messages SET created_at = ?1, prompt_tokens = ?2, completion_tokens = ?3, total_tokens = ?4, cached_tokens = ?5 WHERE id = ?6",
            rusqlite::params![msg2.created_at, msg2.prompt_tokens, msg2.completion_tokens, msg2.total_tokens, msg2.cached_tokens, msg2.id],
        ).unwrap();

        // 全量查询
        let all_stats = get_token_stats(&conn, None, None, None, None).unwrap();
        assert_eq!(all_stats.summary.total_tokens, 450);
        assert_eq!(all_stats.by_time.len(), 2);

        // 指定日期范围：仅包含 2026-09-20
        let filtered_stats = get_token_stats(
            &conn,
            None,
            None,
            Some("2026-09-18"),
            Some("2026-09-22"),
        ).unwrap();
        assert_eq!(filtered_stats.summary.total_tokens, 300);
        assert_eq!(filtered_stats.by_time.len(), 1);
        assert_eq!(filtered_stats.by_time[0].date, "2026-09-20");
        assert_eq!(filtered_stats.by_session.len(), 1);
        assert_eq!(filtered_stats.by_session[0].total_tokens, 300);
    }

    #[test]
    fn test_project_plan_mode_crud() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let p = create_project(&conn, "plan_mode_demo", None).unwrap();
        assert_eq!(p.plan_mode, "standard");

        set_project_plan_mode(&conn, &p.id, "always_plan").unwrap();
        let updated = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(updated.plan_mode, "always_plan");

        set_project_plan_mode(&conn, &p.id, "always_proceed").unwrap();
        let updated2 = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(updated2.plan_mode, "always_proceed");

        // 非法值 fallback 为 standard
        set_project_plan_mode(&conn, &p.id, "invalid_mode").unwrap();
        let updated3 = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(updated3.plan_mode, "standard");
    }

    #[test]
    fn test_tool_event_lifecycle_and_cleanup() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:\\ws", None, "test_session", "confirm").unwrap();
        let m = new_message(&conn, &s.id, "assistant", Some("run".into()), false).unwrap();

        let ev = ToolEvent {
            id: "ev-1".into(),
            message_id: m.id.clone(),
            tool_name: "run_command".into(),
            tool_call_id: None,
            params: serde_json::json!({"command": "echo 1"}),
            result_text: None,
            status: "running".into(),
            approval_scope: None,
            created_at: now(),
            subprocess_id: None,
            reverted_at: None,
        };
        insert_tool_event(&conn, &ev).unwrap();

        // 测试根据 event_id 获取事件与关联 session_id
        let fetched = get_tool_event_with_session(&conn, "ev-1").unwrap();
        assert!(fetched.is_some());
        let (found_ev, sid) = fetched.unwrap();
        assert_eq!(found_ev.id, "ev-1");
        assert_eq!(sid, s.id);

        // 测试中止会话时的 fail_open_tool_events
        let aborted = fail_open_tool_events(&conn, &s.id).unwrap();
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].id, "ev-1");

        let after_abort = get_tool_event_with_session(&conn, "ev-1").unwrap().unwrap().0;
        assert_eq!(after_abort.status, "failed");

        // 测试重启时的 cleanup_orphaned_running_states
        let ev2 = ToolEvent {
            id: "ev-2".into(),
            message_id: m.id.clone(),
            tool_name: "run_command".into(),
            tool_call_id: None,
            params: serde_json::json!({"command": "echo 2"}),
            result_text: None,
            status: "running".into(),
            approval_scope: None,
            created_at: now(),
            subprocess_id: None,
            reverted_at: None,
        };
        insert_tool_event(&conn, &ev2).unwrap();
        cleanup_orphaned_running_states(&conn).unwrap();

        let after_cleanup = get_tool_event_with_session(&conn, "ev-2").unwrap().unwrap().0;
        assert_eq!(after_cleanup.status, "failed");
    }

    #[test]
    fn test_session_context_limit_crud() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        // 1. 创建会话后设置自定义 context_token_limit
        let s = create_session(&conn, "D:\\ws", None, "test_session", "confirm").unwrap();
        assert_eq!(s.context_token_limit, None);

        set_session_context_limit(&conn, &s.id, Some(128_000)).unwrap();
        let fetched = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(fetched.context_token_limit, Some(128_000));

        // 2. 更新为新的数值
        set_session_context_limit(&conn, &s.id, Some(256_000)).unwrap();
        let updated = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(updated.context_token_limit, Some(256_000));

        // 3. 清除会话级自定义，恢复为 None (跟随模型默认)
        set_session_context_limit(&conn, &s.id, None).unwrap();
        let cleared = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(cleared.context_token_limit, None);

        // 4. 模拟旧库迁移：无 context_token_limit 列时自动补充
        let legacy_conn = Connection::open_in_memory().unwrap();
        legacy_conn.execute_batch(
            "CREATE TABLE sessions (
               id TEXT PRIMARY KEY,
               title TEXT NOT NULL,
               workspace_path TEXT NOT NULL,
               access_mode TEXT,
               project_id TEXT,
               status TEXT NOT NULL DEFAULT 'active',
               last_message_at TEXT,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );"
        ).unwrap();
        init_schema(&legacy_conn).unwrap();
        let legacy_s = create_session(&legacy_conn, "D:\\ws", None, "legacy", "confirm").unwrap();
        set_session_context_limit(&legacy_conn, &legacy_s.id, Some(64_000)).unwrap();
        let fetched_legacy = get_session(&legacy_conn, &legacy_s.id).unwrap().unwrap();
        assert_eq!(fetched_legacy.context_token_limit, Some(64_000));
    }

    #[test]
    fn test_session_max_steps_crud() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        // 1. 创建会话后设置自定义 max_steps
        let s = create_session(&conn, "D:\\ws", None, "test_session", "confirm").unwrap();
        assert_eq!(s.max_steps, None);

        set_session_max_steps(&conn, &s.id, Some(50)).unwrap();
        let fetched = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(fetched.max_steps, Some(50));

        // 2. 更新为新的数值
        set_session_max_steps(&conn, &s.id, Some(100)).unwrap();
        let updated = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(updated.max_steps, Some(100));

        // 3. 清除会话级自定义，恢复为 None (跟随全局默认)
        set_session_max_steps(&conn, &s.id, None).unwrap();
        let cleared = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(cleared.max_steps, None);
    }

    #[test]
    fn legacy_projects_table_gets_constraints_column() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧库：projects 无 path / constraints 列，init_schema 应补齐
        conn.execute_batch(
            "CREATE TABLE projects (
               id TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               pinned INTEGER NOT NULL DEFAULT 0,
               created_at TEXT NOT NULL
             );",
        )
        .unwrap();
        init_schema(&conn).unwrap();
        let p = create_project(&conn, "demo", None).unwrap();
        assert_eq!(p.constraints, "");
        set_project_constraints(&conn, &p.id, "使用 pnpm；禁止改 dist/").unwrap();
        let got = get_project(&conn, &p.id).unwrap().unwrap();
        assert_eq!(got.constraints, "使用 pnpm；禁止改 dist/");
        assert!(list_projects(&conn).unwrap().iter().any(|x| x.id == p.id));
    }

    #[test]
    fn test_collaborator_dispatched_flag_lifecycle() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let p = create_session(&conn, "D:\\ws", None, "parent_session", "confirm").unwrap();
        let c = create_collaborator_session(&conn, &p.id, "designer", "图像生成", "生图", None, "D:\\ws", None, None, true, None, None, None, None, None, None, None, None).unwrap();

        // 1. 初始状态未被主进程委派
        let is_dispatched = get_kv(&conn, &c.id, "dispatched_by_parent").unwrap().map(|v| v == "true").unwrap_or(false);
        assert!(!is_dispatched);

        // 2. 主进程委派时标记为 true
        set_kv(&conn, &c.id, "dispatched_by_parent", "true").unwrap();
        let is_dispatched = get_kv(&conn, &c.id, "dispatched_by_parent").unwrap().map(|v| v == "true").unwrap_or(false);
        assert!(is_dispatched);

        // 3. 运行完毕后消费该标记重置为 false
        set_kv(&conn, &c.id, "dispatched_by_parent", "false").unwrap();
        let is_dispatched = get_kv(&conn, &c.id, "dispatched_by_parent").unwrap().map(|v| v == "true").unwrap_or(false);
        assert!(!is_dispatched);
    }

    #[test]
    fn project_pinned_crud_and_legacy_migration() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟更早旧库：projects 连 pinned 列都没有
        conn.execute_batch(
            "CREATE TABLE projects (
               id TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               created_at TEXT NOT NULL
             );",
        )
        .unwrap();
        init_schema(&conn).unwrap();
        let p = create_project(&conn, "demo", None).unwrap();
        assert!(!p.pinned);

        // 设为固定
        set_project_pinned(&conn, &p.id, true).unwrap();
        let updated = get_project(&conn, &p.id).unwrap().unwrap();
        assert!(updated.pinned);

        // 取消固定
        set_project_pinned(&conn, &p.id, false).unwrap();
        let unpinned = get_project(&conn, &p.id).unwrap().unwrap();
        assert!(!unpinned.pinned);
    }

    #[test]
    fn project_links_crud_and_cleanup_on_remove() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let a = create_project(&conn, "A", Some("D:\\a")).unwrap();
        // B 目录此前作为工作区出现过 → 有实体；C 没有
        let _b = create_project(&conn, "B", Some("D:\\b")).unwrap();

        let l1 = add_project_link(&conn, &a.id, "D:\\b", "依赖其接口").unwrap();
        add_project_link(&conn, &a.id, "D:\\c", "工具库").unwrap();
        assert_eq!(list_project_links(&conn, &a.id).unwrap().len(), 2);

        // 重复目录（分隔符/大小写差异）与自身目录均拒绝
        assert!(add_project_link(&conn, &a.id, "d:/b/", "x").is_err());
        assert!(add_project_link(&conn, &a.id, "D:\\a", "self").is_err());
        assert!(add_project_link(&conn, "no-such", "D:\\x", "x").is_err());

        // 更新：换目录 + 改说明
        let u = update_project_link(&conn, &l1.id, "D:\\c2", "新说明").unwrap();
        assert_eq!(u.path, "D:\\c2");
        assert_eq!(u.description, "新说明");
        // 更新成已关联目录 / 自身目录同样拒绝
        assert!(update_project_link(&conn, &l1.id, "D:\\c", "x").is_err());
        assert!(update_project_link(&conn, &l1.id, "D:\\a", "x").is_err());

        // 删除单条
        delete_project_link(&conn, &l1.id).unwrap();
        assert_eq!(list_project_links(&conn, &a.id).unwrap().len(), 1);

        // 移除项目时清空其关联条目
        add_project_link(&conn, &a.id, "D:\\b", "again").unwrap();
        remove_project(&conn, &a.id).unwrap();
        assert!(list_project_links(&conn, &a.id).unwrap().is_empty());
        assert!(get_project(&conn, &a.id).unwrap().is_none());
    }

    #[test]
    fn find_project_by_path_does_not_create() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        assert!(find_project_by_path(&conn, "D:\\nope").unwrap().is_none());
        assert_eq!(list_projects(&conn).unwrap().len(), 0);
        create_project(&conn, "A", Some("D:\\a")).unwrap();
        assert!(find_project_by_path(&conn, "d:/a/").unwrap().is_some());
    }

    #[test]
    fn session_temp_and_merge_state_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:\\tmp\\x", None, "t", "confirm").unwrap();
        assert!(!s.is_temp);
        set_session_temp(&conn, &s.id, "abc123", "D:\\data\\temp-project\\abc123", "D:\\proj").unwrap();
        let got = get_session(&conn, &s.id).unwrap().unwrap();
        assert!(got.is_temp);
        assert_eq!(got.temp_code.as_deref(), Some("abc123"));
        assert_eq!(got.temp_root.as_deref(), Some("D:\\data\\temp-project\\abc123"));
        assert_eq!(got.source_workspace.as_deref(), Some("D:\\proj"));

        set_session_merge_state(&conn, &s.id, Some(9), true).unwrap();
        let got = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(got.merged_seq, Some(9));
        assert!(got.merged_pending);

        // 清空临时空间后解除禁止发送，但编辑边界保留
        set_session_merge_state(&conn, &s.id, got.merged_seq, false).unwrap();
        let got = get_session(&conn, &s.id).unwrap().unwrap();
        assert!(!got.merged_pending);
        assert_eq!(got.merged_seq, Some(9));
    }

    #[test]
    fn message_reasoning_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, ".", None, "t", "confirm").unwrap();
        let m = new_message(&conn, &s.id, "assistant", Some(String::new()), false).unwrap();
        assert_eq!(m.reasoning, None);

        update_message_reasoning(&conn, &m.id, "先分析文件结构，再决定修改方案。").unwrap();
        let got = get_message(&conn, &m.id).unwrap().unwrap();
        assert_eq!(got.reasoning.as_deref(), Some("先分析文件结构，再决定修改方案。"));

        let list = get_messages(&conn, &s.id, None, 10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].reasoning.as_deref(), Some("先分析文件结构，再决定修改方案。"));
    }

    #[test]
    fn legacy_messages_table_gets_reasoning_column() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧库：messages 无 reasoning 列
        conn.execute_batch(
            "CREATE TABLE messages (
               id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               run_id TEXT,
               seq INTEGER NOT NULL,
               role TEXT NOT NULL,
               content TEXT,
               tool_calls_json TEXT,
               tool_call_id TEXT,
               queued INTEGER NOT NULL DEFAULT 0,
               usage_json TEXT,
               created_at TEXT NOT NULL
             );",
        )
        .unwrap();
        init_schema(&conn).unwrap();

        let s = create_session(&conn, ".", None, "t", "confirm").unwrap();
        let m = new_message(&conn, &s.id, "assistant", Some(String::new()), false).unwrap();
        update_message_reasoning(&conn, &m.id, "迁移后思考过程可写入").unwrap();
        let got = get_message(&conn, &m.id).unwrap().unwrap();
        assert_eq!(got.reasoning.as_deref(), Some("迁移后思考过程可写入"));
    }

    #[test]
    fn session_rules_are_scoped_to_their_session() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let a = create_session(&conn, "D:\\a", None, "a", "confirm").unwrap();
        let b = create_session(&conn, "D:\\b", None, "b", "full_access").unwrap();

        add_session_rule(&conn, &a.id, "command_prefix", "npm").unwrap();
        add_session_rule(&conn, &b.id, "command_prefix", "cargo").unwrap();

        let ra = list_session_rules(&conn, &a.id).unwrap();
        let rb = list_session_rules(&conn, &b.id).unwrap();
        assert_eq!(ra.len(), 1);
        assert_eq!(rb.len(), 1);
        assert_eq!(ra[0].pattern, "npm");
        assert_eq!(ra[0].session_id, a.id);
        assert_eq!(rb[0].pattern, "cargo");
    }

    #[test]
    fn add_session_rule_dedups_same_kind_and_pattern() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, ".", None, "t", "confirm").unwrap();

        let first = add_session_rule(&conn, &s.id, "command_prefix", "npm").unwrap();
        let again = add_session_rule(&conn, &s.id, "command_prefix", "npm").unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(list_session_rules(&conn, &s.id).unwrap().len(), 1);

        // 同 pattern 不同 kind 视为两条规则
        add_session_rule(&conn, &s.id, "tool", "npm").unwrap();
        assert_eq!(list_session_rules(&conn, &s.id).unwrap().len(), 2);
    }

    #[test]
    fn delete_session_rule_returns_remaining_and_delete_session_cleans_up() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, ".", None, "t", "confirm").unwrap();
        let r1 = add_session_rule(&conn, &s.id, "command_prefix", "npm").unwrap();
        add_session_rule(&conn, &s.id, "command_prefix", "cargo").unwrap();

        let left = delete_session_rule(&conn, &s.id, &r1.id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].pattern, "cargo");

        // 对话删除后规则一并清理，不残留孤儿规则
        delete_session(&conn, &s.id).unwrap();
        assert!(list_session_rules(&conn, &s.id).unwrap().is_empty());
    }

    #[test]
    fn legacy_global_rule_table_is_dropped_on_open() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧库：存在全局限用规则表且已有数据
        conn.execute_batch(
            "CREATE TABLE approval_rules_t (
               id TEXT PRIMARY KEY,
               kind TEXT NOT NULL,
               pattern TEXT NOT NULL,
               scope TEXT NOT NULL DEFAULT 'global',
               created_at TEXT NOT NULL
             );
             INSERT INTO approval_rules_t(id, kind, pattern, scope, created_at)
             VALUES('r1','command_prefix','npm','global','2026-01-01T00:00:00Z');",
        )
        .unwrap();
        init_schema(&conn).unwrap();

        // 旧全局规则整体丢弃（无法归属到具体对话），表结构一并移除
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='approval_rules_t'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn create_session_stores_normalized_access_mode() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let full = create_session(&conn, "D:\\a", None, "a", "full_access").unwrap();
        assert_eq!(full.access_mode.as_deref(), Some("full_access"));
        assert_eq!(
            get_session(&conn, &full.id).unwrap().unwrap().access_mode.as_deref(),
            Some("full_access")
        );

        // 非法/空值一律规范为 confirm（访问模式无“跟随全局”状态）
        let odd = create_session(&conn, "D:\\b", None, "b", "").unwrap();
        assert_eq!(odd.access_mode.as_deref(), Some("confirm"));
        let odd2 = create_session(&conn, "D:\\c", None, "c", "global").unwrap();
        assert_eq!(odd2.access_mode.as_deref(), Some("confirm"));
    }

    #[test]
    fn set_session_mode_never_writes_null() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:\\a", None, "a", "confirm").unwrap();

        set_session_mode(&conn, &s.id, "full_access").unwrap();
        assert_eq!(
            get_session(&conn, &s.id).unwrap().unwrap().access_mode.as_deref(),
            Some("full_access")
        );
        // 传入无法识别的值也不会退回 NULL（旧实现的“跟随全局”）
        set_session_mode(&conn, &s.id, "follow_global").unwrap();
        assert_eq!(
            get_session(&conn, &s.id).unwrap().unwrap().access_mode.as_deref(),
            Some("confirm")
        );
    }

    #[test]
    fn legacy_null_access_mode_is_backfilled_with_global_default() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧库：会话访问模式为 NULL（旧实现表示“跟随全局”），settings 中已有全局默认值
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings(key, value) VALUES('app_settings', '{\"globalAccessMode\":\"full_access\"}');
             CREATE TABLE sessions (
               id TEXT PRIMARY KEY,
               title TEXT NOT NULL,
               workspace_path TEXT NOT NULL,
               access_mode TEXT,
               project_id TEXT,
               status TEXT NOT NULL DEFAULT 'active',
               last_message_at TEXT,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             INSERT INTO sessions(id, title, workspace_path, access_mode, status, created_at, updated_at)
             VALUES('s1','t','D:\\a',NULL,'active','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');",
        )
        .unwrap();

        init_schema(&conn).unwrap();

        // 回填为当时的全局默认值，运行时代码不再遇到 NULL
        let got = get_session(&conn, "s1").unwrap().unwrap();
        assert_eq!(got.access_mode.as_deref(), Some("full_access"));
    }

    #[test]
    fn test_fork_session_at_message() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:\\workspace", None, "主会话", "confirm").unwrap();

        let m1 = Message {
            id: "m1".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 1,
            role: "user".into(),
            content: Some("你好".into()),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            queued: false,
            usage: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            tool_events: vec![],
            duration_ms: None,
            turn_duration_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            is_estimated: None,
            attachments: None,
            reverted_at: None,
            runtime_anchor: None,
        };
        insert_message(&conn, &m1).unwrap();

        let tc = serde_json::json!([{"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]);
        let m2 = Message {
            id: "m2".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 2,
            role: "assistant".into(),
            content: Some("思考中".into()),
            reasoning: Some("我需要读文件".into()),
            tool_calls: Some(tc),
            tool_call_id: None,
            queued: false,
            usage: None,
            created_at: "2026-01-01T00:00:01Z".into(),
            tool_events: vec![],
            duration_ms: None,
            turn_duration_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            is_estimated: None,
            attachments: None,
            reverted_at: None,
            runtime_anchor: None,
        };
        insert_message(&conn, &m2).unwrap();

        let ev1 = ToolEvent {
            id: "ev1".into(),
            message_id: "m2".into(),
            tool_name: "read_file".into(),
            tool_call_id: Some("call_1".into()),
            params: serde_json::json!({"path": "a.txt"}),
            result_text: Some("file contents".into()),
            status: "success".into(),
            approval_scope: None,
            created_at: "2026-01-01T00:00:02Z".into(),
            subprocess_id: None,
            reverted_at: None,
        };
        insert_tool_event(&conn, &ev1).unwrap();

        let m3 = Message {
            id: "m3".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 3,
            role: "tool".into(),
            content: Some("file contents".into()),
            reasoning: None,
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            queued: false,
            usage: None,
            created_at: "2026-01-01T00:00:02Z".into(),
            tool_events: vec![],
            duration_ms: None,
            turn_duration_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            is_estimated: None,
            attachments: None,
            reverted_at: None,
            runtime_anchor: None,
        };
        insert_message(&conn, &m3).unwrap();

        let m4 = Message {
            id: "m4".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 4,
            role: "assistant".into(),
            content: Some("这是文件结果".into()),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            queued: false,
            usage: None,
            created_at: "2026-01-01T00:00:03Z".into(),
            tool_events: vec![],
            duration_ms: None,
            turn_duration_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            is_estimated: None,
            attachments: None,
            reverted_at: None,
            runtime_anchor: None,
        };
        insert_message(&conn, &m4).unwrap();

        let m5 = Message {
            id: "m5".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 5,
            role: "user".into(),
            content: Some("第二轮问题".into()),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            queued: false,
            usage: None,
            created_at: "2026-01-01T00:00:04Z".into(),
            tool_events: vec![],
            duration_ms: None,
            turn_duration_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            is_estimated: None,
            attachments: None,
            reverted_at: None,
            runtime_anchor: None,
        };
        insert_message(&conn, &m5).unwrap();

        add_session_rule(&conn, &s.id, "tool", "read_file").unwrap();

        // 1. 从 m4 (Assistant) 创建分支
        let forked = fork_session_at_message(&conn, &s.id, "m4", None, true).unwrap();
        assert_eq!(forked.title, "[分支] 主会话");
        assert_eq!(forked.forked_from_session_id.as_deref(), Some(s.id.as_str()));
        assert_eq!(forked.forked_from_message_id.as_deref(), Some("m4"));
        assert_eq!(forked.workspace_path, "D:\\workspace");

        let forked_msgs = all_messages(&conn, &forked.id).unwrap();
        assert_eq!(forked_msgs.len(), 4);
        assert_eq!(forked_msgs[0].seq, 1);
        assert_eq!(forked_msgs[0].role, "user");
        assert_eq!(forked_msgs[1].seq, 2);
        assert_eq!(forked_msgs[1].role, "assistant");
        assert_eq!(forked_msgs[1].tool_events.len(), 1);
        assert_eq!(forked_msgs[1].tool_events[0].tool_name, "read_file");
        assert_eq!(forked_msgs[1].tool_events[0].message_id, forked_msgs[1].id);
        assert_ne!(forked_msgs[1].tool_events[0].id, "ev1");

        assert_eq!(forked_msgs[2].seq, 3);
        assert_eq!(forked_msgs[2].role, "tool");
        assert_eq!(forked_msgs[3].seq, 4);
        assert_eq!(forked_msgs[3].role, "assistant");

        let rules = list_session_rules(&conn, &forked.id).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "read_file");

        // 2. 从 m5 (User) 且 include_target=false 创建分支（分叉并修改此提问场景）
        let forked_user = fork_session_at_message(&conn, &s.id, "m5", Some("新探索"), false).unwrap();
        assert_eq!(forked_user.title, "新探索");
        let forked_user_msgs = all_messages(&conn, &forked_user.id).unwrap();
        assert_eq!(forked_user_msgs.len(), 4);
    }

    #[test]
    fn test_create_session_with_models_persists_capability_models() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session_with_models(
            &conn,
            "D:\\workspace",
            None,
            "能力模型测试会话",
            "confirm",
            Some("openai"),
            Some("gpt-4o-mini"),
            Some("volcengine"),
            Some("doubao-seedream-5.0-lite"),
            Some("openai"),
            Some("gpt-4o"),
            Some("typesafe"),
            Some("jev-latest"),
            None,
        )
        .unwrap();

        assert_eq!(s.provider_id.as_deref(), Some("openai"));
        assert_eq!(s.model_id.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(s.image_provider_id.as_deref(), Some("volcengine"));
        assert_eq!(s.image_model_id.as_deref(), Some("doubao-seedream-5.0-lite"));
        assert_eq!(s.vision_provider_id.as_deref(), Some("openai"));
        assert_eq!(s.vision_model_id.as_deref(), Some("gpt-4o"));
        assert_eq!(s.decision_provider_id.as_deref(), Some("typesafe"));
        assert_eq!(s.decision_model_id.as_deref(), Some("jev-latest"));

        // 从数据库重新读取验证
        let loaded = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(loaded.provider_id.as_deref(), Some("openai"));
        assert_eq!(loaded.model_id.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(loaded.image_provider_id.as_deref(), Some("volcengine"));
        assert_eq!(loaded.image_model_id.as_deref(), Some("doubao-seedream-5.0-lite"));
        assert_eq!(loaded.vision_provider_id.as_deref(), Some("openai"));
        assert_eq!(loaded.vision_model_id.as_deref(), Some("gpt-4o"));
        assert_eq!(loaded.decision_provider_id.as_deref(), Some("typesafe"));
        assert_eq!(loaded.decision_model_id.as_deref(), Some("jev-latest"));
    }

    #[test]
    fn test_completed_terminal_hardlock() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:\\workspace", None, "终态测试会话", "confirm").unwrap();

        // 1. 正常设置为 completed
        set_session_status(&conn, &s.id, "completed").unwrap();
        let fetched = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(fetched.status, "completed");

        // 2. 外部级联停止试图降级冲刷为 cancelled，应被硬锁拦截
        set_session_status(&conn, &s.id, "cancelled").unwrap();
        let locked = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(locked.status, "completed");

        // 3. 外部报错试图降级冲刷为 failed，同样被拦截
        set_session_status(&conn, &s.id, "failed").unwrap();
        let locked2 = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(locked2.status, "completed");

        // 4. 主动重置为 running（如驳回整改），允许正常流转
        set_session_status(&conn, &s.id, "running").unwrap();
        let reopened = get_session(&conn, &s.id).unwrap().unwrap();
        assert_eq!(reopened.status, "running");
    }

    #[test]
    fn test_create_subprocess_session_inherits_parent_models_and_capabilities() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let parent = create_session_with_models(
            &conn,
            "D:\\workspace",
            None,
            "父会话",
            "confirm",
            Some("opencode"),
            Some("deepseek-v4.1-flash"),
            Some("volcengine"),
            Some("doubao-seedream-5.0-lite"),
            Some("opencode"),
            Some("glm-5.3-flash"),
            Some("typesafe"),
            Some("jev-latest"),
            None,
        )
        .unwrap();

        let _ = set_session_reasoning_effort(&conn, &parent.id, Some("high"));

        let sub = create_subprocess_session(
            &conn,
            &parent.id,
            "探针",
            "子进程探针",
            "执行独立子任务",
            "D:\\workspace",
            None,
            None,
            None,
        )
        .unwrap();

        // 验证内存返回的 Session 对象
        assert_eq!(sub.parent_session_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(sub.provider_id.as_deref(), Some("opencode"));
        assert_eq!(sub.model_id.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(sub.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(sub.image_provider_id.as_deref(), Some("volcengine"));
        assert_eq!(sub.image_model_id.as_deref(), Some("doubao-seedream-5.0-lite"));
        assert_eq!(sub.vision_provider_id.as_deref(), Some("opencode"));
        assert_eq!(sub.vision_model_id.as_deref(), Some("glm-5.3-flash"));
        assert_eq!(sub.decision_provider_id.as_deref(), Some("typesafe"));
        assert_eq!(sub.decision_model_id.as_deref(), Some("jev-latest"));
        assert_eq!(sub.max_steps, Some(50));

        // 从 SQLite 重新加载验证持久化落库结果
        let loaded = get_session(&conn, &sub.id).unwrap().unwrap();
        assert_eq!(loaded.parent_session_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(loaded.provider_id.as_deref(), Some("opencode"));
        assert_eq!(loaded.model_id.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(loaded.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(loaded.image_provider_id.as_deref(), Some("volcengine"));
        assert_eq!(loaded.image_model_id.as_deref(), Some("doubao-seedream-5.0-lite"));
        assert_eq!(loaded.vision_provider_id.as_deref(), Some("opencode"));
        assert_eq!(loaded.vision_model_id.as_deref(), Some("glm-5.3-flash"));
        assert_eq!(loaded.decision_provider_id.as_deref(), Some("typesafe"));
        assert_eq!(loaded.decision_model_id.as_deref(), Some("jev-latest"));
        assert_eq!(loaded.max_steps, Some(50));
    }

    #[test]
    fn test_tool_file_snapshots_crud() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let s = create_session(&conn, "D:\\workspace", None, "快照测试会话", "confirm").unwrap();
        let m = new_message(&conn, &s.id, "assistant", Some("修改代码".into()), false).unwrap();
        let ev = ToolEvent {
            id: "ev-snap-1".into(),
            message_id: m.id.clone(),
            tool_name: "edit_file".into(),
            tool_call_id: Some("call-1".into()),
            params: serde_json::json!({"path": "src/main.rs"}),
            result_text: Some("ok".into()),
            status: "success".into(),
            approval_scope: Some("none".into()),
            created_at: now(),
            subprocess_id: None,
            reverted_at: None,
        };
        insert_tool_event(&conn, &ev).unwrap();

        let snap = ToolFileSnapshot {
            id: "snap-1".into(),
            session_id: s.id.clone(),
            message_id: m.id.clone(),
            tool_event_id: ev.id.clone(),
            file_path: "src/main.rs".into(),
            before_hash: Some("hash_before_123".into()),
            after_hash: "hash_after_456".into(),
            is_new_file: false,
            reverted_at: None,
            created_at: now(),
        };

        insert_tool_file_snapshot(&conn, &snap).unwrap();

        let msg_snaps = list_snapshots_for_message(&conn, &m.id).unwrap();
        assert_eq!(msg_snaps.len(), 1);
        assert_eq!(msg_snaps[0].file_path, "src/main.rs");
        assert_eq!(msg_snaps[0].before_hash.as_deref(), Some("hash_before_123"));
        assert_eq!(msg_snaps[0].after_hash, "hash_after_456");
        assert_eq!(msg_snaps[0].reverted_at, None);

        let ev_snaps = list_snapshots_for_event(&conn, &ev.id).unwrap();
        assert_eq!(ev_snaps.len(), 1);

        let sess_snaps = list_snapshots_for_session(&conn, &s.id).unwrap();
        assert_eq!(sess_snaps.len(), 1);

        // 标记已撤回
        mark_snapshots_reverted_for_message(&conn, &m.id, Some("2026-09-24T16:00:00Z")).unwrap();
        let updated_snaps = list_snapshots_for_message(&conn, &m.id).unwrap();
        assert_eq!(updated_snaps[0].reverted_at.as_deref(), Some("2026-09-24T16:00:00Z"));

        let updated_msg = get_message(&conn, &m.id).unwrap().unwrap();
        assert_eq!(updated_msg.reverted_at.as_deref(), Some("2026-09-24T16:00:00Z"));

        // 恢复重做 (revert_at 置为 None)
        mark_snapshots_reverted_for_message(&conn, &m.id, None).unwrap();
        let redone_snaps = list_snapshots_for_message(&conn, &m.id).unwrap();
        assert_eq!(redone_snaps[0].reverted_at, None);
        let redone_msg = get_message(&conn, &m.id).unwrap().unwrap();
        assert_eq!(redone_msg.reverted_at, None);
    }

    #[test]
    fn test_turn_snapshots_and_edit_resend_revert_flow() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let s = create_session(&conn, "D:\\workspace", None, "test", "confirm").unwrap();
        let u = new_message(&conn, &s.id, "user", Some("请帮我修改代码".into()), false).unwrap();

        // 模拟多步 assistant 轮次，共享同一 run_id
        let a1 = new_message(&conn, &s.id, "assistant", Some("正在修改 step 1".into()), false).unwrap();
        set_message_run_id(&conn, &a1.id, "run-turn-100").unwrap();

        let a2 = new_message(&conn, &s.id, "assistant", Some("正在修改 step 2".into()), false).unwrap();
        set_message_run_id(&conn, &a2.id, "run-turn-100").unwrap();

        let a3 = new_message(&conn, &s.id, "assistant", Some("修改已完成交付".into()), false).unwrap();
        set_message_run_id(&conn, &a3.id, "run-turn-100").unwrap();

        let ev1 = ToolEvent {
            id: "ev-1".into(),
            message_id: a1.id.clone(),
            tool_name: "edit_file".into(),
            tool_call_id: Some("call-1".into()),
            params: serde_json::json!({"path": "src/a.rs"}),
            result_text: Some("ok".into()),
            status: "success".into(),
            approval_scope: Some("none".into()),
            created_at: now(),
            subprocess_id: None,
            reverted_at: None,
        };
        let ev2 = ToolEvent {
            id: "ev-2".into(),
            message_id: a2.id.clone(),
            tool_name: "edit_file".into(),
            tool_call_id: Some("call-2".into()),
            params: serde_json::json!({"path": "src/b.rs"}),
            result_text: Some("ok".into()),
            status: "success".into(),
            approval_scope: Some("none".into()),
            created_at: now(),
            subprocess_id: None,
            reverted_at: None,
        };
        insert_tool_event(&conn, &ev1).unwrap();
        insert_tool_event(&conn, &ev2).unwrap();

        // 为 a1 与 a2 插入修改快照（a3 仅交付纯文本，无快照）
        let snap1 = ToolFileSnapshot {
            id: "snap-1".into(),
            session_id: s.id.clone(),
            message_id: a1.id.clone(),
            tool_event_id: "ev-1".into(),
            file_path: "src/a.rs".into(),
            before_hash: Some("bh1".into()),
            after_hash: "ah1".into(),
            is_new_file: false,
            reverted_at: None,
            created_at: "2026-09-24T18:00:00Z".into(),
        };
        let snap2 = ToolFileSnapshot {
            id: "snap-2".into(),
            session_id: s.id.clone(),
            message_id: a2.id.clone(),
            tool_event_id: "ev-2".into(),
            file_path: "src/b.rs".into(),
            before_hash: Some("bh2".into()),
            after_hash: "ah2".into(),
            is_new_file: false,
            reverted_at: None,
            created_at: "2026-09-24T18:01:00Z".into(),
        };
        insert_tool_file_snapshot(&conn, &snap1).unwrap();
        insert_tool_file_snapshot(&conn, &snap2).unwrap();

        // 1. 测试从纯文本交付消息 a3 查询整轮快照：应聚合 a1 与 a2 的全部 2 个快照
        let turn_snaps_from_a3 = list_snapshots_for_turn(&conn, &a3.id).unwrap();
        assert_eq!(turn_snaps_from_a3.len(), 2);
        assert_eq!(turn_snaps_from_a3[0].file_path, "src/a.rs");
        assert_eq!(turn_snaps_from_a3[1].file_path, "src/b.rs");

        // 2. 测试从 a1 查询整轮快照：同样聚合全轮快照
        let turn_snaps_from_a1 = list_snapshots_for_turn(&conn, &a1.id).unwrap();
        assert_eq!(turn_snaps_from_a1.len(), 2);

        // 3. 测试整轮软撤回与重做广播
        let affected = mark_snapshots_reverted_for_turn(&conn, &a3.id, Some("2026-09-24T18:02:00Z")).unwrap();
        assert!(affected.contains(&a1.id));
        assert!(affected.contains(&a2.id));
        assert!(affected.contains(&a3.id));
        assert!(affected.contains(&u.id));

        let updated_a3 = get_message(&conn, &a3.id).unwrap().unwrap();
        assert_eq!(updated_a3.reverted_at.as_deref(), Some("2026-09-24T18:02:00Z"));
        let updated_u = get_message(&conn, &u.id).unwrap().unwrap();
        assert_eq!(updated_u.reverted_at.as_deref(), Some("2026-09-24T18:02:00Z"));

        // 4. 测试重新编辑提问时的后序快照获取（按 LIFO 逆序返回）
        mark_snapshots_reverted_for_turn(&conn, &a3.id, None).unwrap();
        let redone_u = get_message(&conn, &u.id).unwrap().unwrap();
        assert_eq!(redone_u.reverted_at, None);
        let snaps_after_u_active = list_snapshots_after_seq(&conn, &s.id, u.seq).unwrap();
        assert_eq!(snaps_after_u_active.len(), 2);
        assert_eq!(snaps_after_u_active[0].file_path, "src/b.rs"); // 后生成的排在前面 (LIFO)
        assert_eq!(snaps_after_u_active[1].file_path, "src/a.rs");
    }

    #[test]
    fn test_database_maintenance_and_stats() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        // 验证初始统计
        let stats = get_db_stats(&conn, None).unwrap();
        assert!(stats.page_size > 0);

        // 插入并删除数据以产生空闲页
        let s = create_session(&conn, "D:\\workspace", None, "temp_sess", "confirm").unwrap();
        for i in 0..50 {
            let _ = new_message(&conn, &s.id, "user", Some(format!("message payload test {}", i)), false).unwrap();
        }
        delete_session(&conn, &s.id).unwrap();

        // 验证增量收缩与 VACUUM
        let _ = reclaim_freelist_pages(&conn, Some(10));
        let vac_res = vacuum_database(&conn);
        assert!(vac_res.is_ok());
    }

    #[test]
    fn test_tool_event_overflow_truncation() {
        let text_short = "short output";
        assert_eq!(sanitize_overflow_text(Some(text_short), 100), Some(text_short.into()));

        let text_huge = "a".repeat(100_000);
        let sanitized = sanitize_overflow_text(Some(&text_huge), 1000).unwrap();
        assert!(sanitized.contains("输出内容过长"));
        assert!(sanitized.len() < 2000);
    }

    #[test]
    fn test_queued_message_isolation_and_atomic_pop_resequence() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let s = create_session(&conn, "D:/ws", None, "测试排队时序", "confirm").unwrap();

        // 1. 用户发送第 1 条指令
        let m1 = new_message(&conn, &s.id, "user", Some("第一条任务".into()), false).unwrap();
        assert_eq!(m1.seq, 1);
        assert!(!m1.queued);

        // 2. 模拟 Run 正在执行中，插入 Assistant 步骤 2
        let m2 = new_message(&conn, &s.id, "assistant", Some("正在执行步骤1".into()), false).unwrap();
        assert_eq!(m2.seq, 2);

        // 3. 用户在 Run 执行期间发送一条排队消息（queued = true）
        let q1 = new_message_with_attachments(&conn, &s.id, "user", Some("排队指令".into()), None, true, None).unwrap();
        // 关键断言：排队消息初始 seq 必须为 0，不能占用 3！
        assert_eq!(q1.seq, 0);
        assert!(q1.queued);

        // 4. Run 继续执行步骤 3，序号顺接 3
        let m3 = new_message(&conn, &s.id, "assistant", Some("完成步骤1".into()), false).unwrap();
        assert_eq!(m3.seq, 3);

        // 5. 验证 get_messages 绝对不可见排队消息
        let visible_msgs = get_messages(&conn, &s.id, None, 100).unwrap();
        assert_eq!(visible_msgs.len(), 3);
        assert_eq!(visible_msgs.iter().map(|m| m.seq).collect::<Vec<_>>(), vec![1, 2, 3]);

        let queued_list = list_queued(&conn, &s.id).unwrap();
        assert_eq!(queued_list.len(), 1);
        assert_eq!(queued_list[0].id, q1.id);

        // 6. Run 结案后，调度器调用 pop_queued 原子提取并转正
        let popped = pop_queued(&conn, &s.id).unwrap().expect("should have queued msg");
        assert_eq!(popped.id, q1.id);
        assert!(!popped.queued);
        // 关键断言：出队后原子获得最大合法序号 4！
        assert_eq!(popped.seq, 4);

        // 7. 转正后进入正式可见消息流
        let updated_msgs = get_messages(&conn, &s.id, None, 100).unwrap();
        assert_eq!(updated_msgs.len(), 4);
        assert_eq!(updated_msgs.iter().map(|m| m.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!(updated_msgs.last().unwrap().id, q1.id);

        // 8. 队列为空
        assert!(pop_queued(&conn, &s.id).unwrap().is_none());
    }
}

pub fn remove_project(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("UPDATE sessions SET project_id = NULL WHERE project_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM project_links WHERE project_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM projects WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_project_pinned(conn: &Connection, id: &str, pinned: bool) -> Result<(), String> {
    let affected = conn
        .execute(
            "UPDATE projects SET pinned = ?2 WHERE id = ?1",
            params![id, pinned as i64],
        )
        .map_err(|e| e.to_string())?;
    if affected == 0 {
        return Err("项目不存在".to_string());
    }
    Ok(())
}

// ---------- project links（关联项目） ----------

fn row_to_link(r: &rusqlite::Row) -> rusqlite::Result<ProjectLink> {
    Ok(ProjectLink {
        id: r.get(0)?,
        project_id: r.get(1)?,
        path: r.get(2)?,
        description: r.get(3)?,
        created_at: r.get(4)?,
    })
}

const LINK_COLS: &str = "id, project_id, path, description, created_at";

pub fn list_project_links(conn: &Connection, project_id: &str) -> Result<Vec<ProjectLink>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {LINK_COLS} FROM project_links WHERE project_id = ?1 ORDER BY created_at ASC, rowid ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![project_id], row_to_link)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_project_link(conn: &Connection, id: &str) -> Result<Option<ProjectLink>, String> {
    conn.query_row(
        &format!("SELECT {LINK_COLS} FROM project_links WHERE id = ?1"),
        params![id],
        row_to_link,
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub fn add_project_link(
    conn: &Connection,
    project_id: &str,
    path: &str,
    description: &str,
) -> Result<ProjectLink, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("关联目录不能为空".into());
    }
    let proj = get_project(conn, project_id)?.ok_or("项目不存在")?;
    // 同一项目下同一目录不可重复关联；也不允许关联自身目录
    if let Some(self_path) = proj.path {
        if same_path(&self_path, path) {
            return Err("不能关联项目自身的目录".into());
        }
    }
    if list_project_links(conn, project_id)?
        .iter()
        .any(|l| same_path(&l.path, path))
    {
        return Err("该目录已关联".into());
    }
    let l = ProjectLink {
        id: uuid::Uuid::new_v4().to_string(),
        project_id: project_id.to_string(),
        path: path.to_string(),
        description: description.trim().to_string(),
        created_at: now(),
    };
    conn.execute(
        "INSERT INTO project_links(id, project_id, path, description, created_at) VALUES(?1,?2,?3,?4,?5)",
        params![l.id, l.project_id, l.path, l.description, l.created_at],
    )
    .map_err(|e| e.to_string())?;
    Ok(l)
}

/// 更新关联条目（目录与说明均整体替换）
pub fn update_project_link(
    conn: &Connection,
    id: &str,
    path: &str,
    description: &str,
) -> Result<ProjectLink, String> {
    let old = get_project_link(conn, id)?.ok_or("关联条目不存在")?;
    let path = path.trim();
    if path.is_empty() {
        return Err("关联目录不能为空".into());
    }
    if let Some(self_path) = get_project(conn, &old.project_id)?.and_then(|p| p.path) {
        if same_path(&self_path, path) {
            return Err("不能关联项目自身的目录".into());
        }
    }
    if list_project_links(conn, &old.project_id)?
        .iter()
        .any(|l| l.id != old.id && same_path(&l.path, path))
    {
        return Err("该目录已关联".into());
    }
    conn.execute(
        "UPDATE project_links SET path = ?2, description = ?3 WHERE id = ?1",
        params![id, path, description.trim()],
    )
    .map_err(|e| e.to_string())?;
    get_project_link(conn, id)?.ok_or_else(|| "关联条目不存在".to_string())
}

pub fn delete_project_link(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM project_links WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- sessions ----------

fn row_to_session(r: &rusqlite::Row) -> rusqlite::Result<Session> {
    let tt = r.get::<_, Option<i64>>(36)?.map(|v| v as u64);
    let pt = r.get::<_, Option<i64>>(37)?.map(|v| v as u64);
    let ct = r.get::<_, Option<i64>>(38)?.map(|v| v as u64);
    let cached = r.get::<_, Option<i64>>(39)?.map(|v| v as u64);
    let cache_hit_rate = if let (Some(p), Some(c)) = (pt, cached) {
        if p > 0 {
            Some((((c as f64 / p as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0))
        } else {
            Some(0.0)
        }
    } else {
        Some(0.0)
    };

    Ok(Session {
        id: r.get(0)?,
        title: r.get(1)?,
        workspace_path: r.get(2)?,
        access_mode: r.get(3)?,
        project_id: r.get(4)?,
        status: r.get(5)?,
        last_message_at: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        is_temp: r.get::<_, i64>(9)? != 0,
        temp_code: r.get(10)?,
        temp_root: r.get(11)?,
        source_workspace: r.get(12)?,
        merged_seq: r.get(13)?,
        merged_pending: r.get::<_, i64>(14)? != 0,
        total_tokens: tt,
        prompt_tokens: pt,
        completion_tokens: ct,
        cached_tokens: cached,
        cache_hit_rate,
        parent_session_id: r.get(15)?,
        session_type: r.get::<_, Option<String>>(16)?.unwrap_or_else(|| "main".into()),
        subagent_role: r.get(17)?,
        subagent_task: r.get(18)?,
        context_token_limit: r.get::<_, Option<i64>>(19).ok().flatten().map(|v| v as usize),
        last_reported_msg_id: r.get(20)?,
        auto_report: r.get::<_, Option<i64>>(21)?.map(|v| v != 0),
        trigger_tool_event_id: r.get(22)?,
        provider_id: r.get(23)?,
        model_id: r.get(24)?,
        dispatch_rule: r.get(25)?,
        image_provider_id: r.get(26)?,
        image_model_id: r.get(27)?,
        vision_provider_id: r.get(28)?,
        vision_model_id: r.get(29)?,
        decision_provider_id: r.get(30)?,
        decision_model_id: r.get(31)?,
        forked_from_session_id: r.get(32)?,
        forked_from_message_id: r.get(33)?,
        reasoning_effort: r.get(34)?,
        max_steps: r.get::<_, Option<i64>>(35).ok().flatten().map(|v| v as u32),
        last_run_status: r.get(40)?,
        // 派生字段：由 enrich_session_subagent_status 在 IPC 出口填充，DB 读取恒为 None
        subagent_status_code: None,
        subagent_status_label: None,
        subagent_delivered: None,
        msg_count: r.get::<_, Option<i64>>(41)?.unwrap_or(0),
        tool_event_count: r.get::<_, Option<i64>>(42)?.unwrap_or(0),
        last_preview: r.get(43)?,
        storage_state: r.get::<_, Option<String>>(44)?.unwrap_or_else(|| "hot".into()),
        bundle_bytes: r.get::<_, Option<i64>>(45)?.unwrap_or(0),
        schema_version: r.get::<_, Option<i64>>(46)?.unwrap_or(1),
        logical_deleted_at: r.get(47)?,
        unread_kind: r.get(48)?,
    })
}

const SESSION_COLS: &str =
    "id, title, workspace_path, access_mode, project_id, status, last_message_at, created_at, updated_at, \
     is_temp, temp_code, temp_root, source_workspace, merged_seq, merged_pending, \
     parent_session_id, session_type, subagent_role, subagent_task, context_token_limit, \
     last_reported_msg_id, auto_report, trigger_tool_event_id, provider_id, model_id, \
     dispatch_rule, image_provider_id, image_model_id, vision_provider_id, vision_model_id, \
     decision_provider_id, decision_model_id, \
     forked_from_session_id, forked_from_message_id, reasoning_effort, max_steps, \
     total_tokens, prompt_tokens, completion_tokens, cached_tokens, last_run_status, \
     msg_count, tool_event_count, last_preview, storage_state, bundle_bytes, schema_version, logical_deleted_at, \
     unread_kind";

pub fn get_session(conn: &Connection, id: &str) -> Result<Option<Session>, String> {
    conn.query_row(
        &format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1"),
        params![id],
        row_to_session,
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub fn list_sessions(conn: &Connection, status: &str) -> Result<Vec<Session>, String> {
    // 阶段2 首屏改造：只读 sessions 轻量元数据（msg_count/last_preview 为增量维护列），
    // 排序走覆盖索引 idx_sessions_status_lastmsg(status, last_message_at DESC, id DESC)，
    // 彻底移除对 messages 的跨表聚合（实测 10 万行场景 95.2ms → 0.1ms 级）。
    if status == "all" {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {SESSION_COLS} FROM sessions WHERE (parent_session_id IS NULL OR parent_session_id = '') ORDER BY last_message_at DESC, id DESC"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], row_to_session)
            .map_err(|e| e.to_string())?;
        return rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string());
    }
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions WHERE status = ?1 AND (parent_session_id IS NULL OR parent_session_id = '') ORDER BY last_message_at DESC, id DESC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![status], row_to_session)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 子任务列表专用轻量投影列（2026-12-04 列表减负）。
///
/// 背景：`selectSession` 会并发拉取协作者/子进程/子 Agent 三份列表，
/// 原实现走 `SESSION_COLS` 全部 47 列，且三路重复查询同一批子会话 → 含子任务
/// 的会话切换时串行开销可观。子任务列表只用于侧栏/面板展示与运行态判定，
/// 不需要 workspace_path / 各类模型配置 / 分叉溯源等重字段。
///
/// ⚠️ 行解析必须使用 `row_to_session_summary`，两个投影不可混用。
/// `workspace_path` / `project_id` 必须保留：`enrich_session_subagent_status` 依赖
/// `workspace_path` 定位子任务报告文件（子任务可能落在项目外目录）。
pub const SESSION_SUMMARY_COLS: &str =
    "id, title, session_type, subagent_role, subagent_task, status, parent_session_id, \
     last_message_at, created_at, updated_at, last_run_status, \
     total_tokens, prompt_tokens, completion_tokens, cached_tokens, \
     is_temp, temp_code, context_token_limit, max_steps, msg_count, last_preview, storage_state, \
     last_reported_msg_id, auto_report, trigger_tool_event_id, reasoning_effort, \
     workspace_path, project_id";

/// `SESSION_SUMMARY_COLS` 对应的行解析器：未查询的重字段一律给默认值。
/// 其中的默认值均为「无副作用」的中性值，不会让前端误判运行态或模型归属。
fn row_to_session_summary(r: &rusqlite::Row) -> rusqlite::Result<Session> {
    let pt = r.get::<_, Option<i64>>(12)?.map(|v| v as u64);
    let cached = r.get::<_, Option<i64>>(14)?.map(|v| v as u64);
    let cache_hit_rate = match (pt, cached) {
        (Some(p), Some(c)) if p > 0 => {
            Some((((c as f64 / p as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0))
        }
        _ => Some(0.0),
    };

    Ok(Session {
        id: r.get(0)?,
        title: r.get(1)?,
        // 只保留展示/派生状态必需的重字段；模型配置与分叉溯源不参与子任务列表采集
        workspace_path: r.get::<_, Option<String>>(26)?.unwrap_or_default(),
        access_mode: None,
        project_id: r.get(27)?,
        status: r.get(5)?,
        last_message_at: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
        is_temp: r.get::<_, Option<i64>>(15)?.unwrap_or(0) != 0,
        temp_code: r.get(16)?,
        temp_root: None,
        source_workspace: None,
        merged_seq: None,
        merged_pending: false,
        total_tokens: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
        prompt_tokens: pt,
        completion_tokens: r.get::<_, Option<i64>>(13)?.map(|v| v as u64),
        cached_tokens: cached,
        cache_hit_rate,
        parent_session_id: r.get(6)?,
        session_type: r.get::<_, Option<String>>(2)?.unwrap_or_else(|| "main".into()),
        subagent_role: r.get(3)?,
        subagent_task: r.get(4)?,
        context_token_limit: r.get::<_, Option<i64>>(17).ok().flatten().map(|v| v as usize),
        last_reported_msg_id: r.get(22)?,
        auto_report: r.get::<_, Option<i64>>(23)?.map(|v| v != 0),
        trigger_tool_event_id: r.get(24)?,
        provider_id: None,
        model_id: None,
        dispatch_rule: None,
        image_provider_id: None,
        image_model_id: None,
        vision_provider_id: None,
        vision_model_id: None,
        decision_provider_id: None,
        decision_model_id: None,
        forked_from_session_id: None,
        forked_from_message_id: None,
        reasoning_effort: r.get(25)?,
        max_steps: r.get::<_, Option<i64>>(18).ok().flatten().map(|v| v as u32),
        last_run_status: r.get(10)?,
        msg_count: r.get::<_, Option<i64>>(19)?.unwrap_or(0),
        tool_event_count: 0,
        last_preview: r.get(20)?,
        storage_state: r.get::<_, Option<String>>(21)?.unwrap_or_else(|| "hot".into()),
        bundle_bytes: 0,
        schema_version: 1,
        logical_deleted_at: None,
        unread_kind: None,
        // 派生状态由应用层 `enrich_session_subagent_status` 后置填充
        subagent_status_code: None,
        subagent_status_label: None,
        subagent_delivered: None,
    })
}

pub fn list_subagents(conn: &Connection, parent_session_id: &str) -> Result<Vec<Session>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions WHERE parent_session_id = ?1 ORDER BY created_at ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![parent_session_id], row_to_session_summary)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 「本轮对话」协同引用解析结果（会话库侧，不跨库）。
#[derive(Debug, Clone, Default)]
pub struct RoundChildRefs {
    /// 本轮工具事件显式派发/交互过的子会话 id（按出现顺序去重）
    pub child_ids: Vec<String>,
    /// 本轮起点时间戳：run 内最早消息时间；无 run 时取最后一条真实 user 消息时间
    pub round_start_at: Option<String>,
}

/// 从**会话专属库**（messages / tool_events）解析「本轮对话」引用的子会话 id。
///
/// ⚠️ 本函数只读 messages / tool_events 两张表，**必须通过 `AppState::with_session_db` 调用**；
/// `sessions` 表在 catalog 库，归属校验与兜底筛选请用 [`resolve_round_children_in_catalog`]。
///
/// 历史 bug 根因：`wait_subagents` 缺省取 `list_subagents(parent)` 全量历史子会话，
/// 于是「本轮等待」把前几轮子任务的报告一并汇聚出来（`{id}_report.md` 永不清理、永久有效）。
///
/// 口径：`current_event_id` → 其所属消息的 `run_id` 圈定本轮全部消息 → 从这些消息的
/// 协同类工具事件（spawn / resume / reject）中收集 `subprocess_id` 列与 params 内的
/// `subagent_id` / `subprocess_id` / `subagent_ids[]` / `subprocess_ids[]`。
pub fn round_child_refs(
    conn: &Connection,
    parent_session_id: &str,
    current_event_id: Option<&str>,
) -> Result<RoundChildRefs, String> {
    fn push_unique(ids: &mut Vec<String>, cand: &str) {
        let t = cand.trim();
        if !t.is_empty() && !ids.iter().any(|x| x == t) {
            ids.push(t.to_string());
        }
    }

    // 1. 锚定本轮：优先用当前工具事件所属消息的 run_id
    let run_id: Option<String> = current_event_id.and_then(|eid| {
        conn.query_row(
            "SELECT m.run_id FROM tool_events te JOIN messages m ON m.id = te.message_id WHERE te.id = ?1",
            params![eid],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|r| !r.trim().is_empty())
    });

    let (msg_ids, round_start_at): (Vec<String>, Option<String>) = if let Some(ref rid) = run_id {
        let mut stmt = conn
            .prepare("SELECT id, created_at FROM messages WHERE session_id = ?1 AND run_id = ?2 ORDER BY seq ASC")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![parent_session_id, rid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let start = rows.iter().map(|(_, ts)| ts.clone()).min();
        (rows.into_iter().map(|(id, _)| id).collect(), start)
    } else {
        // 老库 / 非 run 上下文兜底：最后一条真实 user 消息之后即为本轮
        let last_user_ts: Option<String> = conn
            .query_row(
                "SELECT MAX(created_at) FROM messages WHERE session_id = ?1 AND role = 'user' AND queued = 0",
                params![parent_session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();
        let mut stmt = conn
            .prepare(
                "SELECT id FROM messages WHERE session_id = ?1 \
                 AND seq > COALESCE((SELECT MAX(seq) FROM messages WHERE session_id = ?1 AND role = 'user' AND queued = 0), -1) \
                 ORDER BY seq ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![parent_session_id], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        (rows, last_user_ts)
    };

    // 2. 从本轮消息的协同类工具事件中提取子会话 id
    let mut ids: Vec<String> = Vec::new();
    let events_map = tool_events_for_batch(conn, &msg_ids)?;
    for (_, evs) in events_map {
        for te in evs {
            if !matches!(
                te.tool_name.as_str(),
                "spawn_subagent"
                    | "spawn_subprocess"
                    | "resume_subagent"
                    | "resume_subprocess"
                    | "reject_subagent"
                    | "reject_subprocess"
            ) {
                continue;
            }
            if let Some(sid) = te.subprocess_id.as_deref() {
                push_unique(&mut ids, sid);
            }
            for key in ["subagent_id", "subprocess_id"] {
                if let Some(v) = te.params.get(key).and_then(|v| v.as_str()) {
                    push_unique(&mut ids, v);
                }
            }
            for key in ["subagent_ids", "subprocess_ids"] {
                if let Some(arr) = te.params.get(key).and_then(|v| v.as_array()) {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            push_unique(&mut ids, s);
                        }
                    }
                }
            }
        }
    }

    Ok(RoundChildRefs { child_ids: ids, round_start_at })
}

/// 在**catalog 库**（sessions 表）上完成本轮目标集的归属校验与兜底筛选。
///
/// - `candidates` 非空：逐个校验 `parent_session_id` 归属，只保留确实挂在当前父会话下的子会话；
/// - `candidates` 为空（本轮无任何协同事件）：兜底为「本轮起点之后创建且尚未收敛」的子会话，
///   绝不再回退到全量历史。
pub fn resolve_round_children_in_catalog(
    conn: &Connection,
    parent_session_id: &str,
    candidates: &[String],
    round_start_at: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    if !candidates.is_empty() {
        for id in candidates {
            let ok = conn
                .query_row(
                    "SELECT 1 FROM sessions WHERE id = ?1 AND parent_session_id = ?2",
                    params![id.as_str(), parent_session_id],
                    |_| Ok(()),
                )
                .is_ok();
            if ok && !out.iter().any(|x| x == id) {
                out.push(id.clone());
            }
        }
        return Ok(out);
    }

    let mut stmt = conn
        .prepare(
            "SELECT id FROM sessions WHERE parent_session_id = ?1 \
             AND session_type IN ('subprocess', 'subagent') \
             AND (?2 IS NOT NULL OR status NOT IN ('completed', 'cancelled', 'failed', 'interrupted', 'stopped')) \
             AND (?2 IS NULL OR created_at >= ?2) \
             ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![parent_session_id, round_start_at], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    for r in rows {
        let id = r.map_err(|e| e.to_string())?;
        if !out.iter().any(|x| x == &id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// 统计指定父会话下「真正并行运行中」的子会话数量。
///
/// 口径严格性说明（对齐 list_collaborators / list_subprocesses 的类型过滤约定）：
/// 1. 类型过滤：仅 subprocess / subagent，排除 collaborator（常驻协作者不占并行槽位）；
/// 2. 终态排除：completed / cancelled / failed / interrupted / stopped 一律不占坑；
/// 3. 按 parent_session_id 隔离：主任务与子任务体系天然互不影响。
pub fn count_parallel_children(conn: &Connection, parent_session_id: &str) -> Result<usize, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM sessions \
         WHERE parent_session_id = ?1 \
           AND session_type IN ('subprocess', 'subagent') \
           AND status NOT IN ('completed', 'cancelled', 'failed', 'interrupted', 'stopped')",
        params![parent_session_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n as usize)
    .map_err(|e| e.to_string())
}

pub fn list_collaborators(conn: &Connection, parent_session_id: &str) -> Result<Vec<Session>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions WHERE parent_session_id = ?1 AND session_type = 'collaborator' ORDER BY created_at ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![parent_session_id], row_to_session_summary)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn list_subprocesses(conn: &Connection, parent_session_id: &str) -> Result<Vec<Session>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions WHERE parent_session_id = ?1 AND session_type IN ('subprocess', 'subagent') ORDER BY created_at ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![parent_session_id], row_to_session_summary)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 查询父会话下的所有衍生子会话（包含 subprocess、subagent、collaborator）。
/// 走轻量投影，供前端一次拉取后按 `session_type` 分桶，替代原先三路重复查询。
pub fn list_all_child_sessions(conn: &Connection, parent_session_id: &str) -> Result<Vec<Session>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions WHERE parent_session_id = ?1 ORDER BY created_at ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![parent_session_id], row_to_session_summary)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}


pub fn update_collaborator_watermark(
    conn: &Connection,
    collaborator_id: &str,
    last_reported_msg_id: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET last_reported_msg_id = ?2, updated_at = ?3 WHERE id = ?1",
        params![collaborator_id, last_reported_msg_id, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_collaborator_auto_report(
    conn: &Connection,
    collaborator_id: &str,
    auto_report: bool,
) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET auto_report = ?2, updated_at = ?3 WHERE id = ?1",
        params![collaborator_id, if auto_report { 1 } else { 0 }, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn create_session(
    conn: &Connection,
    workspace_path: &str,
    project_id: Option<&str>,
    title: &str,
    access_mode: &str,
) -> Result<Session, String> {
    create_session_with_models(
        conn,
        workspace_path,
        project_id,
        title,
        access_mode,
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
}

pub fn create_session_with_models(
    conn: &Connection,
    workspace_path: &str,
    project_id: Option<&str>,
    title: &str,
    access_mode: &str,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    image_provider_id: Option<&str>,
    image_model_id: Option<&str>,
    vision_provider_id: Option<&str>,
    vision_model_id: Option<&str>,
    decision_provider_id: Option<&str>,
    decision_model_id: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    let s = Session {
        id: uuid::Uuid::new_v4().simple().to_string(),
        title: title.to_string(),
        workspace_path: workspace_path.to_string(),
        // 访问模式为会话级：创建时必须给定具体值（由前端按“上一条对话”继承或传默认值）
        access_mode: Some(normalize_access_mode(access_mode)),
        project_id: project_id.map(|s| s.to_string()),
        status: "active".into(),
        last_message_at: Some(t.clone()),
        created_at: t.clone(),
        updated_at: t,
        is_temp: false,
        temp_code: None,
        temp_root: None,
        source_workspace: None,
        merged_seq: None,
        merged_pending: false,
        total_tokens: Some(0),
        prompt_tokens: Some(0),
        completion_tokens: Some(0),
        cached_tokens: Some(0),
        cache_hit_rate: Some(0.0),
        parent_session_id: None,
        session_type: "main".into(),
        subagent_role: None,
        subagent_task: None,
        context_token_limit: None,
        last_reported_msg_id: None,
        auto_report: None,
        trigger_tool_event_id: None,
        provider_id: provider_id.map(|s| s.to_string()),
        model_id: model_id.map(|s| s.to_string()),
        dispatch_rule: None,
        image_provider_id: image_provider_id.map(|s| s.to_string()),
        image_model_id: image_model_id.map(|s| s.to_string()),
        vision_provider_id: vision_provider_id.map(|s| s.to_string()),
        vision_model_id: vision_model_id.map(|s| s.to_string()),
        decision_provider_id: decision_provider_id.map(|s| s.to_string()),
        decision_model_id: decision_model_id.map(|s| s.to_string()),
        forked_from_session_id: None,
        forked_from_message_id: None,
        reasoning_effort: reasoning_effort.map(|s| s.to_string()),
        last_run_status: None,
        subagent_status_code: None,
        subagent_status_label: None,
        subagent_delivered: None,
        max_steps: None,
        msg_count: 0,
        tool_event_count: 0,
        last_preview: None,
        storage_state: "hot".into(),
        bundle_bytes: 0,
        schema_version: 1,
        logical_deleted_at: None,
        unread_kind: None,
    };
    conn.execute(
        "INSERT INTO sessions(
            id, title, workspace_path, access_mode, project_id, status, 
            last_message_at, created_at, updated_at, 
            parent_session_id, session_type, subagent_role, subagent_task,
            last_reported_msg_id, auto_report,
            provider_id, model_id,
            image_provider_id, image_model_id, vision_provider_id, vision_model_id,
            decision_provider_id, decision_model_id,
            reasoning_effort
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,NULL,'main',NULL,NULL,NULL,NULL,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        params![
            s.id,
            s.title,
            s.workspace_path,
            s.access_mode,
            s.project_id,
            s.status,
            s.last_message_at,
            s.created_at,
            s.updated_at,
            s.provider_id,
            s.model_id,
            s.image_provider_id,
            s.image_model_id,
            s.vision_provider_id,
            s.vision_model_id,
            s.decision_provider_id,
            s.decision_model_id,
            s.reasoning_effort,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(s)
}

pub fn create_collaborator_session(
    conn: &Connection,
    parent_session_id: &str,
    role: &str,
    title: &str,
    task: &str,
    dispatch_rule: Option<&str>,
    workspace_path: &str,
    access_mode: Option<&str>,
    project_id: Option<&str>,
    auto_report: bool,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    image_provider_id: Option<&str>,
    image_model_id: Option<&str>,
    vision_provider_id: Option<&str>,
    vision_model_id: Option<&str>,
    decision_provider_id: Option<&str>,
    decision_model_id: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    let norm_mode = access_mode.map(normalize_access_mode).unwrap_or_else(|| "confirm".into());
    let s = Session {
        id: uuid::Uuid::new_v4().simple().to_string(),
        title: title.to_string(),
        workspace_path: workspace_path.to_string(),
        access_mode: Some(norm_mode),
        project_id: project_id.map(|s| s.to_string()),
        status: "active".into(),
        last_message_at: Some(t.clone()),
        created_at: t.clone(),
        updated_at: t,
        is_temp: false,
        temp_code: None,
        temp_root: None,
        source_workspace: None,
        merged_seq: None,
        merged_pending: false,
        total_tokens: Some(0),
        prompt_tokens: Some(0),
        completion_tokens: Some(0),
        cached_tokens: Some(0),
        cache_hit_rate: Some(0.0),
        parent_session_id: Some(parent_session_id.to_string()),
        session_type: "collaborator".into(),
        subagent_role: Some(role.to_string()),
        subagent_task: Some(task.to_string()),
        context_token_limit: None,
        last_reported_msg_id: None,
        auto_report: Some(auto_report),
        trigger_tool_event_id: None,
        provider_id: provider_id.map(|s| s.to_string()),
        model_id: model_id.map(|s| s.to_string()),
        dispatch_rule: dispatch_rule.map(|s| s.to_string()),
        image_provider_id: image_provider_id.map(|s| s.to_string()),
        image_model_id: image_model_id.map(|s| s.to_string()),
        vision_provider_id: vision_provider_id.map(|s| s.to_string()),
        vision_model_id: vision_model_id.map(|s| s.to_string()),
        decision_provider_id: decision_provider_id.map(|s| s.to_string()),
        decision_model_id: decision_model_id.map(|s| s.to_string()),
        forked_from_session_id: None,
        forked_from_message_id: None,
        reasoning_effort: None,
        last_run_status: None,
        subagent_status_code: None,
        subagent_status_label: None,
        subagent_delivered: None,
        max_steps: None,
        msg_count: 0,
        tool_event_count: 0,
        last_preview: None,
        storage_state: "hot".into(),
        bundle_bytes: 0,
        schema_version: 1,
        logical_deleted_at: None,
        unread_kind: None,
    };
    conn.execute(
        "INSERT INTO sessions(
            id, title, workspace_path, access_mode, project_id, status, 
            last_message_at, created_at, updated_at, 
            parent_session_id, session_type, subagent_role, subagent_task,
            last_reported_msg_id, auto_report, provider_id, model_id,
            dispatch_rule, image_provider_id, image_model_id,
            vision_provider_id, vision_model_id,
            decision_provider_id, decision_model_id
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'collaborator',?11,?12,NULL,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
        params![
            s.id,
            s.title,
            s.workspace_path,
            s.access_mode,
            s.project_id,
            s.status,
            s.last_message_at,
            s.created_at,
            s.updated_at,
            s.parent_session_id,
            s.subagent_role,
            s.subagent_task,
            if auto_report { 1 } else { 0 },
            s.provider_id,
            s.model_id,
            s.dispatch_rule,
            s.image_provider_id,
            s.image_model_id,
            s.vision_provider_id,
            s.vision_model_id,
            s.decision_provider_id,
            s.decision_model_id,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(s)
}

pub fn update_collaborator_session(
    conn: &Connection,
    collaborator_id: &str,
    title: &str,
    role: &str,
    task: &str,
    dispatch_rule: Option<&str>,
    workspace_path: &str,
    auto_report: bool,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    image_provider_id: Option<&str>,
    image_model_id: Option<&str>,
    vision_provider_id: Option<&str>,
    vision_model_id: Option<&str>,
    decision_provider_id: Option<&str>,
    decision_model_id: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    conn.execute(
        "UPDATE sessions SET 
            title = ?1,
            subagent_role = ?2,
            subagent_task = ?3,
            dispatch_rule = ?4,
            workspace_path = ?5,
            auto_report = ?6,
            provider_id = ?7,
            model_id = ?8,
            image_provider_id = ?9,
            image_model_id = ?10,
            vision_provider_id = ?11,
            vision_model_id = ?12,
            decision_provider_id = ?13,
            decision_model_id = ?14,
            updated_at = ?15
         WHERE id = ?16 AND session_type = 'collaborator'",
        params![
            title,
            role,
            task,
            dispatch_rule,
            workspace_path,
            if auto_report { 1 } else { 0 },
            provider_id,
            model_id,
            image_provider_id,
            image_model_id,
            vision_provider_id,
            vision_model_id,
            decision_provider_id,
            decision_model_id,
            t,
            collaborator_id,
        ],
    )
    .map_err(|e| e.to_string())?;

    get_session(conn, collaborator_id)?.ok_or_else(|| "协作者不存在".to_string())
}

pub fn update_session_models(
    conn: &Connection,
    session_id: &str,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    image_provider_id: Option<&str>,
    image_model_id: Option<&str>,
    vision_provider_id: Option<&str>,
    vision_model_id: Option<&str>,
    decision_provider_id: Option<&str>,
    decision_model_id: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    conn.execute(
        "UPDATE sessions SET 
            provider_id = ?1,
            model_id = ?2,
            image_provider_id = ?3,
            image_model_id = ?4,
            vision_provider_id = ?5,
            vision_model_id = ?6,
            decision_provider_id = ?7,
            decision_model_id = ?8,
            updated_at = ?9
         WHERE id = ?10",
        params![
            provider_id,
            model_id,
            image_provider_id,
            image_model_id,
            vision_provider_id,
            vision_model_id,
            decision_provider_id,
            decision_model_id,
            t,
            session_id,
        ],
    )
    .map_err(|e| e.to_string())?;

    get_session(conn, session_id)?.ok_or_else(|| "会话不存在".to_string())
}

pub fn set_session_reasoning_effort(
    conn: &Connection,
    session_id: &str,
    reasoning_effort: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    conn.execute(
        "UPDATE sessions SET reasoning_effort = ?1, updated_at = ?2 WHERE id = ?3",
        params![reasoning_effort, t, session_id],
    )
    .map_err(|e| e.to_string())?;

    get_session(conn, session_id)?.ok_or_else(|| "会话不存在".to_string())
}

pub fn create_subprocess_session(
    conn: &Connection,
    parent_session_id: &str,
    role: &str,
    title: &str,
    task: &str,
    workspace_path: &str,
    access_mode: Option<&str>,
    project_id: Option<&str>,
    trigger_tool_event_id: Option<&str>,
) -> Result<Session, String> {
    let t = now();
    let norm_mode = access_mode.map(normalize_access_mode).unwrap_or_else(|| "confirm".into());
    let parent_session = get_session(conn, parent_session_id).ok().flatten();
    let provider_id = parent_session.as_ref().and_then(|p| p.provider_id.clone());
    let model_id = parent_session.as_ref().and_then(|p| p.model_id.clone());
    let reasoning_effort = parent_session.as_ref().and_then(|p| p.reasoning_effort.clone());
    let image_provider_id = parent_session.as_ref().and_then(|p| p.image_provider_id.clone());
    let image_model_id = parent_session.as_ref().and_then(|p| p.image_model_id.clone());
    let vision_provider_id = parent_session.as_ref().and_then(|p| p.vision_provider_id.clone());
    let vision_model_id = parent_session.as_ref().and_then(|p| p.vision_model_id.clone());
    let decision_provider_id = parent_session.as_ref().and_then(|p| p.decision_provider_id.clone());
    let decision_model_id = parent_session.as_ref().and_then(|p| p.decision_model_id.clone());
    let context_token_limit = parent_session.as_ref().and_then(|p| p.context_token_limit);
    let subtask_max_steps = get_settings(conn)
        .map(|s| s.task_subtask_max_steps)
        .unwrap_or_else(|_| default_task_subtask_max_steps());

    let s = Session {
        id: uuid::Uuid::new_v4().simple().to_string(),
        title: title.to_string(),
        workspace_path: workspace_path.to_string(),
        access_mode: Some(norm_mode),
        project_id: project_id.map(|s| s.to_string()),
        status: "active".into(),
        last_message_at: Some(t.clone()),
        created_at: t.clone(),
        updated_at: t,
        is_temp: false,
        temp_code: None,
        temp_root: None,
        source_workspace: None,
        merged_seq: None,
        merged_pending: false,
        total_tokens: Some(0),
        prompt_tokens: Some(0),
        completion_tokens: Some(0),
        cached_tokens: Some(0),
        cache_hit_rate: Some(0.0),
        parent_session_id: Some(parent_session_id.to_string()),
        session_type: "subprocess".into(),
        subagent_role: Some(role.to_string()),
        subagent_task: Some(task.to_string()),
        context_token_limit,
        last_reported_msg_id: None,
        auto_report: Some(false),
        trigger_tool_event_id: trigger_tool_event_id.map(|s| s.to_string()),
        provider_id,
        model_id,
        dispatch_rule: None,
        image_provider_id,
        image_model_id,
        vision_provider_id,
        vision_model_id,
        decision_provider_id,
        decision_model_id,
        forked_from_session_id: None,
        forked_from_message_id: None,
        reasoning_effort,
        last_run_status: None,
        subagent_status_code: None,
        subagent_status_label: None,
        subagent_delivered: None,
        max_steps: Some(subtask_max_steps),
        msg_count: 0,
        tool_event_count: 0,
        last_preview: None,
        storage_state: "hot".into(),
        bundle_bytes: 0,
        schema_version: 1,
        logical_deleted_at: None,
        unread_kind: None,
    };
    conn.execute(
        "INSERT INTO sessions(
            id, title, workspace_path, access_mode, project_id, status, 
            last_message_at, created_at, updated_at, 
            parent_session_id, session_type, subagent_role, subagent_task,
            last_reported_msg_id, auto_report, trigger_tool_event_id,
            provider_id, model_id, reasoning_effort,
            image_provider_id, image_model_id,
            vision_provider_id, vision_model_id,
            decision_provider_id, decision_model_id,
            context_token_limit, max_steps
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'subprocess',?11,?12,NULL,0,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            s.id,
            s.title,
            s.workspace_path,
            s.access_mode,
            s.project_id,
            s.status,
            s.last_message_at,
            s.created_at,
            s.updated_at,
            s.parent_session_id,
            s.subagent_role,
            s.subagent_task,
            s.trigger_tool_event_id,
            s.provider_id,
            s.model_id,
            s.reasoning_effort,
            s.image_provider_id,
            s.image_model_id,
            s.vision_provider_id,
            s.vision_model_id,
            s.decision_provider_id,
            s.decision_model_id,
            s.context_token_limit,
            s.max_steps.map(|v| v as i64),
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(s)
}

pub fn create_subagent_session(
    conn: &Connection,
    parent_session_id: &str,
    role: &str,
    title: &str,
    task: &str,
    workspace_path: &str,
    access_mode: Option<&str>,
    project_id: Option<&str>,
    trigger_tool_event_id: Option<&str>,
) -> Result<Session, String> {
    create_subprocess_session(
        conn,
        parent_session_id,
        role,
        title,
        task,
        workspace_path,
        access_mode,
        project_id,
        trigger_tool_event_id,
    )
}

pub fn fork_session_at_message(
    conn: &Connection,
    source_session_id: &str,
    target_message_id: &str,
    new_title: Option<&str>,
    include_target: bool,
) -> Result<Session, String> {
    let source_session = get_session(conn, source_session_id)?
        .ok_or_else(|| format!("未找到原会话: {}", source_session_id))?;

    let (target_seq, target_role): (i64, String) = conn
        .query_row(
            "SELECT seq, role FROM messages WHERE id = ?1 AND session_id = ?2",
            params![target_message_id, source_session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("未找到指定消息节点: {}", e))?;

    let max_seq = if !include_target {
        target_seq - 1
    } else if target_role == "assistant" {
        let mut check_seq = target_seq;
        let mut stmt = conn
            .prepare(
                "SELECT seq, role FROM messages WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![source_session_id, target_seq], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            if row.1 == "tool" {
                check_seq = row.0;
            } else {
                break;
            }
        }
        check_seq
    } else {
        target_seq
    };

    let title = if let Some(t) = new_title.filter(|s| !s.trim().is_empty()) {
        t.trim().to_string()
    } else {
        format!("[分支] {}", source_session.title)
    };

    let new_session_id = uuid::Uuid::new_v4().simple().to_string();
    let now_str = now();

    let ws_path = if source_session.is_temp {
        source_session
            .source_workspace
            .clone()
            .unwrap_or_else(|| source_session.workspace_path.clone())
    } else {
        source_session.workspace_path.clone()
    };

    conn.execute(
        "INSERT INTO sessions (
            id, title, workspace_path, access_mode, project_id, status,
            last_message_at, created_at, updated_at, is_temp,
            temp_code, temp_root, source_workspace, merged_seq, merged_pending,
            parent_session_id, session_type, subagent_role, subagent_task,
            context_token_limit, last_reported_msg_id, auto_report,
            trigger_tool_event_id, provider_id, model_id, dispatch_rule,
            image_provider_id, image_model_id, vision_provider_id, vision_model_id,
            decision_provider_id, decision_model_id,
            forked_from_session_id, forked_from_message_id, reasoning_effort, max_steps
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'active',
            ?6, ?6, ?6, 0,
            NULL, NULL, NULL, NULL, 0,
            NULL, 'main', NULL, NULL,
            ?7, NULL, 1,
            NULL, ?8, ?9, NULL,
            ?10, ?11, ?12, ?13,
            ?14, ?15,
            ?16, ?17, ?18, ?19
        )",
        params![
            new_session_id,
            title,
            ws_path,
            source_session.access_mode,
            source_session.project_id,
            now_str,
            source_session.context_token_limit.map(|v| v as i64),
            source_session.provider_id,
            source_session.model_id,
            source_session.image_provider_id,
            source_session.image_model_id,
            source_session.vision_provider_id,
            source_session.vision_model_id,
            source_session.decision_provider_id,
            source_session.decision_model_id,
            source_session_id,
            target_message_id,
            source_session.reasoning_effort,
            source_session.max_steps.map(|v| v as i64),
        ],
    )
    .map_err(|e| format!("创建分支会话失败: {}", e))?;

    let mut stmt = conn
        .prepare(
            "SELECT id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id,
                    queued, usage_json, created_at, prompt_tokens, completion_tokens,
                    total_tokens, duration_ms, turn_duration_ms, attachments_json,
                    cached_tokens, is_estimated
             FROM messages
             WHERE session_id = ?1 AND seq <= ?2 AND queued = 0
             ORDER BY seq ASC",
        )
        .map_err(|e| e.to_string())?;

    let old_msgs = stmt
        .query_map(params![source_session_id, max_seq], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, Option<i64>>(12)?,
                r.get::<_, Option<i64>>(13)?,
                r.get::<_, Option<i64>>(14)?,
                r.get::<_, Option<i64>>(15)?,
                r.get::<_, Option<String>>(16)?,
                r.get::<_, Option<i64>>(17)?,
                r.get::<_, Option<i64>>(18)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    let mut id_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut new_seq: i64 = 1;

    for old in &old_msgs {
        let old_id = &old.0;
        let new_id = uuid::Uuid::new_v4().to_string();
        id_map.insert(old_id.clone(), new_id.clone());

        conn.execute(
            "INSERT INTO messages (
                id, session_id, run_id, seq, role, content, reasoning,
                tool_calls_json, tool_call_id, queued, usage_json, created_at,
                prompt_tokens, completion_tokens, total_tokens, duration_ms,
                turn_duration_ms, attachments_json, cached_tokens, is_estimated
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20
            )",
            params![
                new_id,
                new_session_id,
                old.1,
                new_seq,
                old.3,
                old.4,
                old.5,
                old.6,
                old.7,
                old.8,
                old.9,
                old.10,
                old.11,
                old.12,
                old.13,
                old.14,
                old.15,
                old.16,
                old.17.unwrap_or(0),
                old.18.unwrap_or(0),
            ],
        )
        .map_err(|e| format!("复制消息失败: {}", e))?;

        new_seq += 1;
    }

    for (old_id, new_id) in &id_map {
        let mut ev_stmt = conn
            .prepare(
                "SELECT tool_name, tool_call_id, params_json, result_text, status,
                        approval_scope, created_at, subprocess_id
                 FROM tool_events WHERE message_id = ?1 ORDER BY rowid ASC",
            )
            .map_err(|e| e.to_string())?;

        let ev_rows = ev_stmt
            .query_map(params![old_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        for ev in ev_rows {
            let new_ev_id = uuid::Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO tool_events (
                    id, message_id, tool_name, tool_call_id, params_json,
                    result_text, status, approval_scope, created_at, subprocess_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    new_ev_id,
                    new_id,
                    ev.0,
                    ev.1,
                    ev.2,
                    ev.3,
                    ev.4,
                    ev.5,
                    ev.6,
                    ev.7,
                ],
            )
            .map_err(|e| format!("复制工具事件失败: {}", e))?;
        }
    }

    let mut comp_stmt = conn
        .prepare(
            "SELECT start_seq, end_seq, summary_markdown, tokens_before, created_at
             FROM session_compactions WHERE session_id = ?1 AND end_seq <= ?2 ORDER BY end_seq ASC",
        )
        .map_err(|e| e.to_string())?;

    let comp_rows = comp_stmt
        .query_map(params![source_session_id, max_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    for c in comp_rows {
        let new_comp_id = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO session_compactions (
                id, session_id, start_seq, end_seq, summary_markdown, tokens_before, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![new_comp_id, new_session_id, c.0, c.1, c.2, c.3, c.4],
        )
        .map_err(|e| format!("复制压缩备忘失败: {}", e))?;
    }

    let mut rules_stmt = conn
        .prepare("SELECT kind, pattern, created_at FROM session_rules_t WHERE session_id = ?1")
        .map_err(|e| e.to_string())?;

    let rule_rows = rules_stmt
        .query_map(params![source_session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    for r in rule_rows {
        let new_rule_id = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO session_rules_t (id, session_id, kind, pattern, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new_rule_id, new_session_id, r.0, r.1, r.2],
        )
        .map_err(|e| format!("复制审批规则失败: {}", e))?;
    }

    get_session(conn, &new_session_id)?.ok_or_else(|| "无法获取新创建的分支会话".to_string())
}

pub fn touch_session(conn: &Connection, id: &str) -> Result<(), String> {
    let t = now();
    conn.execute(
        "UPDATE sessions SET last_message_at = ?2, updated_at = ?2 WHERE id = ?1",
        params![id, t],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn rename_session(conn: &Connection, id: &str, title: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, title, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_session(conn: &Connection, id: &str) -> Result<(), String> {
    // 级联删除其下的子 Agent 会话
    if let Ok(mut stmt) = conn.prepare("SELECT id FROM sessions WHERE parent_session_id = ?1") {
        let sub_ids: Vec<String> = stmt
            .query_map(params![id], |r| r.get(0))
            .ok()
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        for sub_id in sub_ids {
            let _ = delete_session(conn, &sub_id);
        }
    }
    conn.execute("DELETE FROM tool_events WHERE message_id IN (SELECT id FROM messages WHERE session_id = ?1)", params![id]).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM messages WHERE session_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM runs WHERE session_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM session_kv WHERE session_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    // 会话规则随对话删除一并清理（不残留孤儿规则）
    conn.execute("DELETE FROM session_rules_t WHERE session_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    // 会话经验与反思随会话删除一并清理（不残留孤儿经验）
    let _ = conn.execute("DELETE FROM agent_growths WHERE session_id = ?1", params![id]);
    conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_session_status(conn: &Connection, id: &str, status: &str) -> Result<(), String> {
    // 终态硬锁（Terminal Hard-lock）：若当前会话已是 completed 终态，坚决禁止逆向降级冲刷为 cancelled / failed / interrupted
    if status == "cancelled" || status == "failed" || status == "interrupted" {
        let current_status: Option<String> = conn
            .query_row("SELECT status FROM sessions WHERE id = ?1", params![id], |r| r.get(0))
            .ok();
        if current_status.as_deref() == Some("completed") {
            return Ok(());
        }
    }
    conn.execute(
        "UPDATE sessions SET status = ?2 WHERE id = ?1",
        params![id, status],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置会话访问模式：始终写入具体值（confirm / full_access），
/// 拒绝写入 NULL——访问模式为纯会话级，不存在“跟随全局”状态。
pub fn set_session_mode(conn: &Connection, id: &str, mode: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET access_mode = ?2 WHERE id = ?1",
        params![id, normalize_access_mode(mode)],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置会话专属上下文 Token 上限（None 表示清除专属设置，恢复跟随模型与全局默认）
pub fn set_session_context_limit(conn: &Connection, id: &str, limit: Option<usize>) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET context_token_limit = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, limit.map(|v| v as i64), now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置会话专属最大工具步数上限（None 表示清除专属设置，恢复跟随全局默认）
pub fn set_session_max_steps(conn: &Connection, id: &str, max_steps: Option<u32>) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET max_steps = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, max_steps.map(|v| v as i64), now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 标记临时空间会话（workspace_path 已是临时副本路径）
pub fn set_session_temp(conn: &Connection, id: &str, code: &str, root: &str, source_workspace: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET is_temp = 1, temp_code = ?2, temp_root = ?3, source_workspace = ?4, updated_at = ?5 WHERE id = ?1",
        params![id, code, root, source_workspace, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 更新合并状态：merged_seq 记录消息编辑边界（永久生效），merged_pending 表示待清空临时空间（清空时解除）
pub fn set_session_merge_state(conn: &Connection, id: &str, merged_seq: Option<i64>, merged_pending: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET merged_seq = ?2, merged_pending = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, merged_seq, merged_pending as i64, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_session_project(conn: &Connection, id: &str, project_id: Option<&str>) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET project_id = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, project_id, now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_message_tool_call_id(conn: &Connection, id: &str, tool_call_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE messages SET tool_call_id = ?2 WHERE id = ?1",
        params![id, tool_call_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
// ---------- messages ----------

pub fn next_seq(conn: &Connection, session_id: &str) -> Result<i64, String> {
    conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1 AND queued = 0",
        params![session_id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

pub fn insert_message(conn: &Connection, m: &Message) -> Result<(), String> {
    conn.execute(
        "INSERT INTO messages(id, session_id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id, queued, usage_json, created_at, prompt_tokens, completion_tokens, total_tokens, cached_tokens, is_estimated, duration_ms, turn_duration_ms, attachments_json, reverted_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
        params![
            m.id,
            m.session_id,
            m.run_id,
            m.seq,
            m.role,
            m.content,
            m.reasoning,
            m.tool_calls.as_ref().and_then(|v| serde_json::to_string(v).ok()),
            m.tool_call_id,
            m.queued as i64,
            m.usage.as_ref().and_then(|v| serde_json::to_string(v).ok()),
            m.created_at,
            m.prompt_tokens.unwrap_or(0) as i64,
            m.completion_tokens.unwrap_or(0) as i64,
            m.total_tokens.unwrap_or(0) as i64,
            m.cached_tokens.unwrap_or(0) as i64,
            m.is_estimated.unwrap_or(false) as i64,
            m.duration_ms.unwrap_or(0) as i64,
            m.turn_duration_ms.unwrap_or(0) as i64,
            m.attachments.as_ref().and_then(|v| serde_json::to_string(v).ok()),
            m.reverted_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_message_turn_duration(
    conn: &Connection,
    id: &str,
    turn_duration_ms: u64,
) -> Result<(), String> {
    conn.execute(
        "UPDATE messages SET turn_duration_ms = ?2 WHERE id = ?1",
        params![id, turn_duration_ms as i64],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_message_run_id(
    conn: &Connection,
    message_id: &str,
    run_id: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE messages SET run_id = ?2 WHERE id = ?1",
        params![message_id, run_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn new_message(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: Option<String>,
    queued: bool,
) -> Result<Message, String> {
    new_message_with_run(conn, session_id, role, content, queued, None)
}

pub fn new_message_with_attachments(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: Option<String>,
    attachments: Option<Vec<Attachment>>,
    queued: bool,
    run_id: Option<&str>,
) -> Result<Message, String> {
    let seq = if queued {
        0
    } else {
        next_seq(conn, session_id)?
    };
    let m = Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        run_id: run_id.map(|s| s.to_string()),
        seq,
        role: role.to_string(),
        content,
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        queued,
        usage: None,
        created_at: now(),
        tool_events: vec![],
        duration_ms: None,
        turn_duration_ms: None,
        prompt_tokens: None,
        completion_tokens: None,
        total_tokens: None,
        cached_tokens: None,
        is_estimated: None,
        attachments,
        reverted_at: None,
        runtime_anchor: None,
    };
    insert_message(conn, &m)?;
    Ok(m)
}

pub fn new_message_with_run(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: Option<String>,
    queued: bool,
    run_id: Option<&str>,
) -> Result<Message, String> {
    new_message_with_attachments(conn, session_id, role, content, None, queued, run_id)
}

pub fn update_message_content(
    conn: &Connection,
    id: &str,
    content: &str,
    usage: Option<&serde_json::Value>,
) -> Result<(), String> {
    let (pt, ct, tt, cached, dur, is_est) = if let Some(u) = usage {
        let pt = u.get("promptTokens").or_else(|| u.get("prompt_tokens")).or_else(|| u.get("inputEst")).and_then(|v| v.as_u64()).unwrap_or(0);
        let ct = u.get("completionTokens").or_else(|| u.get("completion_tokens")).or_else(|| u.get("outputEst")).and_then(|v| v.as_u64()).unwrap_or(0);
        let tt = u.get("totalTokens").or_else(|| u.get("total_tokens")).and_then(|v| v.as_u64()).unwrap_or(pt + ct);
        let cached = u.get("cachedTokens").or_else(|| u.get("cached_tokens"))
            .or_else(|| u.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")))
            .or_else(|| u.get("prompt_cache_hit_tokens"))
            .or_else(|| u.get("cache_read_input_tokens"))
            .and_then(|v| v.as_u64()).unwrap_or(0);
        let dur = u.get("durationMs").or_else(|| u.get("duration_ms")).and_then(|v| v.as_u64()).unwrap_or(0);
        let is_est = u.get("isEstimated").and_then(|v| v.as_bool()).unwrap_or(false);
        (pt, ct, tt, cached, dur, is_est)
    } else {
        (0, 0, 0, 0, 0, false)
    };
    conn.execute(
        "UPDATE messages SET
            content = ?2,
            usage_json = COALESCE(?3, usage_json),
            prompt_tokens = CASE WHEN ?4 > 0 THEN ?4 ELSE prompt_tokens END,
            completion_tokens = CASE WHEN ?5 > 0 THEN ?5 ELSE completion_tokens END,
            total_tokens = CASE WHEN ?6 > 0 THEN ?6 ELSE total_tokens END,
            cached_tokens = CASE WHEN ?7 > 0 THEN ?7 ELSE cached_tokens END,
            duration_ms = CASE WHEN ?8 > 0 THEN ?8 ELSE duration_ms END,
            is_estimated = CASE WHEN ?9 = 1 THEN 1 ELSE is_estimated END
         WHERE id = ?1",
        params![
            id,
            content,
            usage.and_then(|v| serde_json::to_string(v).ok()),
            pt as i64,
            ct as i64,
            tt as i64,
            cached as i64,
            dur as i64,
            is_est as i64,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 更新消息内容与附件列表（用于编辑重发）
pub fn update_message_content_and_attachments(
    conn: &Connection,
    id: &str,
    content: &str,
    attachments: Option<&[Attachment]>,
) -> Result<(), String> {
    let att_json = attachments.and_then(|v| {
        if v.is_empty() {
            None
        } else {
            serde_json::to_string(v).ok()
        }
    });
    conn.execute(
        "UPDATE messages SET
            content = ?2,
            attachments_json = ?3,
            reverted_at = NULL
         WHERE id = ?1",
        params![id, content, att_json],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 更新 assistant 消息的思考过程（reasoning_content）；仅落库展示，不进入上下文组装
pub fn update_message_reasoning(conn: &Connection, id: &str, reasoning: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE messages SET reasoning = ?2 WHERE id = ?1",
        params![id, reasoning],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_message_tool_calls(
    conn: &Connection,
    id: &str,
    tool_calls: &serde_json::Value,
    content: &str,
    usage: Option<&serde_json::Value>,
) -> Result<(), String> {
    let (pt, ct, tt, cached, dur, is_est) = if let Some(u) = usage {
        let pt = u.get("promptTokens").or_else(|| u.get("prompt_tokens")).or_else(|| u.get("inputEst")).and_then(|v| v.as_u64()).unwrap_or(0);
        let ct = u.get("completionTokens").or_else(|| u.get("completion_tokens")).or_else(|| u.get("outputEst")).and_then(|v| v.as_u64()).unwrap_or(0);
        let tt = u.get("totalTokens").or_else(|| u.get("total_tokens")).and_then(|v| v.as_u64()).unwrap_or(pt + ct);
        let cached = u.get("cachedTokens").or_else(|| u.get("cached_tokens"))
            .or_else(|| u.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")))
            .or_else(|| u.get("prompt_cache_hit_tokens"))
            .or_else(|| u.get("cache_read_input_tokens"))
            .and_then(|v| v.as_u64()).unwrap_or(0);
        let dur = u.get("durationMs").or_else(|| u.get("duration_ms")).and_then(|v| v.as_u64()).unwrap_or(0);
        let is_est = u.get("isEstimated").and_then(|v| v.as_bool()).unwrap_or(false);
        (pt, ct, tt, cached, dur, is_est)
    } else {
        (0, 0, 0, 0, 0, false)
    };
    conn.execute(
        "UPDATE messages SET
            tool_calls_json = ?2,
            content = ?3,
            usage_json = COALESCE(?4, usage_json),
            prompt_tokens = CASE WHEN ?5 > 0 THEN ?5 ELSE prompt_tokens END,
            completion_tokens = CASE WHEN ?6 > 0 THEN ?6 ELSE completion_tokens END,
            total_tokens = CASE WHEN ?7 > 0 THEN ?7 ELSE total_tokens END,
            cached_tokens = CASE WHEN ?8 > 0 THEN ?8 ELSE cached_tokens END,
            duration_ms = CASE WHEN ?9 > 0 THEN ?9 ELSE duration_ms END,
            is_estimated = CASE WHEN ?10 = 1 THEN 1 ELSE is_estimated END
         WHERE id = ?1",
        params![
            id,
            tool_calls.to_string(),
            content,
            usage.and_then(|v| serde_json::to_string(v).ok()),
            pt as i64,
            ct as i64,
            tt as i64,
            cached as i64,
            dur as i64,
            is_est as i64,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 交互轮次语义消息分页：以用户发言 (role = 'user') 为轮次边界加载完整上下文
pub fn get_session_turns(
    conn: &Connection,
    session_id: &str,
    before_seq: Option<i64>,
    turns: u32,
) -> Result<MessagesPage, String> {
    let upper_seq = before_seq.unwrap_or(i64::MAX);
    let turns_limit = if turns == 0 { 2 } else { turns };
    let offset = turns_limit.saturating_sub(1);

    // 寻找第 turns 轮 user 消息的下界 seq
    let min_user_seq: Option<i64> = conn
        .query_row(
            "SELECT seq FROM messages              WHERE session_id = ?1 AND role = 'user' AND seq < ?2 AND queued = 0              ORDER BY seq DESC LIMIT 1 OFFSET ?3",
            params![session_id, upper_seq, offset],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let (lower_seq, has_more) = if let Some(seq) = min_user_seq {
        let more_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND seq < ?2 AND queued = 0)",
                params![session_id, seq],
                |r| r.get(0),
            )
            .unwrap_or(false);
        (seq, more_exists)
    } else {
        (0, false)
    };

    let mut stmt = conn
        .prepare(
            "SELECT id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id,                     queued, usage_json, created_at, prompt_tokens, completion_tokens,                     total_tokens, duration_ms, turn_duration_ms, attachments_json, cached_tokens,                     is_estimated, reverted_at, runtime_anchor              FROM messages              WHERE session_id = ?1 AND seq >= ?2 AND seq < ?3 AND queued = 0              ORDER BY seq ASC",
        )
        .map_err(|e| e.to_string())?;

    let mut msgs: Vec<Message> = stmt
        .query_map(params![session_id, lower_seq, upper_seq], |r| {
            let tc: Option<String> = r.get(6)?;
            let usage: Option<String> = r.get(9)?;
            let pt: Option<i64> = r.get(11)?;
            let ct: Option<i64> = r.get(12)?;
            let tt: Option<i64> = r.get(13)?;
            let dur: Option<i64> = r.get(14)?;
            let turn_dur: Option<i64> = r.get(15)?;
            let att: Option<String> = r.get(16)?;
            let cached: Option<i64> = r.get(17)?;
            let is_est: Option<i64> = r.get(18)?;
            let rev_at: Option<String> = r.get(19)?;
            let rt_anchor: Option<String> = r.get(20)?;
            Ok(Message {
                id: r.get(0)?,
                session_id: session_id.to_string(),
                run_id: r.get(1)?,
                seq: r.get(2)?,
                role: r.get(3)?,
                content: r.get(4)?,
                reasoning: r.get(5)?,
                tool_calls: tc.and_then(|s| serde_json::from_str(&s).ok()),
                tool_call_id: r.get(7)?,
                queued: r.get::<_, i64>(8)? != 0,
                usage: usage.and_then(|s| serde_json::from_str(&s).ok()),
                created_at: r.get(10)?,
                tool_events: vec![],
                duration_ms: dur.map(|v| v as u64),
                turn_duration_ms: turn_dur.map(|v| v as u64),
                prompt_tokens: pt.map(|v| v as u64),
                completion_tokens: ct.map(|v| v as u64),
                total_tokens: tt.map(|v| v as u64),
                cached_tokens: cached.map(|v| v as u64),
                is_estimated: is_est.map(|v| v != 0),
                attachments: att.and_then(|s| serde_json::from_str(&s).ok()),
                reverted_at: rev_at,
                runtime_anchor: rt_anchor,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    let mut events_map = tool_events_for_batch(conn, &ids)?;
    for m in msgs.iter_mut() {
        m.tool_events = events_map.remove(&m.id).unwrap_or_default();
    }

    Ok(MessagesPage {
        messages: msgs,
        has_more,
    })
}

pub fn get_messages(
    conn: &Connection,
    session_id: &str,
    before_seq: Option<i64>,
    limit: i64,
) -> Result<Vec<Message>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id, queued, usage_json, created_at, prompt_tokens, completion_tokens, total_tokens, duration_ms, turn_duration_ms, attachments_json, cached_tokens, is_estimated, reverted_at, runtime_anchor
             FROM messages WHERE session_id = ?1 AND seq < COALESCE(?2, 9223372036854775807) AND queued = 0
             ORDER BY seq DESC LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let mut msgs: Vec<Message> = stmt
        .query_map(params![session_id, before_seq, limit], |r| {
            let tc: Option<String> = r.get(6)?;
            let usage: Option<String> = r.get(9)?;
            let pt: Option<i64> = r.get(11)?;
            let ct: Option<i64> = r.get(12)?;
            let tt: Option<i64> = r.get(13)?;
            let dur: Option<i64> = r.get(14)?;
            let turn_dur: Option<i64> = r.get(15)?;
            let att: Option<String> = r.get(16)?;
            let cached: Option<i64> = r.get(17)?;
            let is_est: Option<i64> = r.get(18)?;
            let rev_at: Option<String> = r.get(19)?;
            let rt_anchor: Option<String> = r.get(20)?;
            Ok(Message {
                id: r.get(0)?,
                session_id: session_id.to_string(),
                run_id: r.get(1)?,
                seq: r.get(2)?,
                role: r.get(3)?,
                content: r.get(4)?,
                reasoning: r.get(5)?,
                tool_calls: tc.and_then(|s| serde_json::from_str(&s).ok()),
                tool_call_id: r.get(7)?,
                queued: r.get::<_, i64>(8)? != 0,
                usage: usage.and_then(|s| serde_json::from_str(&s).ok()),
                created_at: r.get(10)?,
                tool_events: vec![],
                duration_ms: dur.map(|v| v as u64),
                turn_duration_ms: turn_dur.map(|v| v as u64),
                prompt_tokens: pt.map(|v| v as u64),
                completion_tokens: ct.map(|v| v as u64),
                total_tokens: tt.map(|v| v as u64),
                cached_tokens: cached.map(|v| v as u64),
                is_estimated: is_est.map(|v| v != 0),
                attachments: att.and_then(|s| serde_json::from_str(&s).ok()),
                reverted_at: rev_at,
                runtime_anchor: rt_anchor,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    msgs.reverse();

    // 批量加载 tool events 并挂载到对应消息上，彻底消除 N+1 循环查询
    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    let mut events_map = tool_events_for_batch(conn, &ids)?;
    for m in msgs.iter_mut() {
        m.tool_events = events_map.remove(&m.id).unwrap_or_default();
    }
    Ok(msgs)
}

fn tool_events_for_batch(
    conn: &Connection,
    message_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<ToolEvent>>, String> {
    let mut map: std::collections::HashMap<String, Vec<ToolEvent>> = std::collections::HashMap::new();
    if message_ids.is_empty() {
        return Ok(map);
    }

    // 分块查询避免参数过多（每块最多 100 个 ID）
    for chunk in message_ids.chunks(100) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT te.id, te.message_id, te.tool_name, te.tool_call_id, te.params_json, te.result_text, te.status, te.approval_scope, te.created_at, te.subprocess_id,
                    (SELECT reverted_at FROM tool_file_snapshots WHERE tool_event_id = te.id ORDER BY rowid DESC LIMIT 1)
             FROM tool_events te WHERE te.message_id IN ({}) ORDER BY te.rowid ASC",
            placeholders
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                let pj: String = r.get(4)?;
                Ok(ToolEvent {
                    id: r.get(0)?,
                    message_id: r.get(1)?,
                    tool_name: r.get(2)?,
                    tool_call_id: r.get(3)?,
                    params: serde_json::from_str(&pj).unwrap_or(serde_json::Value::Null),
                    result_text: r.get(5)?,
                    status: r.get(6)?,
                    approval_scope: r.get(7)?,
                    created_at: r.get(8)?,
                    subprocess_id: r.get(9)?,
                    reverted_at: r.get(10)?,
                })
            })
            .map_err(|e| e.to_string())?;

        for item in rows {
            let ev = item.map_err(|e| e.to_string())?;
            map.entry(ev.message_id.clone()).or_default().push(ev);
        }
    }
    Ok(map)
}

pub fn all_messages(conn: &Connection, session_id: &str) -> Result<Vec<Message>, String> {
    get_messages(conn, session_id, None, i64::MAX)
}

pub fn delete_messages_after(conn: &Connection, session_id: &str, seq: i64) -> Result<(), String> {
    conn.execute(
        "DELETE FROM tool_file_snapshots WHERE session_id = ?1 AND message_id IN
           (SELECT id FROM messages WHERE session_id = ?1 AND seq > ?2)",
        params![session_id, seq],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM llm_requests WHERE session_id = ?1 AND message_id IN
           (SELECT id FROM messages WHERE session_id = ?1 AND seq > ?2)",
        params![session_id, seq],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM tool_events WHERE message_id IN
           (SELECT id FROM messages WHERE session_id = ?1 AND seq > ?2)",
        params![session_id, seq],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
        params![session_id, seq],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM session_compactions WHERE session_id = ?1 AND end_seq > ?2",
        params![session_id, seq],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn create_session_compaction(conn: &Connection, comp: &SessionCompaction) -> Result<(), String> {
    conn.execute(
        "INSERT INTO session_compactions (id, session_id, start_seq, end_seq, summary_markdown, tokens_before, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            comp.id,
            comp.session_id,
            comp.start_seq,
            comp.end_seq,
            comp.summary_markdown,
            comp.tokens_before as i64,
            comp.created_at
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn list_session_compactions(conn: &Connection, session_id: &str) -> Result<Vec<SessionCompaction>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, start_seq, end_seq, summary_markdown, tokens_before, created_at
             FROM session_compactions
             WHERE session_id = ?1
             ORDER BY start_seq ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            let tb: i64 = r.get(5)?;
            Ok(SessionCompaction {
                id: r.get(0)?,
                session_id: r.get(1)?,
                start_seq: r.get(2)?,
                end_seq: r.get(3)?,
                summary_markdown: r.get(4)?,
                tokens_before: tb.max(0) as usize,
                created_at: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_message(conn: &Connection, id: &str) -> Result<Option<Message>, String> {
    let opt = conn
        .query_row(
            "SELECT id, session_id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id, queued, usage_json, created_at, prompt_tokens, completion_tokens, total_tokens, duration_ms, turn_duration_ms, attachments_json, cached_tokens, is_estimated, reverted_at, runtime_anchor
             FROM messages WHERE id = ?1",
            params![id],
            |r| {
                let tc: Option<String> = r.get(7)?;
                let usage: Option<String> = r.get(10)?;
                let pt: Option<i64> = r.get(12)?;
                let ct: Option<i64> = r.get(13)?;
                let tt: Option<i64> = r.get(14)?;
                let dur: Option<i64> = r.get(15)?;
                let turn_dur: Option<i64> = r.get(16)?;
                let att: Option<String> = r.get(17)?;
                let cached: Option<i64> = r.get(18)?;
                let is_est: Option<i64> = r.get(19)?;
                let rev_at: Option<String> = r.get(20)?;
                let rt_anchor: Option<String> = r.get(21)?;
                Ok(Message {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    run_id: r.get(2)?,
                    seq: r.get(3)?,
                    role: r.get(4)?,
                    content: r.get(5)?,
                    reasoning: r.get(6)?,
                    tool_calls: tc.and_then(|s| serde_json::from_str(&s).ok()),
                    tool_call_id: r.get(8)?,
                    queued: r.get::<_, i64>(9)? != 0,
                    usage: usage.and_then(|s| serde_json::from_str(&s).ok()),
                    created_at: r.get(11)?,
                    tool_events: vec![],
                    duration_ms: dur.map(|v| v as u64),
                    turn_duration_ms: turn_dur.map(|v| v as u64),
                    prompt_tokens: pt.map(|v| v as u64),
                    completion_tokens: ct.map(|v| v as u64),
                    total_tokens: tt.map(|v| v as u64),
                    cached_tokens: cached.map(|v| v as u64),
                    is_estimated: is_est.map(|v| v != 0),
                    attachments: att.and_then(|s| serde_json::from_str(&s).ok()),
                    reverted_at: rev_at,
                    runtime_anchor: rt_anchor,
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(opt)
}

// ---------- 待执行队列 ----------

pub fn list_queued(conn: &Connection, session_id: &str) -> Result<Vec<Message>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id, queued, usage_json, created_at, prompt_tokens, completion_tokens, total_tokens, duration_ms, turn_duration_ms, attachments_json, cached_tokens, is_estimated, reverted_at, runtime_anchor
             FROM messages WHERE session_id = ?1 AND queued = 1 ORDER BY created_at ASC, rowid ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            let tc: Option<String> = r.get(7)?;
            let usage: Option<String> = r.get(10)?;
            let pt: Option<i64> = r.get(12)?;
            let ct: Option<i64> = r.get(13)?;
            let tt: Option<i64> = r.get(14)?;
            let dur: Option<i64> = r.get(15)?;
            let turn_dur: Option<i64> = r.get(16)?;
            let att: Option<String> = r.get(17)?;
            let cached: Option<i64> = r.get(18)?;
            let is_est: Option<i64> = r.get(19)?;
            let rev_at: Option<String> = r.get(20)?;
            let rt_anchor: Option<String> = r.get(21)?;
            Ok(Message {
                id: r.get(0)?,
                session_id: r.get(1)?,
                run_id: r.get(2)?,
                seq: r.get(3)?,
                role: r.get(4)?,
                content: r.get(5)?,
                reasoning: r.get(6)?,
                tool_calls: tc.and_then(|s| serde_json::from_str(&s).ok()),
                tool_call_id: r.get(8)?,
                queued: true,
                usage: usage.and_then(|s| serde_json::from_str(&s).ok()),
                created_at: r.get(11)?,
                tool_events: vec![],
                duration_ms: dur.map(|v| v as u64),
                turn_duration_ms: turn_dur.map(|v| v as u64),
                prompt_tokens: pt.map(|v| v as u64),
                completion_tokens: ct.map(|v| v as u64),
                total_tokens: tt.map(|v| v as u64),
                cached_tokens: cached.map(|v| v as u64),
                is_estimated: is_est.map(|v| v != 0),
                attachments: att.and_then(|s| serde_json::from_str(&s).ok()),
                reverted_at: rev_at,
                runtime_anchor: rt_anchor,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn update_message_runtime_anchor(
    conn: &Connection,
    id: &str,
    anchor: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE messages SET runtime_anchor = ?1 WHERE id = ?2",
        params![anchor, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 取出最早一条排队消息（queued=0 使其进入对话流），返回该消息
pub fn pop_queued(conn: &Connection, session_id: &str) -> Result<Option<Message>, String> {
    let first: Option<String> = conn
        .query_row(
            "SELECT id FROM messages WHERE session_id = ?1 AND queued = 1 ORDER BY created_at ASC, rowid ASC LIMIT 1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(id) = first else { return Ok(None) };
    dequeue_message(conn, &id)
}

pub fn dequeue_message(conn: &Connection, message_id: &str) -> Result<Option<Message>, String> {
    let session_id: Option<String> = conn
        .query_row(
            "SELECT session_id FROM messages WHERE id = ?1 AND queued = 1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let Some(sid) = session_id else { return Ok(None) };
    let new_seq = next_seq(conn, &sid)?;
    let updated_at = now();

    conn.execute(
        "UPDATE messages SET queued = 0, seq = ?2, created_at = ?3 WHERE id = ?1 AND queued = 1",
        params![message_id, new_seq, updated_at],
    )
    .map_err(|e| e.to_string())?;

    get_message(conn, message_id)
}

pub fn remove_queued(conn: &Connection, message_id: &str) -> Result<bool, String> {
    let n = conn
        .execute("DELETE FROM messages WHERE id = ?1 AND queued = 1", params![message_id])
        .map_err(|e| e.to_string())?;
    Ok(n > 0)
}

// ---------- tool events ----------

/// 防止工具执行的超长输出（如数万行终端日志、超大二进制内容）撑爆 SQLite 页面造成剧烈碎片
pub fn sanitize_overflow_text(text: Option<&str>, max_bytes: usize) -> Option<String> {
    text.map(|t| {
        if t.len() > max_bytes {
            let mut end = max_bytes;
            while !t.is_char_boundary(end) && end > 0 {
                end -= 1;
            }
            format!(
                "{}\n\n[...⚠️ 输出内容过长（共 {} 字符），已截断保存前 {} 字符以保护数据库物理空间稳定 ...]",
                &t[..end],
                t.len(),
                end
            )
        } else {
            t.to_string()
        }
    })
}

pub fn insert_tool_event(conn: &Connection, ev: &ToolEvent) -> Result<(), String> {
    let sanitized_result = sanitize_overflow_text(ev.result_text.as_deref(), 65536);
    conn.execute(
        "INSERT INTO tool_events(id, message_id, tool_name, tool_call_id, params_json, result_text, status, approval_scope, created_at, subprocess_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            ev.id,
            ev.message_id,
            ev.tool_name,
            ev.tool_call_id,
            serde_json::to_string(&ev.params).map_err(|e| e.to_string())?,
            sanitized_result.as_deref().or(ev.result_text.as_deref()),
            ev.status,
            ev.approval_scope,
            ev.created_at,
            ev.subprocess_id,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_tool_event(
    conn: &Connection,
    id: &str,
    status: &str,
    result_text: Option<&str>,
    approval_scope: Option<&str>,
) -> Result<(), String> {
    update_tool_event_full(conn, id, status, result_text, approval_scope, None, None)
}

pub fn update_tool_event_full(
    conn: &Connection,
    id: &str,
    status: &str,
    result_text: Option<&str>,
    approval_scope: Option<&str>,
    subprocess_id: Option<&str>,
    params_json: Option<&str>,
) -> Result<(), String> {
    let sanitized_result = sanitize_overflow_text(result_text, 65536);
    conn.execute(
        "UPDATE tool_events SET status = ?2,
            result_text = COALESCE(?3, result_text),
            approval_scope = COALESCE(?4, approval_scope),
            subprocess_id = COALESCE(?5, subprocess_id),
            params_json = COALESCE(?6, params_json)
         WHERE id = ?1",
        params![
            id,
            status,
            sanitized_result.as_deref().or(result_text),
            approval_scope,
            subprocess_id,
            params_json
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn set_tool_event_subprocess_id(
    conn: &Connection,
    id: &str,
    subprocess_id: &str,
    params_json: Option<&str>,
) -> Result<(), String> {
    if let Some(pj) = params_json {
        conn.execute(
            "UPDATE tool_events SET subprocess_id = ?2, params_json = ?3 WHERE id = ?1",
            params![id, subprocess_id, pj],
        )
    } else {
        conn.execute(
            "UPDATE tool_events SET subprocess_id = ?2 WHERE id = ?1",
            params![id, subprocess_id],
        )
    }
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- runs ----------

pub fn create_run(conn: &Connection, session_id: &str, trigger_message_id: Option<&str>) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO runs(id, session_id, trigger_message_id, trigger_type, status, started_at) VALUES(?1,?2,?3,'manual','running',?4)",
        params![id, session_id, trigger_message_id, now()],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "UPDATE sessions SET last_run_status = 'running' WHERE id = ?1",
        params![session_id],
    );
    Ok(id)
}

pub fn finish_run(
    conn: &Connection,
    id: &str,
    status: &str,
    duration_ms: Option<u64>,
    total_tokens: Option<u64>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
) -> Result<(), String> {
    conn.execute(
        "UPDATE runs SET status = ?2, ended_at = ?3, duration_ms = ?4, total_tokens = ?5, prompt_tokens = ?6, completion_tokens = ?7, cached_tokens = ?8 WHERE id = ?1",
        params![
            id,
            status,
            now(),
            duration_ms.map(|v| v as i64),
            total_tokens.map(|v| v as i64),
            prompt_tokens.map(|v| v as i64),
            completion_tokens.map(|v| v as i64),
            cached_tokens.map(|v| v as i64),
        ],
    )
    .map_err(|e| e.to_string())?;

    let session_id: Option<String> = conn
        .query_row("SELECT session_id FROM runs WHERE id = ?1", params![id], |r| r.get(0))
        .optional()
        .unwrap_or(None);

    if let Some(sid) = session_id {
        let _ = conn.execute(
            "UPDATE sessions SET last_run_status = ?2 WHERE id = ?1",
            params![sid, status],
        );
    }
    Ok(())
}

/// 会话退出运行循环时兜底：把该会话残留的 running 状态 run 标记为 interrupted
/// （如 stop 中止任务未走到 finish_run、或异常退出留下的记录），避免状态永远漂在“运行中”
pub fn fail_open_runs(conn: &Connection, session_id: &str) -> Result<(), String> {
    let affected = conn.execute(
        "UPDATE runs SET status = 'interrupted', ended_at = ?2 WHERE session_id = ?1 AND status = 'running'",
        params![session_id, now()],
    )
    .map_err(|e| e.to_string())?;
    if affected > 0 {
        let _ = conn.execute(
            "UPDATE sessions SET last_run_status = 'interrupted' WHERE id = ?1",
            params![session_id],
        );
    }
    Ok(())
}

/// 用户主动中止会话时收尾：把该会话残留的 running 状态 run 标记为 cancelled
pub fn cancel_open_runs(conn: &Connection, session_id: &str) -> Result<(), String> {
    let affected = conn.execute(
        "UPDATE runs SET status = 'cancelled', ended_at = ?2 WHERE session_id = ?1 AND status = 'running'",
        params![session_id, now()],
    )
    .map_err(|e| e.to_string())?;
    if affected > 0 {
        let _ = conn.execute(
            "UPDATE sessions SET last_run_status = 'cancelled' WHERE id = ?1",
            params![session_id],
        );
    }
    Ok(())
}

/// 查询会话最新一次 Run 的运行状态（如 done / interrupted / failed / cancelled / running 等）
pub fn get_last_run_status(conn: &Connection, session_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT status FROM runs WHERE session_id = ?1 ORDER BY started_at DESC LIMIT 1",
        params![session_id],
        |r| r.get(0),
    )
    .ok()
}

/// 会话退出运行或被中止时兜底：把该会话残留的 running / pending_approval 状态 tool_events 标记为 failed
pub fn fail_open_tool_events(conn: &Connection, session_id: &str) -> Result<Vec<ToolEvent>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, message_id, tool_name, tool_call_id, params_json, result_text, status, approval_scope, created_at, subprocess_id
             FROM tool_events
             WHERE message_id IN (SELECT id FROM messages WHERE session_id = ?1)
               AND status IN ('running', 'pending_approval')",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            let pj: String = r.get(4)?;
            Ok(ToolEvent {
                id: r.get(0)?,
                message_id: r.get(1)?,
                tool_name: r.get(2)?,
                tool_call_id: r.get(3)?,
                params: serde_json::from_str(&pj).unwrap_or(serde_json::Value::Null),
                result_text: Some("[任务已终止]".to_string()),
                status: "failed".to_string(),
                approval_scope: r.get(7)?,
                created_at: r.get(8)?,
                subprocess_id: r.get(9)?,
                reverted_at: None,
            })
        })
        .map_err(|e| e.to_string())?;
    let events: Vec<ToolEvent> = rows.filter_map(|r| r.ok()).collect();

    conn.execute(
        "UPDATE tool_events
         SET status = 'failed',
             result_text = COALESCE(result_text, '[任务已终止]')
         WHERE message_id IN (SELECT id FROM messages WHERE session_id = ?1)
           AND status IN ('running', 'pending_approval')",
        params![session_id],
    )
    .map_err(|e| e.to_string())?;

    Ok(events)
}

/// 应用启动时兜底清理：将上一次运行遗留的 running 状态 run 与 tool_events 标记为中断/失败
pub fn cleanup_orphaned_running_states(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE runs SET status = 'interrupted', ended_at = ?1 WHERE status = 'running'",
        params![now()],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "UPDATE sessions SET last_run_status = 'interrupted' WHERE last_run_status = 'running'",
        [],
    );
    conn.execute(
        "UPDATE tool_events SET status = 'failed', result_text = COALESCE(result_text, '[应用重启，未完成的命令已终止]') WHERE status IN ('running', 'pending_approval')",
        [],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "UPDATE long_tasks SET status = 'paused', updated_at = ?1 WHERE status IN ('running', 'planning')",
        params![now()],
    );
    Ok(())
}

/// 获取单个工具事件及其关联的 session_id
pub fn get_tool_event_with_session(conn: &Connection, event_id: &str) -> Result<Option<(ToolEvent, String)>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT te.id, te.message_id, te.tool_name, te.tool_call_id, te.params_json, te.result_text, te.status, te.approval_scope, te.created_at, m.session_id, te.subprocess_id,
                    (SELECT reverted_at FROM tool_file_snapshots WHERE tool_event_id = te.id ORDER BY rowid DESC LIMIT 1)
             FROM tool_events te
             JOIN messages m ON te.message_id = m.id
             WHERE te.id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query_map(params![event_id], |r| {
            let pj: String = r.get(4)?;
            let ev = ToolEvent {
                id: r.get(0)?,
                message_id: r.get(1)?,
                tool_name: r.get(2)?,
                tool_call_id: r.get(3)?,
                params: serde_json::from_str(&pj).unwrap_or(serde_json::Value::Null),
                result_text: r.get(5)?,
                status: r.get(6)?,
                approval_scope: r.get(7)?,
                created_at: r.get(8)?,
                subprocess_id: r.get(10)?,
                reverted_at: r.get(11)?,
            };
            let session_id: String = r.get(9)?;
            Ok((ev, session_id))
        })
        .map_err(|e| e.to_string())?;

    if let Some(r) = rows.next() {
        r.map(Some).map_err(|e| e.to_string())
    } else {
        Ok(None)
    }
}

/// 获取单条消息的 seq
pub fn get_message_seq(conn: &Connection, message_id: &str) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT seq FROM messages WHERE id = ?1",
        params![message_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

/// 获取会话当前轮次（最后一条未撤回且非排队的用户消息）的起始 seq；若无用户消息返回 0
pub fn current_turn_min_seq(conn: &Connection, session_id: &str) -> i64 {
    conn.query_row(
        "SELECT seq FROM messages
         WHERE session_id = ?1 AND role = 'user' AND reverted_at IS NULL AND queued = 0
         ORDER BY seq DESC LIMIT 1",
        params![session_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 查询指定 seq 下界内（默认全会话）最新一条未撤回且成功的 todo 工具事件及其宿主消息 seq
pub fn latest_todo_tool_event(
    conn: &Connection,
    session_id: &str,
    min_seq: Option<i64>,
) -> Result<Option<(ToolEvent, i64)>, String> {
    let min_seq = min_seq.unwrap_or(0);
    let mut stmt = conn
        .prepare(
            "SELECT te.id, te.message_id, te.tool_name, te.tool_call_id, te.params_json, te.result_text, te.status, te.approval_scope, te.created_at, te.subprocess_id,
                    (SELECT reverted_at FROM tool_file_snapshots WHERE tool_event_id = te.id ORDER BY rowid DESC LIMIT 1),
                    m.seq
             FROM tool_events te
             JOIN messages m ON te.message_id = m.id
             WHERE m.session_id = ?1
               AND m.seq >= ?2
               AND m.reverted_at IS NULL
               AND te.tool_name = 'todo'
               AND te.status = 'success'
             ORDER BY m.seq DESC, te.created_at DESC
             LIMIT 1",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query_map(params![session_id, min_seq], |r| {
            let pj: String = r.get(4)?;
            let ev = ToolEvent {
                id: r.get(0)?,
                message_id: r.get(1)?,
                tool_name: r.get(2)?,
                tool_call_id: r.get(3)?,
                params: serde_json::from_str(&pj).unwrap_or(serde_json::Value::Null),
                result_text: r.get(5)?,
                status: r.get(6)?,
                approval_scope: r.get(7)?,
                created_at: r.get(8)?,
                subprocess_id: r.get(9)?,
                reverted_at: r.get(10)?,
            };
            let msg_seq: i64 = r.get(11)?;
            Ok((ev, msg_seq))
        })
        .map_err(|e| e.to_string())?;

    if let Some(r) = rows.next() {
        r.map(Some).map_err(|e| e.to_string())
    } else {
        Ok(None)
    }
}

/// 全部运行中的 run（跨会话）：前端界面刷新后据此恢复各会话的运行状态
pub fn all_running_runs(conn: &Connection) -> Result<Vec<(String, String)>, String> {
    let mut stmt = conn
        .prepare("SELECT session_id, id FROM runs WHERE status = 'running'")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

// ---------- 运行诊断证据链（run_diagnostics） ----------

/// 诊断事件类型常量。集中定义，避免各处字符串漂移导致取证时漏查。
pub mod diag_kind {
    /// 一轮 run 开始
    pub const RUN_STARTED: &str = "run_started";
    /// 一轮 run 结束（含结束原因、duration、active_run 状态）
    pub const RUN_ENDED: &str = "run_ended";
    /// active_run 身份比对判定（防止旧 run 覆盖新 run 占位）
    pub const ACTIVE_RUN_GUARD: &str = "active_run_guard";
    /// 自治脉冲被注入
    pub const PULSE_INJECTED: &str = "pulse_injected";
    /// 自治脉冲被某条守卫拦下
    pub const PULSE_SUPPRESSED: &str = "pulse_suppressed";
    /// 流式异常（首字/中途超时、重试回滚清空内容）
    pub const STREAM_ANOMALY: &str = "stream_anomaly";
    /// 长任务被新的长任务接管
    pub const TASK_TAKEOVER: &str = "task_takeover";
    /// 命令执行停滞（进程存活但长时间无输出，或 CPU 零增长）
    pub const COMMAND_STALLED: &str = "command_stalled";
}

/// 诊断事件严重度
pub mod diag_severity {
    pub const INFO: &str = "info";
    pub const WARN: &str = "warn";
    pub const ERROR: &str = "error";
}

/// 一条诊断记录
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunDiagnostic {
    pub id: i64,
    pub session_id: String,
    pub run_id: Option<String>,
    pub kind: String,
    pub severity: String,
    /// JSON 字符串：判据取值 + 结论，供自动归因与人工复盘
    pub detail: String,
    pub created_at: String,
}

/// 写入一条诊断记录（**纯旁路**，失败静默忽略）。
///
/// 调用方纪律：本函数内部已吞掉所有错误，调用处无需 `let _ =`，但也不要依赖其成功。
pub fn push_diag(conn: &Connection, session_id: &str, run_id: Option<&str>, kind: &str, severity: &str, detail: serde_json::Value) {
    let _ = conn.execute(
        "INSERT INTO run_diagnostics(session_id, run_id, kind, severity, detail, created_at)
         VALUES(?1,?2,?3,?4,?5,?6)",
        params![session_id, run_id, kind, severity, detail.to_string(), now()],
    );
}

/// 读取某会话最近 N 条诊断记录（按 id 倒序，最新在前）。
pub fn list_diag(conn: &Connection, session_id: &str, limit: i64) -> Result<Vec<RunDiagnostic>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, run_id, kind, severity, detail, created_at
             FROM run_diagnostics WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id, limit], |r| {
            Ok(RunDiagnostic {
                id: r.get(0)?,
                session_id: r.get(1)?,
                run_id: r.get(2)?,
                kind: r.get(3)?,
                severity: r.get(4)?,
                detail: r.get(5)?,
                created_at: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// 清理某会话的旧诊断记录，只保留最近 `keep` 条（防长期运行无限膨胀）。
pub fn trim_diag(conn: &Connection, session_id: &str, keep: i64) {
    let _ = conn.execute(
        "DELETE FROM run_diagnostics WHERE session_id = ?1 AND id NOT IN (
             SELECT id FROM run_diagnostics WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2
         )",
        params![session_id, keep],
    );
}

// ---------- session kv ----------

pub fn set_kv(conn: &Connection, session_id: &str, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO session_kv(session_id, key, value) VALUES(?1,?2,?3)
         ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
        params![session_id, key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn get_kv(conn: &Connection, session_id: &str, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM session_kv WHERE session_id = ?1 AND key = ?2",
        params![session_id, key],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

/// 删除某个 session_kv 键（键不存在时静默成功）。
///
/// 用途：让「键不存在 = 非终止性结束」这一契约在正常完成后重新成立 ——
/// 历史实现只写不删，导致可恢复失败（llm_transport 等）留下的旧归因永久污染后续判定。
pub fn del_kv(conn: &Connection, session_id: &str, key: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM session_kv WHERE session_id = ?1 AND key = ?2",
        params![session_id, key],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- secrets（API Key 加密落库） ----------

/// 保存 API Key：AES-256-GCM 加密后存入 secrets 表（主密钥在数据目录 secret.key）
pub fn secret_set(conn: &Connection, master: &[u8; 32], id: &str, secret: &str) -> Result<(), String> {
    let enc = crate::secrets::encrypt(master, secret)?;
    conn.execute(
        "INSERT INTO secrets(id, enc) VALUES(?1, ?2)
         ON CONFLICT(id) DO UPDATE SET enc = excluded.enc",
        params![id, enc],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn secret_get(conn: &Connection, master: &[u8; 32], id: &str) -> Result<Option<String>, String> {
    let enc: Option<String> = conn
        .query_row("SELECT enc FROM secrets WHERE id = ?1", params![id], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;
    match enc {
        Some(e) => Ok(Some(crate::secrets::decrypt(master, &e)?)),
        None => Ok(None),
    }
}

pub fn secret_delete(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM secrets WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- 旧版 keyring 凭据一次性迁移 ----------

fn keyring_get(id: &str) -> Result<Option<String>, String> {
    let entry = keyring::Entry::new("harness_mini", id).map_err(|e| e.to_string())?;
    match entry.get_password() {
        Ok(k) => Ok(Some(k)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn keyring_delete(id: &str) {
    if let Ok(entry) = keyring::Entry::new("harness_mini", id) {
        let _ = entry.delete_credential();
    }
}

/// 旧版本把 API Key 存在系统凭据库（keyring）；升级后一次性迁入 secrets 表并删除凭据库条目
pub fn migrate_secrets_from_keyring(conn: &Connection, master: &[u8; 32]) -> Result<usize, String> {
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if n > 0 {
        return Ok(0);
    }
    let settings = get_settings(conn)?;
    let mut moved = 0;
    for p in settings.providers {
        if let Ok(Some(k)) = keyring_get(&p.id) {
            if secret_set(conn, master, &p.id, &k).is_ok() {
                keyring_delete(&p.id);
                moved += 1;
            }
        }
    }
    Ok(moved)
}

/// 内存哨兵库 → 新目录库：搬运设置项，并用新主密钥重加密 API Key
pub fn copy_settings_and_secrets(
    src: &Connection,
    dst: &Connection,
    src_master: &[u8; 32],
    dst_master: &[u8; 32],
) -> Result<(), String> {
    let mut stmt = src.prepare("SELECT key, value FROM settings").map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for (k, v) in rows {
        dst.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![k, v],
        )
        .map_err(|e| e.to_string())?;
    }

    let mut stmt = src.prepare("SELECT id, enc FROM secrets").map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for (id, enc) in rows {
        let plain = crate::secrets::decrypt(src_master, &enc)?;
        secret_set(dst, dst_master, &id, &plain)?;
    }
    Ok(())
}

// ---------- agent_growths ----------

pub fn insert_growth(conn: &Connection, item: &GrowthItem) -> Result<(), String> {
    conn.execute(
        "INSERT INTO agent_growths (
            id, project_id, session_id, message_id, run_id,
            trigger_type, trigger_context, reflection_thought,
            category, title, rule_content, status, applied_count,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            item.id,
            item.project_id,
            item.session_id,
            item.message_id,
            item.run_id,
            item.trigger_type,
            item.trigger_context,
            item.reflection_thought,
            item.category,
            item.title,
            item.rule_content,
            item.status,
            item.applied_count,
            item.created_at,
            item.updated_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_growth_status(conn: &Connection, id: &str, status: &str) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE agent_growths SET status = ?1, updated_at = ?2 WHERE id = ?3",
        params![status, now, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn update_growth_rule(
    conn: &Connection,
    id: &str,
    title: &str,
    rule_content: &str,
    category: &str,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE agent_growths SET title = ?1, rule_content = ?2, category = ?3, updated_at = ?4 WHERE id = ?5",
        params![title, rule_content, category, now, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_growth(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM agent_growths WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn get_growth(conn: &Connection, id: &str) -> Result<Option<GrowthItem>, String> {
    let sql = "SELECT g.id, g.project_id, g.session_id, s.title, g.message_id, g.run_id,
                      g.trigger_type, g.trigger_context, g.reflection_thought,
                      g.category, g.title, g.rule_content, g.status, g.applied_count,
                      g.created_at, g.updated_at
               FROM agent_growths g
               LEFT JOIN sessions s ON g.session_id = s.id
               WHERE g.id = ?1";
    let res = conn
        .query_row(sql, params![id], |r| {
            Ok(GrowthItem {
                id: r.get(0)?,
                project_id: r.get(1)?,
                session_id: r.get(2)?,
                session_title: r.get(3)?,
                message_id: r.get(4)?,
                run_id: r.get(5)?,
                trigger_type: r.get(6)?,
                trigger_context: r.get(7)?,
                reflection_thought: r.get(8)?,
                category: r.get(9)?,
                title: r.get(10)?,
                rule_content: r.get(11)?,
                status: r.get(12)?,
                applied_count: r.get(13)?,
                created_at: r.get(14)?,
                updated_at: r.get(15)?,
            })
        })
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(res)
}

pub fn list_growths(
    conn: &Connection,
    project_id: Option<&str>,
    status: Option<&str>,
) -> Result<Vec<GrowthItem>, String> {
    let mut sql = "SELECT g.id, g.project_id, g.session_id, s.title, g.message_id, g.run_id,
                          g.trigger_type, g.trigger_context, g.reflection_thought,
                          g.category, g.title, g.rule_content, g.status, g.applied_count,
                          g.created_at, g.updated_at
                   FROM agent_growths g
                   LEFT JOIN sessions s ON g.session_id = s.id
                   WHERE 1=1".to_string();
    let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();

    if let Some(pid) = project_id {
        if !pid.is_empty() {
            sql.push_str(" AND (g.project_id = ? OR g.project_id IS NULL)");
            params_vec.push(pid.to_string().into());
        }
    }

    if let Some(st) = status {
        if !st.is_empty() {
            sql.push_str(" AND g.status = ?");
            params_vec.push(st.to_string().into());
        }
    }

    sql.push_str(" ORDER BY g.updated_at DESC, g.created_at DESC");

    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let params_slice: Vec<&dyn rusqlite::ToSql> = params_vec.iter().map(|v| v as &dyn rusqlite::ToSql).collect();

    let rows = stmt
        .query_map(params_slice.as_slice(), |r| {
            Ok(GrowthItem {
                id: r.get(0)?,
                project_id: r.get(1)?,
                session_id: r.get(2)?,
                session_title: r.get(3)?,
                message_id: r.get(4)?,
                run_id: r.get(5)?,
                trigger_type: r.get(6)?,
                trigger_context: r.get(7)?,
                reflection_thought: r.get(8)?,
                category: r.get(9)?,
                title: r.get(10)?,
                rule_content: r.get(11)?,
                status: r.get(12)?,
                applied_count: r.get(13)?,
                created_at: r.get(14)?,
                updated_at: r.get(15)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    Ok(rows)
}

pub fn list_accepted_growths_for_project(
    conn: &Connection,
    project_id: &str,
) -> Result<Vec<GrowthItem>, String> {
    let sql = "SELECT g.id, g.project_id, g.session_id, s.title, g.message_id, g.run_id,
                      g.trigger_type, g.trigger_context, g.reflection_thought,
                      g.category, g.title, g.rule_content, g.status, g.applied_count,
                      g.created_at, g.updated_at
               FROM agent_growths g
               LEFT JOIN sessions s ON g.session_id = s.id
               WHERE (g.project_id = ?1 OR g.project_id IS NULL) AND g.status = 'accepted'
               ORDER BY g.applied_count DESC, g.created_at ASC";
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![project_id], |r| {
            Ok(GrowthItem {
                id: r.get(0)?,
                project_id: r.get(1)?,
                session_id: r.get(2)?,
                session_title: r.get(3)?,
                message_id: r.get(4)?,
                run_id: r.get(5)?,
                trigger_type: r.get(6)?,
                trigger_context: r.get(7)?,
                reflection_thought: r.get(8)?,
                category: r.get(9)?,
                title: r.get(10)?,
                rule_content: r.get(11)?,
                status: r.get(12)?,
                applied_count: r.get(13)?,
                created_at: r.get(14)?,
                updated_at: r.get(15)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    Ok(rows)
}

pub fn increment_growth_applied_count(conn: &Connection, ids: &[String]) -> Result<(), String> {
    for id in ids {
        let _ = conn.execute(
            "UPDATE agent_growths SET applied_count = applied_count + 1 WHERE id = ?1",
            params![id],
        );
    }
    Ok(())
}

// ---------- Token 消耗统计 ----------

pub fn get_token_stats(
    conn: &Connection,
    project_id: Option<&str>,
    days: Option<u32>,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<TokenStatsReport, String> {
    let has_daily: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='daily_token_stats'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false)
        && conn
            .query_row("SELECT 1 FROM daily_token_stats LIMIT 1", [], |_| Ok(true))
            .unwrap_or(false);

    let has_messages: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false)
        && conn
            .query_row(
                "SELECT 1 FROM messages WHERE role='assistant' AND total_tokens > 0 LIMIT 1",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);

    if !has_daily && has_messages {
        return get_token_stats_from_messages(conn, project_id, days, start_date, end_date);
    }

    get_token_stats_from_daily(conn, project_id, days, start_date, end_date)
}

fn get_token_stats_from_daily(
    conn: &Connection,
    project_id: Option<&str>,
    days: Option<u32>,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<TokenStatsReport, String> {
    let now_str = now();
    let today_prefix = if now_str.len() >= 10 {
        &now_str[0..10]
    } else {
        ""
    };

    let mut date_conditions = Vec::new();
    if let Some(sd) = start_date {
        let trimmed = sd.trim();
        if !trimmed.is_empty() {
            let d = crate::text::clip_head(trimmed, 10).0;
            date_conditions.push(format!("d.date >= '{d}'"));
        }
    }
    if let Some(ed) = end_date {
        let trimmed = ed.trim();
        if !trimmed.is_empty() {
            let d = crate::text::clip_head(trimmed, 10).0;
            date_conditions.push(format!("d.date <= '{d}'"));
        }
    }

    let date_filter_sql = if !date_conditions.is_empty() {
        format!("AND {}", date_conditions.join(" AND "))
    } else if let Some(d) = days {
        if d > 0 {
            let cutoff = (chrono::Utc::now() - chrono::Duration::days(d as i64)).format("%Y-%m-%d").to_string();
            format!("AND d.date >= '{cutoff}'")
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let proj_filter_sql = if let Some(pid) = project_id {
        if !pid.is_empty() {
            if pid == "unassigned" {
                "AND (d.project_id IS NULL OR d.project_id = '' OR s.project_id IS NULL OR s.project_id = '')".to_string()
            } else {
                format!("AND (d.project_id = '{pid}' OR s.project_id = '{pid}')")
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // 1. 全局概览汇总
    let summary_sql = format!(
        "SELECT 
            COALESCE(SUM(d.prompt_tokens), 0),
            COALESCE(SUM(d.completion_tokens), 0),
            COALESCE(SUM(d.total_tokens), 0),
            COALESCE(SUM(d.cached_tokens), 0),
            COALESCE(SUM(CASE WHEN d.message_count > 0 THEN d.message_count ELSE 1 END), 0),
            COUNT(DISTINCT d.session_id)
         FROM daily_token_stats d
         LEFT JOIN sessions s ON s.id = d.session_id
         WHERE (d.total_tokens > 0 OR d.prompt_tokens > 0 OR d.completion_tokens > 0) {date_filter_sql} {proj_filter_sql}"
    );

    let (tot_pt, tot_ct, tot_tt, tot_cached, tot_msgs, tot_sessions): (i64, i64, i64, i64, i64, i64) = conn
        .query_row(
            &summary_sql,
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap_or((0, 0, 0, 0, 0, 0));

    let today_sql = format!(
        "SELECT 
            COALESCE(SUM(d.prompt_tokens), 0),
            COALESCE(SUM(d.completion_tokens), 0),
            COALESCE(SUM(d.total_tokens), 0),
            COALESCE(SUM(d.cached_tokens), 0)
         FROM daily_token_stats d
         LEFT JOIN sessions s ON s.id = d.session_id
         WHERE d.date = ?1 {proj_filter_sql}"
    );

    let (today_pt, today_ct, today_tt, today_cached): (i64, i64, i64, i64) = conn
        .query_row(
            &today_sql,
            params![today_prefix],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap_or((0, 0, 0, 0));

    let summary = TokenStatsSummary {
        total_prompt_tokens: tot_pt as u64,
        total_completion_tokens: tot_ct as u64,
        total_tokens: tot_tt as u64,
        total_cached_tokens: tot_cached as u64,
        overall_cache_hit_rate: if tot_pt > 0 {
            (((tot_cached as f64 / tot_pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        },
        today_prompt_tokens: today_pt as u64,
        today_completion_tokens: today_ct as u64,
        today_tokens: today_tt as u64,
        today_cached_tokens: today_cached as u64,
        today_cache_hit_rate: if today_pt > 0 {
            (((today_cached as f64 / today_pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        },
        total_sessions: tot_sessions as u64,
        total_messages: tot_msgs as u64,
    };

    // 2. 按项目聚合
    let all_projects = list_projects(conn)?;
    let mut by_project: Vec<ProjectTokenStats> = Vec::new();

    let proj_sql = format!(
        "SELECT 
            COALESCE(s.project_id, d.project_id) as pid,
            COALESCE(SUM(d.prompt_tokens), 0),
            COALESCE(SUM(d.completion_tokens), 0),
            COALESCE(SUM(d.total_tokens), 0),
            COALESCE(SUM(d.cached_tokens), 0),
            COUNT(DISTINCT d.session_id),
            COALESCE(SUM(CASE WHEN d.message_count > 0 THEN d.message_count ELSE 1 END), 0),
            MAX(d.date)
         FROM daily_token_stats d
         LEFT JOIN sessions s ON s.id = d.session_id
         WHERE (d.total_tokens > 0 OR d.prompt_tokens > 0 OR d.completion_tokens > 0) {date_filter_sql}
         GROUP BY pid"
    );

    let mut proj_stmt = conn.prepare(&proj_sql).map_err(|e| e.to_string())?;

    let proj_rows = proj_stmt
        .query_map([], |r| {
            let pid: Option<String> = r.get(0)?;
            let pt: i64 = r.get(1)?;
            let ct: i64 = r.get(2)?;
            let tt: i64 = r.get(3)?;
            let cached: i64 = r.get(4)?;
            let sc: i64 = r.get(5)?;
            let mc: i64 = r.get(6)?;
            let last_at: Option<String> = r.get(7)?;
            Ok((pid, pt as u64, ct as u64, tt as u64, cached as u64, sc as u64, mc as u64, last_at))
        })
        .map_err(|e| e.to_string())?;

    let mut mapped_stats: std::collections::HashMap<
        Option<String>,
        (u64, u64, u64, u64, u64, u64, Option<String>),
    > = std::collections::HashMap::new();

    for row in proj_rows.filter_map(|r| r.ok()) {
        mapped_stats.insert(row.0, (row.1, row.2, row.3, row.4, row.5, row.6, row.7));
    }

    for p in &all_projects {
        let stats = mapped_stats
            .remove(&Some(p.id.clone()))
            .unwrap_or((0, 0, 0, 0, 0, 0, None));
        let pt = stats.0;
        let cached = stats.3;
        let rate = if pt > 0 {
            (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        by_project.push(ProjectTokenStats {
            project_id: Some(p.id.clone()),
            project_name: p.name.clone(),
            project_path: p.path.clone(),
            prompt_tokens: stats.0,
            completion_tokens: stats.1,
            total_tokens: stats.2,
            cached_tokens: cached,
            cache_hit_rate: rate,
            session_count: stats.4,
            message_count: stats.5,
            last_used_at: stats.6.or_else(|| p.last_activity_at.clone()),
        });
    }

    if let Some(stats) = mapped_stats.remove(&None) {
        if stats.2 > 0 || stats.5 > 0 {
            let pt = stats.0;
            let cached = stats.3;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            by_project.push(ProjectTokenStats {
                project_id: None,
                project_name: "未归类 / 纯对话".to_string(),
                project_path: None,
                prompt_tokens: stats.0,
                completion_tokens: stats.1,
                total_tokens: stats.2,
                cached_tokens: cached,
                cache_hit_rate: rate,
                session_count: stats.4,
                message_count: stats.5,
                last_used_at: stats.6,
            });
        }
    }

    by_project.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens));

    // 3. 按时间聚合（每日趋势）
    let time_query = format!(
        "SELECT 
            d.date as day,
            COALESCE(SUM(d.prompt_tokens), 0),
            COALESCE(SUM(d.completion_tokens), 0),
            COALESCE(SUM(d.total_tokens), 0),
            COALESCE(SUM(d.cached_tokens), 0),
            COALESCE(SUM(CASE WHEN d.message_count > 0 THEN d.message_count ELSE 1 END), 0)
         FROM daily_token_stats d
         LEFT JOIN sessions s ON s.id = d.session_id
         WHERE (d.total_tokens > 0 OR d.prompt_tokens > 0 OR d.completion_tokens > 0) {date_filter_sql} {proj_filter_sql}
         GROUP BY day
         ORDER BY day ASC"
    );

    let mut time_stmt = conn.prepare(&time_query).map_err(|e| e.to_string())?;
    let by_time: Vec<DailyTokenStats> = time_stmt
        .query_map([], |r| {
            let day: String = r.get(0)?;
            let pt: i64 = r.get(1)?;
            let ct: i64 = r.get(2)?;
            let tt: i64 = r.get(3)?;
            let cached: i64 = r.get(4)?;
            let mc: i64 = r.get(5)?;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            Ok(DailyTokenStats {
                date: day,
                prompt_tokens: pt as u64,
                completion_tokens: ct as u64,
                total_tokens: tt as u64,
                cached_tokens: cached as u64,
                cache_hit_rate: rate,
                message_count: mc as u64,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    // 4. 会话排行 (Top 50)
    let session_query = format!(
        "SELECT 
            s.id,
            s.title,
            s.project_id,
            p.name,
            COALESCE(SUM(d.prompt_tokens), 0) as pt,
            COALESCE(SUM(d.completion_tokens), 0) as ct,
            COALESCE(SUM(d.total_tokens), 0) as tt,
            COALESCE(SUM(d.cached_tokens), 0) as cached,
            COALESCE(SUM(CASE WHEN d.message_count > 0 THEN d.message_count ELSE 1 END), 0) as mc,
            MAX(d.date) as last_msg
         FROM daily_token_stats d
         JOIN sessions s ON (s.id = d.session_id OR d.session_id IN (SELECT child.id FROM sessions child WHERE child.parent_session_id = s.id))
         LEFT JOIN projects p ON p.id = s.project_id
         WHERE (s.parent_session_id IS NULL OR s.parent_session_id = '')
           {date_filter_sql} {proj_filter_sql}
         GROUP BY s.id
         HAVING tt > 0
         ORDER BY tt DESC
         LIMIT 50"
    );

    let mut sess_stmt = conn.prepare(&session_query).map_err(|e| e.to_string())?;
    let by_session: Vec<SessionTokenStats> = sess_stmt
        .query_map([], |r| {
            let sid: String = r.get(0)?;
            let title: String = r.get(1)?;
            let pid: Option<String> = r.get(2)?;
            let pname: Option<String> = r.get(3)?;
            let pt: i64 = r.get(4)?;
            let ct: i64 = r.get(5)?;
            let tt: i64 = r.get(6)?;
            let cached: i64 = r.get(7)?;
            let mc: i64 = r.get(8)?;
            let last_at: Option<String> = r.get(9)?;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            Ok(SessionTokenStats {
                session_id: sid,
                title,
                project_id: pid,
                project_name: pname,
                prompt_tokens: pt as u64,
                completion_tokens: ct as u64,
                total_tokens: tt as u64,
                cached_tokens: cached as u64,
                cache_hit_rate: rate,
                message_count: mc as u64,
                last_message_at: last_at,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    Ok(TokenStatsReport {
        summary,
        by_project,
        by_time,
        by_session,
    })
}

fn get_token_stats_from_messages(
    conn: &Connection,
    project_id: Option<&str>,
    days: Option<u32>,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<TokenStatsReport, String> {
    let now_str = now();
    let today_prefix = if now_str.len() >= 10 {
        &now_str[0..10]
    } else {
        ""
    };

    let mut date_conditions = Vec::new();
    if let Some(sd) = start_date {
        let trimmed = sd.trim();
        if !trimmed.is_empty() {
            let d = crate::text::clip_head(trimmed, 10).0;
            date_conditions.push(format!("substr(m.created_at, 1, 10) >= '{d}'"));
        }
    }
    if let Some(ed) = end_date {
        let trimmed = ed.trim();
        if !trimmed.is_empty() {
            let d = crate::text::clip_head(trimmed, 10).0;
            date_conditions.push(format!("substr(m.created_at, 1, 10) <= '{d}'"));
        }
    }

    let date_filter_sql = if !date_conditions.is_empty() {
        format!("AND {}", date_conditions.join(" AND "))
    } else if let Some(d) = days {
        if d > 0 {
            let cutoff = chrono::Utc::now() - chrono::Duration::days(d as i64);
            format!("AND m.created_at >= '{}'", cutoff.to_rfc3339())
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let proj_filter_sql = if let Some(pid) = project_id {
        if !pid.is_empty() {
            if pid == "unassigned" {
                "AND (s.project_id IS NULL OR s.project_id = '')".to_string()
            } else {
                format!("AND s.project_id = '{pid}'")
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // 1. 全局概览汇总 (根据日期/项目条件进行统计)
    let summary_sql = format!(
        "SELECT 
            COALESCE(SUM(m.prompt_tokens), 0),
            COALESCE(SUM(m.completion_tokens), 0),
            COALESCE(SUM(m.total_tokens), 0),
            COALESCE(SUM(m.cached_tokens), 0),
            COUNT(m.id)
         FROM messages m
         JOIN sessions s ON s.id = m.session_id
         WHERE m.role = 'assistant' {date_filter_sql} {proj_filter_sql}"
    );

    let (tot_pt, tot_ct, tot_tt, tot_cached, tot_msgs): (i64, i64, i64, i64, i64) = conn
        .query_row(
            &summary_sql,
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap_or((0, 0, 0, 0, 0));

    let today_sql = format!(
        "SELECT 
            COALESCE(SUM(m.prompt_tokens), 0),
            COALESCE(SUM(m.completion_tokens), 0),
            COALESCE(SUM(m.total_tokens), 0),
            COALESCE(SUM(m.cached_tokens), 0)
         FROM messages m
         JOIN sessions s ON s.id = m.session_id
         WHERE m.role = 'assistant' AND substr(m.created_at, 1, 10) = ?1 {proj_filter_sql}"
    );

    let (today_pt, today_ct, today_tt, today_cached): (i64, i64, i64, i64) = conn
        .query_row(
            &today_sql,
            params![today_prefix],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap_or((0, 0, 0, 0));

    let sess_count_sql = format!(
        "SELECT COUNT(DISTINCT m.session_id)
         FROM messages m
         JOIN sessions s ON s.id = m.session_id
         WHERE m.total_tokens > 0 {date_filter_sql} {proj_filter_sql}"
    );

    let tot_sessions: i64 = conn
        .query_row(&sess_count_sql, [], |r| r.get(0))
        .unwrap_or(0);

    let summary = TokenStatsSummary {
        total_prompt_tokens: tot_pt as u64,
        total_completion_tokens: tot_ct as u64,
        total_tokens: tot_tt as u64,
        total_cached_tokens: tot_cached as u64,
        overall_cache_hit_rate: if tot_pt > 0 {
            (((tot_cached as f64 / tot_pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        },
        today_prompt_tokens: today_pt as u64,
        today_completion_tokens: today_ct as u64,
        today_tokens: today_tt as u64,
        today_cached_tokens: today_cached as u64,
        today_cache_hit_rate: if today_pt > 0 {
            (((today_cached as f64 / today_pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        },
        total_sessions: tot_sessions as u64,
        total_messages: tot_msgs as u64,
    };

    // 2. 按项目聚合
    let all_projects = list_projects(conn)?;
    let mut by_project: Vec<ProjectTokenStats> = Vec::new();

    let proj_sql = format!(
        "SELECT 
            s.project_id,
            COALESCE(SUM(m.prompt_tokens), 0),
            COALESCE(SUM(m.completion_tokens), 0),
            COALESCE(SUM(m.total_tokens), 0),
            COALESCE(SUM(m.cached_tokens), 0),
            COUNT(DISTINCT s.id),
            COUNT(m.id),
            MAX(m.created_at)
         FROM sessions s
         JOIN messages m ON m.session_id = s.id
         WHERE m.role = 'assistant' {date_filter_sql}
         GROUP BY s.project_id"
    );

    let mut proj_stmt = conn.prepare(&proj_sql).map_err(|e| e.to_string())?;

    let proj_rows = proj_stmt
        .query_map([], |r| {
            let pid: Option<String> = r.get(0)?;
            let pt: i64 = r.get(1)?;
            let ct: i64 = r.get(2)?;
            let tt: i64 = r.get(3)?;
            let cached: i64 = r.get(4)?;
            let sc: i64 = r.get(5)?;
            let mc: i64 = r.get(6)?;
            let last_at: Option<String> = r.get(7)?;
            Ok((pid, pt as u64, ct as u64, tt as u64, cached as u64, sc as u64, mc as u64, last_at))
        })
        .map_err(|e| e.to_string())?;

    let mut mapped_stats: std::collections::HashMap<
        Option<String>,
        (u64, u64, u64, u64, u64, u64, Option<String>),
    > = std::collections::HashMap::new();

    for row in proj_rows.filter_map(|r| r.ok()) {
        mapped_stats.insert(row.0, (row.1, row.2, row.3, row.4, row.5, row.6, row.7));
    }

    for p in &all_projects {
        let stats = mapped_stats
            .remove(&Some(p.id.clone()))
            .unwrap_or((0, 0, 0, 0, 0, 0, None));
        let pt = stats.0;
        let cached = stats.3;
        let rate = if pt > 0 {
            (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        by_project.push(ProjectTokenStats {
            project_id: Some(p.id.clone()),
            project_name: p.name.clone(),
            project_path: p.path.clone(),
            prompt_tokens: stats.0,
            completion_tokens: stats.1,
            total_tokens: stats.2,
            cached_tokens: cached,
            cache_hit_rate: rate,
            session_count: stats.4,
            message_count: stats.5,
            last_used_at: stats.6.or_else(|| p.last_activity_at.clone()),
        });
    }

    if let Some(stats) = mapped_stats.remove(&None) {
        if stats.2 > 0 || stats.5 > 0 {
            let pt = stats.0;
            let cached = stats.3;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            by_project.push(ProjectTokenStats {
                project_id: None,
                project_name: "未归类 / 纯对话".to_string(),
                project_path: None,
                prompt_tokens: stats.0,
                completion_tokens: stats.1,
                total_tokens: stats.2,
                cached_tokens: cached,
                cache_hit_rate: rate,
                session_count: stats.4,
                message_count: stats.5,
                last_used_at: stats.6,
            });
        }
    }

    by_project.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens));

    // 3. 按时间聚合（每日趋势）
    let time_query = format!(
        "SELECT 
            substr(m.created_at, 1, 10) as day,
            COALESCE(SUM(m.prompt_tokens), 0),
            COALESCE(SUM(m.completion_tokens), 0),
            COALESCE(SUM(m.total_tokens), 0),
            COALESCE(SUM(m.cached_tokens), 0),
            COUNT(m.id)
         FROM messages m
         JOIN sessions s ON s.id = m.session_id
         WHERE m.role = 'assistant' {date_filter_sql} {proj_filter_sql}
         GROUP BY day
         ORDER BY day ASC"
    );

    let mut time_stmt = conn.prepare(&time_query).map_err(|e| e.to_string())?;
    let by_time: Vec<DailyTokenStats> = time_stmt
        .query_map([], |r| {
            let day: String = r.get(0)?;
            let pt: i64 = r.get(1)?;
            let ct: i64 = r.get(2)?;
            let tt: i64 = r.get(3)?;
            let cached: i64 = r.get(4)?;
            let mc: i64 = r.get(5)?;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            Ok(DailyTokenStats {
                date: day,
                prompt_tokens: pt as u64,
                completion_tokens: ct as u64,
                total_tokens: tt as u64,
                cached_tokens: cached as u64,
                cache_hit_rate: rate,
                message_count: mc as u64,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    // 4. 会话排行 (Top 50) - 仅展示主会话，子任务消耗自动归集到父会话
    let session_query = format!(
        "SELECT 
            s.id,
            s.title,
            s.project_id,
            p.name,
            COALESCE(SUM(m.prompt_tokens), 0) as pt,
            COALESCE(SUM(m.completion_tokens), 0) as ct,
            COALESCE(SUM(m.total_tokens), 0) as tt,
            COALESCE(SUM(m.cached_tokens), 0) as cached,
            COUNT(m.id) as mc,
            MAX(m.created_at) as last_msg
         FROM sessions s
         LEFT JOIN projects p ON p.id = s.project_id
         JOIN messages m ON (m.session_id = s.id OR m.session_id IN (SELECT child.id FROM sessions child WHERE child.parent_session_id = s.id))
         WHERE (s.parent_session_id IS NULL OR s.parent_session_id = '')
           AND m.role = 'assistant' {date_filter_sql} {proj_filter_sql}
         GROUP BY s.id
         HAVING tt > 0
         ORDER BY tt DESC
         LIMIT 50"
    );

    let mut sess_stmt = conn.prepare(&session_query).map_err(|e| e.to_string())?;
    let by_session: Vec<SessionTokenStats> = sess_stmt
        .query_map([], |r| {
            let sid: String = r.get(0)?;
            let title: String = r.get(1)?;
            let pid: Option<String> = r.get(2)?;
            let pname: Option<String> = r.get(3)?;
            let pt: i64 = r.get(4)?;
            let ct: i64 = r.get(5)?;
            let tt: i64 = r.get(6)?;
            let cached: i64 = r.get(7)?;
            let mc: i64 = r.get(8)?;
            let last_at: Option<String> = r.get(9)?;
            let rate = if pt > 0 {
                (((cached as f64 / pt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            Ok(SessionTokenStats {
                session_id: sid,
                title,
                project_id: pid,
                project_name: pname,
                prompt_tokens: pt as u64,
                completion_tokens: ct as u64,
                total_tokens: tt as u64,
                cached_tokens: cached as u64,
                cache_hit_rate: rate,
                message_count: mc as u64,
                last_message_at: last_at,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    Ok(TokenStatsReport {
        summary,
        by_project,
        by_time,
        by_session,
    })
}

// ==================== 长任务（Long-Running Task）存储接口 ====================

pub fn create_long_task(conn: &Connection, task: &LongTask) -> Result<(), String> {
    let subtasks_json = serde_json::to_string(&task.subtasks).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        "INSERT INTO long_tasks (
            id, session_id, workspace_path, goal, status,
            current_subtask_index, subtasks_json, max_budget_tokens,
            total_tokens_used, current_step, max_steps, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            task.id,
            task.session_id,
            task.workspace_path,
            task.goal,
            task.status,
            task.current_subtask_index as i64,
            subtasks_json,
            task.max_budget_tokens.map(|b| b as i64),
            task.total_tokens_used as i64,
            task.current_step as i64,
            task.max_steps as i64,
            task.created_at,
            task.updated_at,
        ],
    )
    .map_err(|e| format!("创建长任务失败: {e}"))?;
    Ok(())
}

fn row_to_long_task(conn: &Connection, r: &rusqlite::Row) -> rusqlite::Result<LongTask> {
    let sess_id: String = r.get(1)?;
    let subtasks_str: String = r.get(6)?;
    let subtasks: Vec<TaskSubItem> = serde_json::from_str(&subtasks_str).unwrap_or_default();
    let budget_tok: Option<i64> = r.get(7)?;
    let total_tok: i64 = r.get(8)?;
    let cur_step: i64 = r.get(9)?;
    let max_s: i64 = r.get(10)?;
    let cur_sub_idx: i64 = r.get(5)?;

    let (sess_tot, sess_prompt, sess_comp, sess_cached): (u64, u64, u64, u64) = conn
        .query_row(
            "SELECT COALESCE(total_tokens, 0), COALESCE(prompt_tokens, 0), COALESCE(completion_tokens, 0), COALESCE(cached_tokens, 0) FROM sessions WHERE id = ?1",
            params![&sess_id],
            |sr| Ok((sr.get(0)?, sr.get(1)?, sr.get(2)?, sr.get(3)?)),
        )
        .unwrap_or((0, 0, 0, 0));
    let final_total = (total_tok as u64).max(sess_tot);
    let cache_rate = if sess_prompt > 0 {
        (((sess_cached as f64 / sess_prompt as f64) * 1000.0).round() / 10.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    Ok(LongTask {
        id: r.get(0)?,
        session_id: sess_id,
        workspace_path: r.get(2)?,
        goal: r.get(3)?,
        status: r.get(4)?,
        current_subtask_index: cur_sub_idx as usize,
        subtasks,
        max_budget_tokens: budget_tok.map(|b| b as u64),
        total_tokens_used: final_total,
        cached_tokens_used: sess_cached,
        cache_hit_rate: cache_rate,
        prompt_tokens_used: sess_prompt,
        completion_tokens_used: sess_comp,
        current_step: cur_step as usize,
        max_steps: max_s as usize,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

pub fn get_long_task(conn: &Connection, id: &str) -> Result<Option<LongTask>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, workspace_path, goal, status,
                    current_subtask_index, subtasks_json, max_budget_tokens,
                    total_tokens_used, current_step, max_steps, created_at, updated_at
             FROM long_tasks WHERE id = ?1",
        )
        .map_err(|e| e.to_string())?;

    let res = stmt
        .query_row(params![id], |r| row_to_long_task(conn, r))
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(res)
}

pub fn get_latest_long_task(conn: &Connection, session_id: &str) -> Result<Option<LongTask>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, workspace_path, goal, status,
                    current_subtask_index, subtasks_json, max_budget_tokens,
                    total_tokens_used, current_step, max_steps, created_at, updated_at
             FROM long_tasks
             WHERE session_id = ?1
             ORDER BY updated_at DESC LIMIT 1",
        )
        .map_err(|e| e.to_string())?;

    let res = stmt
        .query_row(rusqlite::params![session_id], |r| row_to_long_task(conn, r))
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(res)
}

pub fn get_active_long_task(conn: &Connection, session_id: &str) -> Result<Option<LongTask>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, workspace_path, goal, status,
                    current_subtask_index, subtasks_json, max_budget_tokens,
                    total_tokens_used, current_step, max_steps, created_at, updated_at
             FROM long_tasks
             WHERE session_id = ?1 AND status IN ('planning', 'running', 'paused', 'waiting_approval', 'failed', 'interrupted')
             ORDER BY updated_at DESC LIMIT 1",
        )
        .map_err(|e| e.to_string())?;

    let res = stmt
        .query_row(params![session_id], |r| row_to_long_task(conn, r))
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(res)
}

pub fn update_long_task(conn: &Connection, task: &LongTask) -> Result<(), String> {
    let subtasks_json = serde_json::to_string(&task.subtasks).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        "UPDATE long_tasks SET
            status = ?1,
            current_subtask_index = ?2,
            subtasks_json = ?3,
            total_tokens_used = ?4,
            current_step = ?5,
            max_steps = ?6,
            updated_at = ?7
         WHERE id = ?8",
        params![
            task.status,
            task.current_subtask_index as i64,
            subtasks_json,
            task.total_tokens_used as i64,
            task.current_step as i64,
            task.max_steps as i64,
            task.updated_at,
            task.id,
        ],
    )
    .map_err(|e| format!("更新长任务失败: {e}"))?;
    Ok(())
}

pub fn update_long_task_status(conn: &Connection, task_id: &str, status: &str) -> Result<(), String> {
    let now = now();
    conn.execute(
        "UPDATE long_tasks SET status = ?1, updated_at = ?2 WHERE id = ?3",
        params![status, now, task_id],
    )
    .map_err(|e| format!("更新长任务状态失败: {e}"))?;
    Ok(())
}

pub fn save_task_checkpoint(conn: &Connection, cp: &TaskCheckpoint) -> Result<(), String> {
    conn.execute(
        "INSERT INTO task_checkpoints (
            id, task_id, step_number, subtask_id, status,
            summary, working_memory, git_commit_hash, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            cp.id,
            cp.task_id,
            cp.step_number as i64,
            cp.subtask_id,
            cp.status,
            cp.summary,
            cp.working_memory,
            cp.git_commit_hash,
            cp.created_at,
        ],
    )
    .map_err(|e| format!("保存任务检查点失败: {e}"))?;
    Ok(())
}

pub fn list_task_checkpoints(conn: &Connection, task_id: &str) -> Result<Vec<TaskCheckpoint>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, task_id, step_number, subtask_id, status,
                    summary, working_memory, git_commit_hash, created_at
             FROM task_checkpoints
             WHERE task_id = ?1
             ORDER BY step_number ASC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map(params![task_id], |r| {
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
        .map_err(|e| e.to_string())?;

    let mut list = Vec::new();
    for r in rows {
        if let Ok(cp) = r {
            list.push(cp);
        }
    }
    Ok(list)
}

#[allow(dead_code)]
pub fn get_latest_checkpoint(conn: &Connection, task_id: &str) -> Result<Option<TaskCheckpoint>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, task_id, step_number, subtask_id, status,
                    summary, working_memory, git_commit_hash, created_at
             FROM task_checkpoints
             WHERE task_id = ?1
             ORDER BY step_number DESC LIMIT 1",
        )
        .map_err(|e| e.to_string())?;

    let res = stmt
        .query_row(params![task_id], |r| {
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
        .map_err(|e| e.to_string())?;

    Ok(res)
}

/// 应用启动时对齐并收敛上次异常退出/崩溃的遗留状态
pub fn startup_reconcile(conn: &Connection) -> Result<(), String> {
    let current_time = now();
    // 1. 批量收敛残留的 running runs 为 interrupted
    let _ = conn.execute(
        "UPDATE runs SET status = 'interrupted', ended_at = ?1 WHERE status = 'running'",
        params![current_time],
    );
    let _ = conn.execute(
        "UPDATE sessions SET last_run_status = 'interrupted' WHERE last_run_status = 'running'",
        [],
    );

    // 2. 批量收敛残留的 running tool_events 为 failed
    let _ = conn.execute(
        "UPDATE tool_events SET status = 'failed', result_text = '[宿主进程异常退出，工具执行中断]' WHERE status = 'running'",
        [],
    );

    // 3. 批量收敛残留的 running/planning long_tasks 为 interrupted
    let _ = conn.execute(
        "UPDATE long_tasks SET status = 'interrupted', updated_at = ?1 WHERE status IN ('running', 'planning')",
        params![current_time],
    );

    // 4. 批量收敛残留的 running sessions (subprocess, subagent, collaborator) 为 interrupted
    let _ = conn.execute(
        "UPDATE sessions SET status = 'interrupted' WHERE status = 'running' AND (session_type IN ('subprocess', 'subagent', 'collaborator') OR parent_session_id IS NOT NULL)",
        [],
    );

    // 5. 自动净化历史消息中被长任务累计账单污染的异常 prompt_tokens 与 cached_tokens
    let _ = conn.execute(
        "UPDATE messages \
         SET prompt_tokens = 0, \
             cached_tokens = 0, \
             total_tokens = COALESCE(completion_tokens, 0) \
         WHERE prompt_tokens > 500000 \
            OR (role = 'assistant' AND (content LIKE '%长任务全部子任务已顺利达成%' OR content LIKE '%阶段 [%] 顺利达成%'))",
        [],
    );

    Ok(())
}

// ---------- Tool File Snapshots (影子快照元数据) ----------

pub fn insert_tool_file_snapshot(conn: &Connection, snap: &ToolFileSnapshot) -> Result<(), String> {
    conn.execute(
        "INSERT INTO tool_file_snapshots (
            id, session_id, message_id, tool_event_id, file_path, before_hash, after_hash, is_new_file, reverted_at, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            snap.id,
            snap.session_id,
            snap.message_id,
            snap.tool_event_id,
            snap.file_path,
            snap.before_hash,
            snap.after_hash,
            snap.is_new_file as i64,
            snap.reverted_at,
            snap.created_at,
        ],
    )
    .map_err(|e| e.to_string())?;

    // 50 轮滑动窗口自动淘汰
    let _ = prune_session_snapshots_sliding_window(conn, &snap.session_id, 50);

    Ok(())
}

pub fn list_snapshots_for_message(conn: &Connection, message_id: &str) -> Result<Vec<ToolFileSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, message_id, tool_event_id, file_path, before_hash, after_hash, is_new_file, reverted_at, created_at
             FROM tool_file_snapshots WHERE message_id = ?1 ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![message_id], |r| {
            Ok(ToolFileSnapshot {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                tool_event_id: r.get(3)?,
                file_path: r.get(4)?,
                before_hash: r.get(5)?,
                after_hash: r.get(6)?,
                is_new_file: r.get::<_, i64>(7)? != 0,
                reverted_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 获取整轮对话（同一个 run_id 或指定 message_id）关联的所有快照
pub fn list_snapshots_for_turn(conn: &Connection, message_id: &str) -> Result<Vec<ToolFileSnapshot>, String> {
    let run_id: Option<String> = conn
        .query_row(
            "SELECT run_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
        .flatten();

    if let Some(rid) = run_id {
        if !rid.is_empty() {
            let mut stmt = conn
                .prepare(
                    "SELECT s.id, s.session_id, s.message_id, s.tool_event_id, s.file_path, s.before_hash, s.after_hash, s.is_new_file, s.reverted_at, s.created_at
                     FROM tool_file_snapshots s
                     JOIN messages m ON s.message_id = m.id
                     WHERE m.run_id = ?1 ORDER BY s.created_at ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![rid], |r| {
                    Ok(ToolFileSnapshot {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        message_id: r.get(2)?,
                        tool_event_id: r.get(3)?,
                        file_path: r.get(4)?,
                        before_hash: r.get(5)?,
                        after_hash: r.get(6)?,
                        is_new_file: r.get::<_, i64>(7)? != 0,
                        reverted_at: r.get(8)?,
                        created_at: r.get(9)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            let snaps = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
            if !snaps.is_empty() {
                return Ok(snaps);
            }
        }
    }

    list_snapshots_for_message(conn, message_id)
}

/// 查询某个 seq 之后的所有有效快照（用于重新编辑时回退此后的全部修改，按 LIFO 逆序排列）
pub fn list_snapshots_after_seq(
    conn: &Connection,
    session_id: &str,
    seq: i64,
) -> Result<Vec<ToolFileSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.session_id, s.message_id, s.tool_event_id, s.file_path, s.before_hash, s.after_hash, s.is_new_file, s.reverted_at, s.created_at
             FROM tool_file_snapshots s
             JOIN messages m ON s.message_id = m.id
             WHERE m.session_id = ?1 AND m.seq > ?2 AND s.reverted_at IS NULL
             ORDER BY s.created_at DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id, seq], |r| {
            Ok(ToolFileSnapshot {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                tool_event_id: r.get(3)?,
                file_path: r.get(4)?,
                before_hash: r.get(5)?,
                after_hash: r.get(6)?,
                is_new_file: r.get::<_, i64>(7)? != 0,
                reverted_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// 查询某个 seq 之后的所有已被撤回的快照（用于时光机“重新应用”时重做代码修改，按 FIFO 顺序排列）
pub fn list_reverted_snapshots_after_seq(
    conn: &Connection,
    session_id: &str,
    seq: i64,
) -> Result<Vec<ToolFileSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.session_id, s.message_id, s.tool_event_id, s.file_path, s.before_hash, s.after_hash, s.is_new_file, s.reverted_at, s.created_at
             FROM tool_file_snapshots s
             JOIN messages m ON s.message_id = m.id
             WHERE m.session_id = ?1 AND m.seq > ?2 AND s.reverted_at IS NOT NULL
             ORDER BY s.created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id, seq], |r| {
            Ok(ToolFileSnapshot {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                tool_event_id: r.get(3)?,
                file_path: r.get(4)?,
                before_hash: r.get(5)?,
                after_hash: r.get(6)?,
                is_new_file: r.get::<_, i64>(7)? != 0,
                reverted_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn list_snapshots_for_event(conn: &Connection, tool_event_id: &str) -> Result<Vec<ToolFileSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, message_id, tool_event_id, file_path, before_hash, after_hash, is_new_file, reverted_at, created_at
             FROM tool_file_snapshots WHERE tool_event_id = ?1 ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![tool_event_id], |r| {
            Ok(ToolFileSnapshot {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                tool_event_id: r.get(3)?,
                file_path: r.get(4)?,
                before_hash: r.get(5)?,
                after_hash: r.get(6)?,
                is_new_file: r.get::<_, i64>(7)? != 0,
                reverted_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

#[allow(dead_code)]
pub fn list_snapshots_for_session(conn: &Connection, session_id: &str) -> Result<Vec<ToolFileSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, message_id, tool_event_id, file_path, before_hash, after_hash, is_new_file, reverted_at, created_at
             FROM tool_file_snapshots WHERE session_id = ?1 ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            Ok(ToolFileSnapshot {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                tool_event_id: r.get(3)?,
                file_path: r.get(4)?,
                before_hash: r.get(5)?,
                after_hash: r.get(6)?,
                is_new_file: r.get::<_, i64>(7)? != 0,
                reverted_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn mark_snapshots_reverted_for_message(conn: &Connection, message_id: &str, reverted_at: Option<&str>) -> Result<(), String> {
    conn.execute(
        "UPDATE tool_file_snapshots SET reverted_at = ?2 WHERE message_id = ?1",
        params![message_id, reverted_at],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE messages SET reverted_at = ?2 WHERE id = ?1",
        params![message_id, reverted_at],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "UPDATE messages SET reverted_at = ?2 WHERE tool_call_id IN (SELECT tool_call_id FROM tool_events WHERE message_id = ?1 AND tool_call_id IS NOT NULL)",
        params![message_id, reverted_at],
    );
    Ok(())
}

/// 标记整轮对话（包括同一 run_id 下的所有消息及触发该 run 的用户提问消息）及其快照为已撤回/激活态，并返回受影响的所有 message_id
pub fn mark_snapshots_reverted_for_turn(
    conn: &Connection,
    message_id: &str,
    reverted_at: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut run_id: Option<String> = conn
        .query_row(
            "SELECT run_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
        .flatten();

    if run_id.is_none() {
        run_id = conn
            .query_row(
                "SELECT id FROM runs WHERE trigger_message_id = ?1 ORDER BY rowid DESC LIMIT 1",
                params![message_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
    }

    let target_msg_ids: Vec<String> = if let Some(ref rid) = run_id {
        if !rid.is_empty() {
            let mut ids = Vec::new();
            let mut stmt = conn
                .prepare("SELECT id FROM messages WHERE run_id = ?1")
                .map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![rid], |r| r.get(0)).map_err(|e| e.to_string())?;
            for r in rows {
                if let Ok(id) = r {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }

            // 查找 runs 表中的 trigger_message_id (用户提问)
            let trigger_id: Option<String> = conn
                .query_row(
                    "SELECT trigger_message_id FROM runs WHERE id = ?1",
                    params![rid],
                    |r| r.get(0),
                )
                .optional()
                .unwrap_or(None)
                .flatten();
            if let Some(tid) = trigger_id {
                if !ids.contains(&tid) {
                    ids.push(tid);
                }
            }

            // 兜底检查：若仍未包含 user 角色消息，向前寻找到该轮次最近的 user 消息
            let has_user = {
                let mut found = false;
                for mid in &ids {
                    let role: Option<String> = conn
                        .query_row("SELECT role FROM messages WHERE id = ?1", params![mid], |r| r.get(0))
                        .optional()
                        .unwrap_or(None);
                    if role.as_deref() == Some("user") {
                        found = true;
                        break;
                    }
                }
                found
            };
            if !has_user {
                let min_seq_res: Option<(i64, String)> = conn
                    .query_row(
                        "SELECT MIN(seq), session_id FROM messages WHERE run_id = ?1 GROUP BY session_id",
                        params![rid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .unwrap_or(None);
                if let Some((mseq, sid)) = min_seq_res {
                    let prev_user: Option<String> = conn
                        .query_row(
                            "SELECT id FROM messages WHERE session_id = ?1 AND role = 'user' AND seq <= ?2 ORDER BY seq DESC LIMIT 1",
                            params![sid, mseq],
                            |r| r.get(0),
                        )
                        .optional()
                        .unwrap_or(None);
                    if let Some(puid) = prev_user {
                        if !ids.contains(&puid) {
                            ids.push(puid);
                        }
                    }
                }
            }

            if ids.is_empty() {
                vec![message_id.to_string()]
            } else {
                ids
            }
        } else {
            vec![message_id.to_string()]
        }
    } else {
        vec![message_id.to_string()]
    };

    for mid in &target_msg_ids {
        let _ = mark_snapshots_reverted_for_message(conn, mid, reverted_at);
    }

    Ok(target_msg_ids)
}

pub fn mark_snapshot_reverted_for_event(conn: &Connection, tool_event_id: &str, reverted_at: Option<&str>) -> Result<(), String> {
    conn.execute(
        "UPDATE tool_file_snapshots SET reverted_at = ?2 WHERE tool_event_id = ?1",
        params![tool_event_id, reverted_at],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn mark_snapshots_reverted_by_ids(
    conn: &Connection,
    ids: &[String],
    reverted_at: Option<&str>,
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    for chunk in ids.chunks(50) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "UPDATE tool_file_snapshots SET reverted_at = ?1 WHERE id IN ({})",
            placeholders
        );
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::new();
        params.push(&reverted_at);
        for id in chunk {
            params.push(id);
        }
        conn.execute(&sql, rusqlite::params_from_iter(params))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 批量标记会话中某 seq（含）之后的所有消息及其快照为已撤回/未撤回，并返回受影响的所有 message_id
pub fn mark_messages_and_snapshots_reverted_after_seq(
    conn: &Connection,
    session_id: &str,
    seq: i64,
    reverted_at: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![session_id, seq], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let affected_ids: Vec<String> = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    conn.execute(
        "UPDATE messages SET reverted_at = ?3 WHERE session_id = ?1 AND seq >= ?2",
        params![session_id, seq, reverted_at],
    )
    .map_err(|e| e.to_string())?;

    conn.execute(
        "UPDATE tool_file_snapshots SET reverted_at = ?3
         WHERE session_id = ?1 AND message_id IN (SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2)",
        params![session_id, seq, reverted_at],
    )
    .map_err(|e| e.to_string())?;

    Ok(affected_ids)
}

/// 清理会话末尾处于已撤回置灰状态的残留消息（若用户直接发送全新消息时触发）
pub fn delete_reverted_tail_messages(
    conn: &Connection,
    session_id: &str,
) -> Result<(), String> {
    let min_seq: Option<i64> = conn
        .query_row(
            "SELECT MIN(seq) FROM messages WHERE session_id = ?1 AND reverted_at IS NOT NULL",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);

    if let Some(seq) = min_seq {
        delete_messages_after(conn, session_id, seq - 1)?;
    }
    Ok(())
}

/// 会话中已撤回内容的物理清除统计结果
#[derive(Debug, Default, Clone)]
pub struct PurgeWithdrawnStats {
    /// 被删除的消息条数
    pub messages: usize,
    /// 被删除的工具事件条数
    pub tool_events: usize,
    /// 被删除的快照元数据条数
    pub snapshots: usize,
    /// 被删除的运行记录条数
    pub runs: usize,
    /// 候选快照 blob 哈希（去重后，需由调用方做跨库引用计数后决定是否物理删除）
    pub candidate_blob_hashes: Vec<String>,
    /// 被删除消息的 id 列表（供调用方清理 message_session_cache）
    pub message_ids: Vec<String>,
}

/// 物理清除会话中所有已撤回（reverted_at 非空）的消息及其全部关联记录。
///
/// 语义：撤回点（最早一条 reverted_at 非空的消息 seq）及其之后的一切内容整体消失，
/// 撤回点之前的历史绝不触碰。工作区文件在撤回阶段已被还原，这里不再改动文件内容。
///
/// 注意：本函数只处理会话专属分库内的表；sessions 元数据与 agent_growths 不在清除范围内。
pub fn purge_withdrawn_messages(
    conn: &Connection,
    session_id: &str,
) -> Result<PurgeWithdrawnStats, String> {
    let mut stats = PurgeWithdrawnStats::default();

    // 1. 定位撤回边界：已撤回消息中最早的 seq
    let boundary: Option<i64> = conn
        .query_row(
            "SELECT MIN(seq) FROM messages WHERE session_id = ?1 AND reverted_at IS NOT NULL",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);

    let boundary = match boundary {
        Some(seq) => seq,
        // 没有已撤回内容，幂等返回
        None => return Ok(stats),
    };

    // 2. 收集待删除消息 id 与待评估的 blob 哈希（在删除前采集）
    {
        let mut stmt = conn
            .prepare("SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![session_id, boundary], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for id in rows {
            stats.message_ids.push(id.map_err(|e| e.to_string())?);
        }
    }
    {
        let mut stmt = conn
            .prepare(
                "SELECT before_hash, after_hash FROM tool_file_snapshots
                 WHERE session_id = ?1 AND message_id IN
                   (SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2)",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![session_id, boundary], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut seen = HashSet::new();
        for row in rows {
            let (before, after) = row.map_err(|e| e.to_string())?;
            if let Some(b) = before {
                if seen.insert(b.clone()) {
                    stats.candidate_blob_hashes.push(b);
                }
            }
            if seen.insert(after.clone()) {
                stats.candidate_blob_hashes.push(after);
            }
        }
    }

    // 3. 统计关联记录条数（供前端提示）
    stats.messages = stats.message_ids.len();
    stats.tool_events = conn
        .query_row(
            "SELECT COUNT(*) FROM tool_events WHERE message_id IN
               (SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2)",
            params![session_id, boundary],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;
    stats.snapshots = conn
        .query_row(
            "SELECT COUNT(*) FROM tool_file_snapshots WHERE session_id = ?1 AND message_id IN
               (SELECT id FROM messages WHERE session_id = ?1 AND seq >= ?2)",
            params![session_id, boundary],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;
    stats.runs = conn
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE session_id = ?1 AND id NOT IN
               (SELECT DISTINCT run_id FROM messages WHERE session_id = ?1 AND run_id IS NOT NULL AND seq < ?2)",
            params![session_id, boundary],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;

    // 4. 执行物理删除（复用已有的级联删除逻辑，seq - 1 即删除 boundary 及其之后全部）
    delete_messages_after(conn, session_id, boundary - 1)?;
    conn.execute(
        "DELETE FROM runs WHERE session_id = ?1 AND id NOT IN
           (SELECT DISTINCT run_id FROM messages WHERE session_id = ?1 AND run_id IS NOT NULL)",
        params![session_id],
    )
    .map_err(|e| e.to_string())?;

    Ok(stats)
}

/// 统计指定 blob 哈希在全部分库快照中的引用数（用于 CAS blob 的安全物理删除）
///
/// 仅当引用数为 0 时才可删除 blob，否则会破坏未撤回历史的文件还原能力。
pub fn count_snapshot_blob_references(conn: &Connection, hash: &str) -> Result<usize, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM tool_file_snapshots WHERE before_hash = ?1 OR after_hash = ?1",
        params![hash],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n.max(0) as usize)
    .map_err(|e| e.to_string())
}

/// 按照人机交互轮次（Turn，以 message_id 为原子单元）维护 50 轮滑动窗口。
/// 当会话中快照所属的不同轮次数超过 max_turns 时，原子淘汰最老的多余轮次快照元数据。
pub fn prune_session_snapshots_sliding_window(
    conn: &Connection,
    session_id: &str,
    max_turns: usize,
) -> Result<usize, String> {
    if max_turns == 0 {
        return Ok(0);
    }

    // 1. 查询当前会话中所有包含快照的 message_id，按最早创建时间升序排列
    let mut stmt = conn
        .prepare(
            "SELECT message_id, MIN(created_at) as first_seen
             FROM tool_file_snapshots
             WHERE session_id = ?1
             GROUP BY message_id
             ORDER BY first_seen ASC",
        )
        .map_err(|e| e.to_string())?;

    let turn_ids: Vec<String> = stmt
        .query_map(params![session_id], |r| r.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    if turn_ids.len() <= max_turns {
        return Ok(0);
    }

    let excess_count = turn_ids.len() - max_turns;
    let evicted_turns = &turn_ids[..excess_count];

    let mut deleted_count = 0usize;
    for mid in evicted_turns {
        let n = conn
            .execute(
                "DELETE FROM tool_file_snapshots WHERE session_id = ?1 AND message_id = ?2",
                params![session_id, mid],
            )
            .map_err(|e| e.to_string())?;
        deleted_count += n;
    }

    Ok(deleted_count)
}

/// 收集数据库中所有有效引用的 CAS 哈希集合（用于后台 GC 对比）
pub fn collect_active_snapshot_hashes(conn: &Connection) -> Result<std::collections::HashSet<String>, String> {
    let mut hashes = std::collections::HashSet::new();
    let mut stmt = conn
        .prepare(
            "SELECT before_hash FROM tool_file_snapshots WHERE before_hash IS NOT NULL
             UNION
             SELECT after_hash FROM tool_file_snapshots",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;

    for h in rows {
        if let Ok(hash) = h {
            if !hash.is_empty() {
                hashes.insert(hash);
            }
        }
    }

    Ok(hashes)
}

/// 多维度查询全景活动日志（工具调用、对话消息、系统通知）与异常审计记录
pub fn query_tool_logs(conn: &Connection, filter: &ToolLogFilter) -> Result<ToolLogQueryResult, String> {
    let page = filter.page.unwrap_or(1).max(1);
    let page_size = filter.page_size.unwrap_or(30).clamp(1, 200);
    let offset = (page - 1) * page_size;

    let category = filter.category.as_deref().unwrap_or("all");
    let is_tool_only = category == "tool"
        || (filter.tool_name.is_some()
            && filter.tool_name.as_deref() != Some("all")
            && !["用户消息", "AI 答复", "系统通知"].contains(&filter.tool_name.as_deref().unwrap_or("")));
    let is_conv_only = category == "conversation" || category == "message";

    let has_sessions: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    let source_sql = if has_sessions {
        if is_tool_only {
            r#"
            SELECT
                'tool' as log_type,
                te.id as id,
                te.message_id as message_id,
                te.tool_name as tool_name,
                te.tool_call_id as tool_call_id,
                te.params_json as params_json,
                te.result_text as result_text,
                te.status as status,
                te.approval_scope as approval_scope,
                te.created_at as created_at,
                te.subprocess_id as subprocess_id,
                s.id as session_id,
                s.title as session_title,
                s.project_id as project_id,
                p.name as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM tool_events te
            JOIN messages m ON te.message_id = m.id
            JOIN sessions s ON m.session_id = s.id
            LEFT JOIN projects p ON s.project_id = p.id
            "#.to_string()
        } else if is_conv_only {
            r#"
            SELECT
                m.role as log_type,
                m.id as id,
                m.id as message_id,
                CASE m.role
                    WHEN 'user' THEN '用户消息'
                    WHEN 'assistant' THEN 'AI 答复'
                    WHEN 'system' THEN '系统通知'
                    ELSE m.role
                END as tool_name,
                m.tool_call_id as tool_call_id,
                ('{"role":"' || m.role || '"}') as params_json,
                m.content as result_text,
                CASE
                    WHEN m.role = 'system' AND (m.content LIKE '%⚠️%' OR m.content LIKE '%error%' OR m.content LIKE '%fail%' OR m.content LIKE '%失败%') THEN 'failed'
                    ELSE 'success'
                END as status,
                NULL as approval_scope,
                m.created_at as created_at,
                NULL as subprocess_id,
                s.id as session_id,
                s.title as session_title,
                s.project_id as project_id,
                p.name as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM messages m
            JOIN sessions s ON m.session_id = s.id
            LEFT JOIN projects p ON s.project_id = p.id
            WHERE (m.role IN ('user', 'system') OR (m.role = 'assistant' AND (COALESCE(TRIM(m.content), '') != '' OR COALESCE(TRIM(m.reasoning), '') != '')))
            "#.to_string()
        } else {
            r#"
            SELECT
                'tool' as log_type,
                te.id as id,
                te.message_id as message_id,
                te.tool_name as tool_name,
                te.tool_call_id as tool_call_id,
                te.params_json as params_json,
                te.result_text as result_text,
                te.status as status,
                te.approval_scope as approval_scope,
                te.created_at as created_at,
                te.subprocess_id as subprocess_id,
                s.id as session_id,
                s.title as session_title,
                s.project_id as project_id,
                p.name as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM tool_events te
            JOIN messages m ON te.message_id = m.id
            JOIN sessions s ON m.session_id = s.id
            LEFT JOIN projects p ON s.project_id = p.id
            UNION ALL
            SELECT
                m.role as log_type,
                m.id as id,
                m.id as message_id,
                CASE m.role
                    WHEN 'user' THEN '用户消息'
                    WHEN 'assistant' THEN 'AI 答复'
                    WHEN 'system' THEN '系统通知'
                    ELSE m.role
                END as tool_name,
                m.tool_call_id as tool_call_id,
                ('{"role":"' || m.role || '"}') as params_json,
                m.content as result_text,
                CASE
                    WHEN m.role = 'system' AND (m.content LIKE '%⚠️%' OR m.content LIKE '%error%' OR m.content LIKE '%fail%' OR m.content LIKE '%失败%') THEN 'failed'
                    ELSE 'success'
                END as status,
                NULL as approval_scope,
                m.created_at as created_at,
                NULL as subprocess_id,
                s.id as session_id,
                s.title as session_title,
                s.project_id as project_id,
                p.name as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM messages m
            JOIN sessions s ON m.session_id = s.id
            LEFT JOIN projects p ON s.project_id = p.id
            WHERE (m.role IN ('user', 'system') OR (m.role = 'assistant' AND (COALESCE(TRIM(m.content), '') != '' OR COALESCE(TRIM(m.reasoning), '') != '')))
            "#.to_string()
        }
    } else {
        if is_tool_only {
            r#"
            SELECT
                'tool' as log_type,
                te.id as id,
                te.message_id as message_id,
                te.tool_name as tool_name,
                te.tool_call_id as tool_call_id,
                te.params_json as params_json,
                te.result_text as result_text,
                te.status as status,
                te.approval_scope as approval_scope,
                te.created_at as created_at,
                te.subprocess_id as subprocess_id,
                m.session_id as session_id,
                '' as session_title,
                NULL as project_id,
                NULL as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM tool_events te
            JOIN messages m ON te.message_id = m.id
            "#.to_string()
        } else if is_conv_only {
            r#"
            SELECT
                m.role as log_type,
                m.id as id,
                m.id as message_id,
                CASE m.role
                    WHEN 'user' THEN '用户消息'
                    WHEN 'assistant' THEN 'AI 答复'
                    WHEN 'system' THEN '系统通知'
                    ELSE m.role
                END as tool_name,
                m.tool_call_id as tool_call_id,
                ('{"role":"' || m.role || '"}') as params_json,
                m.content as result_text,
                CASE
                    WHEN m.role = 'system' AND (m.content LIKE '%⚠️%' OR m.content LIKE '%error%' OR m.content LIKE '%fail%' OR m.content LIKE '%失败%') THEN 'failed'
                    ELSE 'success'
                END as status,
                NULL as approval_scope,
                m.created_at as created_at,
                NULL as subprocess_id,
                m.session_id as session_id,
                '' as session_title,
                NULL as project_id,
                NULL as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM messages m
            WHERE (m.role IN ('user', 'system') OR (m.role = 'assistant' AND (COALESCE(TRIM(m.content), '') != '' OR COALESCE(TRIM(m.reasoning), '') != '')))
            "#.to_string()
        } else {
            r#"
            SELECT
                'tool' as log_type,
                te.id as id,
                te.message_id as message_id,
                te.tool_name as tool_name,
                te.tool_call_id as tool_call_id,
                te.params_json as params_json,
                te.result_text as result_text,
                te.status as status,
                te.approval_scope as approval_scope,
                te.created_at as created_at,
                te.subprocess_id as subprocess_id,
                m.session_id as session_id,
                '' as session_title,
                NULL as project_id,
                NULL as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM tool_events te
            JOIN messages m ON te.message_id = m.id
            UNION ALL
            SELECT
                m.role as log_type,
                m.id as id,
                m.id as message_id,
                CASE m.role
                    WHEN 'user' THEN '用户消息'
                    WHEN 'assistant' THEN 'AI 答复'
                    WHEN 'system' THEN '系统通知'
                    ELSE m.role
                END as tool_name,
                m.tool_call_id as tool_call_id,
                ('{"role":"' || m.role || '"}') as params_json,
                m.content as result_text,
                CASE
                    WHEN m.role = 'system' AND (m.content LIKE '%⚠️%' OR m.content LIKE '%error%' OR m.content LIKE '%fail%' OR m.content LIKE '%失败%') THEN 'failed'
                    ELSE 'success'
                END as status,
                NULL as approval_scope,
                m.created_at as created_at,
                NULL as subprocess_id,
                m.session_id as session_id,
                '' as session_title,
                NULL as project_id,
                NULL as project_name,
                m.reasoning as reasoning,
                m.role as role,
                m.content as content
            FROM messages m
            WHERE (m.role IN ('user', 'system') OR (m.role = 'assistant' AND (COALESCE(TRIM(m.content), '') != '' OR COALESCE(TRIM(m.reasoning), '') != '')))
            "#.to_string()
        }
    };

    let mut where_clauses: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();

    if has_sessions {
        if let Some(ref pid) = filter.project_id {
            let trimmed = pid.trim();
            if !trimmed.is_empty() && trimmed != "all" {
                if trimmed == "unassigned" {
                    where_clauses.push("(u.project_id IS NULL OR u.project_id = '')".to_string());
                } else {
                    params.push(rusqlite::types::Value::Text(trimmed.to_string()));
                    where_clauses.push(format!("u.project_id = ?{}", params.len()));
                }
            }
        }
    }

    if let Some(ref sid) = filter.session_id {
        let trimmed = sid.trim();
        if !trimmed.is_empty() && trimmed != "all" {
            params.push(rusqlite::types::Value::Text(trimmed.to_string()));
            where_clauses.push(format!("u.session_id = ?{}", params.len()));
        }
    }

    if let Some(ref status) = filter.status {
        let trimmed = status.trim();
        match trimmed {
            "all" | "" => {}
            "error_only" => {
                where_clauses.push("u.status IN ('failed', 'denied', 'timeout')".to_string());
            }
            other => {
                params.push(rusqlite::types::Value::Text(other.to_string()));
                where_clauses.push(format!("u.status = ?{}", params.len()));
            }
        }
    }

    if let Some(ref tool) = filter.tool_name {
        let trimmed = tool.trim();
        if !trimmed.is_empty() && trimmed != "all" {
            params.push(rusqlite::types::Value::Text(trimmed.to_string()));
            where_clauses.push(format!("u.tool_name = ?{}", params.len()));
        }
    }

    if let Some(ref kw) = filter.keyword {
        let trimmed = kw.trim();
        if !trimmed.is_empty() {
            let pattern = format!("%{trimmed}%");
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p1 = params.len();
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p2 = params.len();
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p3 = params.len();
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p4 = params.len();
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p5 = params.len();
            params.push(rusqlite::types::Value::Text(pattern.clone()));
            let p6 = params.len();
            where_clauses.push(format!(
                "(u.params_json LIKE ?{p1} OR u.result_text LIKE ?{p2} OR u.session_title LIKE ?{p3} OR u.tool_name LIKE ?{p4} OR u.reasoning LIKE ?{p5} OR u.content LIKE ?{p6})"
            ));
        }
    }

    if let Some(ref start_date) = filter.start_date {
        let trimmed = start_date.trim();
        if !trimmed.is_empty() {
            let date_part = crate::text::clip_head(trimmed, 10).0;
            params.push(rusqlite::types::Value::Text(date_part.to_string()));
            where_clauses.push(format!("substr(u.created_at, 1, 10) >= ?{}", params.len()));
        }
    }

    if let Some(ref end_date) = filter.end_date {
        let trimmed = end_date.trim();
        if !trimmed.is_empty() {
            let date_part = crate::text::clip_head(trimmed, 10).0;
            params.push(rusqlite::types::Value::Text(date_part.to_string()));
            where_clauses.push(format!("substr(u.created_at, 1, 10) <= ?{}", params.len()));
        }
    }

    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    // 1. 查询当前条件下的总数与异常数
    let count_sql = format!(
        "SELECT COUNT(*), COUNT(CASE WHEN u.status != 'success' THEN 1 END)
         FROM ({source_sql}) u
         {where_sql}"
    );
    let (total_count, error_count): (u32, u32) = {
        let mut count_stmt = conn.prepare(&count_sql).map_err(|e| e.to_string())?;
        count_stmt
            .query_row(rusqlite::params_from_iter(&params), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(|e| e.to_string())?
    };

    // 2. 查询分页列表
    let list_sql = format!(
        "SELECT u.id, u.message_id, u.tool_name, u.tool_call_id, u.params_json,
                u.result_text, u.status, u.approval_scope, u.created_at, u.subprocess_id,
                u.session_id, u.session_title, u.project_id, u.project_name,
                u.reasoning, u.log_type, u.role, u.content
         FROM ({source_sql}) u
         {where_sql}
         ORDER BY u.created_at DESC
         LIMIT ?{} OFFSET ?{}",
        params.len() + 1,
        params.len() + 2
    );

    let mut list_params = params.clone();
    list_params.push(rusqlite::types::Value::Integer(page_size as i64));
    list_params.push(rusqlite::types::Value::Integer(offset as i64));

    let mut list_stmt = conn.prepare(&list_sql).map_err(|e| e.to_string())?;
    let items: Vec<ToolLogItem> = list_stmt
        .query_map(rusqlite::params_from_iter(&list_params), |r| {
            let raw_params: String = r.get(4)?;
            let params_val = serde_json::from_str(&raw_params).unwrap_or(serde_json::Value::Null);
            Ok(ToolLogItem {
                id: r.get(0)?,
                message_id: r.get(1)?,
                tool_name: r.get(2)?,
                tool_call_id: r.get(3)?,
                params: params_val,
                result_text: r.get(5)?,
                status: r.get(6)?,
                approval_scope: r.get(7)?,
                created_at: r.get(8)?,
                subprocess_id: r.get(9)?,
                session_id: r.get(10)?,
                session_title: r.get(11)?,
                project_id: r.get(12)?,
                project_name: r.get(13)?,
                reasoning: r.get(14)?,
                log_type: r.get(15)?,
                role: r.get(16)?,
                content: r.get(17)?,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    // 3. 高频同款错误聚类统计（针对当前选定的项目/会话作用域及日期范围）
    let mut top_where: Vec<String> = vec!["te.status IN ('failed', 'denied', 'timeout')".to_string()];
    let mut top_params: Vec<rusqlite::types::Value> = Vec::new();
    if has_sessions {
        if let Some(ref pid) = filter.project_id {
            let trimmed = pid.trim();
            if !trimmed.is_empty() && trimmed != "all" {
                if trimmed == "unassigned" {
                    top_where.push("(s.project_id IS NULL OR s.project_id = '')".to_string());
                } else {
                    top_params.push(rusqlite::types::Value::Text(trimmed.to_string()));
                    top_where.push(format!("s.project_id = ?{}", top_params.len()));
                }
            }
        }
    }
    if let Some(ref sid) = filter.session_id {
        let trimmed = sid.trim();
        if !trimmed.is_empty() && trimmed != "all" {
            top_params.push(rusqlite::types::Value::Text(trimmed.to_string()));
            top_where.push(format!("m.session_id = ?{}", top_params.len()));
        }
    }
    if let Some(ref start_date) = filter.start_date {
        let trimmed = start_date.trim();
        if !trimmed.is_empty() {
            let date_part = crate::text::clip_head(trimmed, 10).0;
            top_params.push(rusqlite::types::Value::Text(date_part.to_string()));
            top_where.push(format!("substr(te.created_at, 1, 10) >= ?{}", top_params.len()));
        }
    }
    if let Some(ref end_date) = filter.end_date {
        let trimmed = end_date.trim();
        if !trimmed.is_empty() {
            let date_part = crate::text::clip_head(trimmed, 10).0;
            top_params.push(rusqlite::types::Value::Text(date_part.to_string()));
            top_where.push(format!("substr(te.created_at, 1, 10) <= ?{}", top_params.len()));
        }
    }
    let top_where_sql = format!("WHERE {}", top_where.join(" AND "));
    let top_sql = if has_sessions {
        format!(
            "SELECT te.tool_name,
                    substr(COALESCE(te.result_text, ''), 1, 140) as err_summary,
                    COUNT(*) as cnt,
                    COUNT(DISTINCT s.id) as s_cnt,
                    MAX(te.created_at) as latest_at
             FROM tool_events te
             JOIN messages m ON te.message_id = m.id
             JOIN sessions s ON m.session_id = s.id
             {top_where_sql}
             GROUP BY te.tool_name, substr(COALESCE(te.result_text, ''), 1, 140)
             ORDER BY cnt DESC
             LIMIT 10"
        )
    } else {
        format!(
            "SELECT te.tool_name,
                    substr(COALESCE(te.result_text, ''), 1, 140) as err_summary,
                    COUNT(*) as cnt,
                    COUNT(DISTINCT m.session_id) as s_cnt,
                    MAX(te.created_at) as latest_at
             FROM tool_events te
             JOIN messages m ON te.message_id = m.id
             {top_where_sql}
             GROUP BY te.tool_name, substr(COALESCE(te.result_text, ''), 1, 140)
             ORDER BY cnt DESC
             LIMIT 10"
        )
    };

    let mut top_stmt = conn.prepare(&top_sql).map_err(|e| e.to_string())?;
    let top_errors: Vec<TopErrorSummary> = top_stmt
        .query_map(rusqlite::params_from_iter(&top_params), |r| {
            let summary: String = r.get(1)?;
            let clean_summary = if summary.trim().is_empty() {
                "[未附带详细错误信息]".to_string()
            } else {
                summary
            };
            Ok(TopErrorSummary {
                tool_name: r.get(0)?,
                error_summary: clean_summary,
                count: r.get(2)?,
                session_count: r.get(3)?,
                latest_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

    let total_pages = if total_count == 0 {
        1
    } else {
        ((total_count as f64) / (page_size as f64)).ceil() as u32
    };

    Ok(ToolLogQueryResult {
        total_count,
        error_count,
        items,
        top_errors,
        page,
        page_size,
        total_pages,
    })
}

// ---------- 物理空间回收与维护 ----------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    pub page_size: usize,
    pub page_count: usize,
    pub freelist_count: usize,
    pub file_size_bytes: u64,
    pub wal_size_bytes: u64,
}

pub fn get_db_stats(conn: &Connection, db_path: Option<&Path>) -> Result<DbStats, String> {
    let page_size: usize = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap_or(4096);
    let page_count: usize = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
    let freelist_count: usize = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
    let file_size_bytes = db_path
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(page_count as u64 * page_size as u64);
    let wal_size_bytes = db_path
        .and_then(|p| {
            let mut wal_path = p.to_path_buf().into_os_string();
            wal_path.push("-wal");
            std::fs::metadata(wal_path).ok()
        })
        .map(|m| m.len())
        .unwrap_or(0);

    Ok(DbStats {
        page_size,
        page_count,
        freelist_count,
        file_size_bytes,
        wal_size_bytes,
    })
}

pub fn reclaim_freelist_pages(conn: &Connection, target_pages: Option<usize>) -> Result<usize, String> {
    let freelist_before: usize = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    if freelist_before == 0 {
        return Ok(0);
    }
    if let Some(pages) = target_pages {
        let _ = conn.execute(&format!("PRAGMA incremental_vacuum({pages})"), []);
    } else {
        let _ = conn.execute("PRAGMA incremental_vacuum", []);
    }
    let freelist_after: usize = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    Ok(freelist_before.saturating_sub(freelist_after))
}

pub fn vacuum_database(conn: &Connection) -> Result<(), String> {
    conn.execute("VACUUM", []).map_err(|e| format!("VACUUM 执行失败: {e}"))?;
    let _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)", []);
    Ok(())
}

/// 仅做 WAL 回收，不做 VACUUM（2026-12-04 新增）。
///
/// 背景：`VACUUM` 代价极高（39MB 库实测阻塞 933ms），只能在用户显式触发时执行；
/// 但 WAL 膨胀是**纯增量**问题 —— 本机观察 catalog 的 `-wal` 达 25MB，纯粹因为长期
/// 没有 checkpoint 而无人回收。`wal_checkpoint(TRUNCATE)` 代价极小（只做页回写+截断），
/// 可在启动后延迟触发与退出前安全执行。
///
/// 失败一律忽略：checkpoint 是**尽力而为的维护动作**，不能因为它失败而影响主流程
/// （例如有其他连接正持有读事务时，checkpoint 可能返回 BUSY）。
pub fn checkpoint_connection(conn: &Connection) {
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
}

/// 对会话分库做一次 WAL 回收（**不接收 catalog 连接，绝不持 st.db**）。
///
/// 锁纪律：本函数只打开各分库的独立连接，调用方不得在持有 `state.db` 时调用它
/// —— 否则会重演「持锁扫 382 个分库 → 打开会话卡死」的历史 bug。
///
/// 限流：只处理**最近活跃**且 WAL 确实偏大的库（`min_wal_bytes` 门槛），
/// 并用 `deadline` 强制上限。理由：全量 382 个分库即便不持锁也是数秒级 CPU/IO，
/// 一次性全扫违背「后台维护不得抢占交互资源」的原则；陈旧库的 WAL 留着无害，
/// 等它下次被打开时自然截断即可。
///
/// 返回 (成功数, 跳过数)；失败一律忽略（checkpoint 是尽力而为的维护动作）。
pub fn checkpoint_session_dbs(
    data_dir: &std::path::Path,
    min_wal_bytes: u64,
    deadline: std::time::Duration,
) -> (usize, usize) {
    let mut ok = 0usize;
    let mut skip = 0usize;
    let started = std::time::Instant::now();
    let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) else {
        return (ok, skip);
    };
    // 先收集候选（库路径 + WAL 大小），按 WAL 从大到小处理：收益最高的先做，
    // 时间预算耗尽时损失最小。
    let mut candidates: Vec<(u64, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let db_path = entry.path().join("session.db");
        if !db_path.exists() {
            continue;
        }
        let mut wal_path = db_path.clone().into_os_string();
        wal_path.push("-wal");
        let wal_size = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        if wal_size == 0 || wal_size < min_wal_bytes {
            skip += 1;
            continue;
        }
        candidates.push((wal_size, db_path));
    }
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0));

    for (_, db_path) in candidates {
        if started.elapsed() >= deadline {
            skip += 1;
            continue;
        }
        match rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        ) {
            Ok(conn) => {
                let _ = conn.busy_timeout(std::time::Duration::from_millis(300));
                match conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
                    Ok(_) => ok += 1,
                    Err(_) => skip += 1,
                }
            }
            Err(_) => skip += 1,
        }
    }
    (ok, skip)
}

pub fn list_mcp_servers(conn: &Connection) -> Result<Vec<crate::mcp::McpServerConfig>, String> {
    let mut stmt = conn
        .prepare("SELECT id, name, command, args, env, enabled, created_at, updated_at FROM mcp_servers ORDER BY created_at ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let command: String = row.get(2)?;
            let args_raw: String = row.get(3)?;
            let env_raw: String = row.get(4)?;
            let enabled: i64 = row.get(5)?;
            let created_at: String = row.get(6)?;
            let updated_at: String = row.get(7)?;
            let args: Vec<String> = serde_json::from_str(&args_raw).unwrap_or_default();
            let env: std::collections::HashMap<String, String> = serde_json::from_str(&env_raw).unwrap_or_default();
            Ok(crate::mcp::McpServerConfig {
                id,
                name,
                command,
                args,
                env,
                enabled: enabled != 0,
                created_at,
                updated_at,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut list = Vec::new();
    for r in rows {
        if let Ok(item) = r {
            list.push(item);
        }
    }
    Ok(list)
}

pub fn save_mcp_server(conn: &Connection, cfg: &crate::mcp::McpServerConfig) -> Result<(), String> {
    let args_raw = serde_json::to_string(&cfg.args).unwrap_or_else(|_| "[]".to_string());
    let env_raw = serde_json::to_string(&cfg.env).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        r#"INSERT INTO mcp_servers (id, name, command, args, env, enabled, created_at, updated_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
           ON CONFLICT(id) DO UPDATE SET
             name = excluded.name,
             command = excluded.command,
             args = excluded.args,
             env = excluded.env,
             enabled = excluded.enabled,
             updated_at = excluded.updated_at"#,
        params![
            cfg.id,
            cfg.name,
            cfg.command,
            args_raw,
            env_raw,
            if cfg.enabled { 1 } else { 0 },
            cfg.created_at,
            cfg.updated_at
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_mcp_server(conn: &Connection, id: &str) -> Result<bool, String> {
    let affected = conn
        .execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(affected > 0)
}



/// 旧路径：LLM 请求审计写入会话库/主库的 llm_requests 表（含 lean payload 瘦身）。
/// 三库分离后写入已切换到 store::logs（日志库，大字段外置）；
/// 此函数保留作为 storage.mode=single 回滚通路的写路径，日常不调用。
#[allow(dead_code)]
pub fn save_llm_request_trace(
    conn: &Connection,
    session_id: &str,
    message_id: &str,
    run_id: Option<&str>,
    model: &str,
    endpoint: &str,
    payload_json: &str,
) -> Result<(), String> {
    let id = uuid::Uuid::new_v4().to_string();
    let created_at = now();

    // 选项 A：大型 Payload 精简，避免历史消息重复累加吞噬磁盘空间
    let lean_payload = if payload_json.len() > 8192 {
        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(payload_json) {
            if let Some(msgs) = val.get_mut("messages").and_then(|m| m.as_array_mut()) {
                if msgs.len() > 4 {
                    let total = msgs.len();
                    let kept: Vec<serde_json::Value> = vec![
                        msgs[0].clone(),
                        msgs[1].clone(),
                        serde_json::json!({
                            "role": "system",
                            "content": format!("[...省略中间 {} 条历史消息以节省磁盘空间...]", total - 4)
                        }),
                        msgs[total - 2].clone(),
                        msgs[total - 1].clone(),
                    ];
                    *msgs = kept;
                }
            }
            let clipped = crate::text::clip_head_bytes(payload_json, 8192).0;
            serde_json::to_string(&val).unwrap_or_else(|_| clipped.to_string())
        } else {
            crate::text::clip_head_bytes(payload_json, 8192).0.to_string()
        }
    } else {
        payload_json.to_string()
    };

    conn.execute(
        r#"INSERT INTO llm_requests (id, session_id, message_id, run_id, model, endpoint, payload_json, created_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
        params![id, session_id, message_id, run_id, model, endpoint, lean_payload, created_at],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn get_llm_request_trace(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<LlmRequestTrace>, String> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, session_id, message_id, run_id, model, endpoint, payload_json, created_at
               FROM llm_requests
               WHERE message_id = ?1
               ORDER BY created_at DESC
               LIMIT 1"#,
        )
        .map_err(|e| e.to_string())?;

    let trace = stmt
        .query_row(params![message_id], |row| {
            Ok(LlmRequestTrace {
                id: row.get(0)?,
                session_id: row.get(1)?,
                message_id: row.get(2)?,
                run_id: row.get(3)?,
                model: row.get(4)?,
                endpoint: row.get(5)?,
                payload_json: row.get(6)?,
                created_at: row.get(7)?,
            })
        })
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(trace)
}

pub fn set_session_last_run_status(conn: &Connection, session_id: &str, status: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE sessions SET last_run_status = ?2 WHERE id = ?1",
        params![session_id, status],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- 未读标记（unread_kind）----------
//
// 语义：NULL = 无未读；'completed' = 正常完成待查看（蓝点）；'aborted' = 中断待查看（黄点）。
// 口径：只记顶层会话（parent_session_id 为空）；子会话结束一律折算到父会话。
// 优先级：'aborted' 覆盖 'completed'，反向不覆盖 —— 同会话两种并存时以黄点（中断）为准。

/// 置位未读。`kind` 只接受 "completed" / "aborted"。
///
/// 幂等与优先级规则：已为 'aborted' 的会话不会再被 'completed' 降级；
/// 已是同一 kind 时直接返回（不重复写库）。
/// 顶层会话判定在此内建：查不到对方 `parent_session_id` 或非空则直接跳过（返回 Ok(())）。
pub fn mark_session_unread(conn: &Connection, session_id: &str, kind: &str) -> Result<bool, String> {
    if kind != "completed" && kind != "aborted" {
        return Err(format!("非法的未读类型: {kind}"));
    }
    // 单条 UPDATE 完成「顶层判定 + 优先级判定 + 写入」，避免先读后写的竞态与额外往返。
    // parent_session_id 为 NULL 或空串都视作顶层（历史数据存在空串写法）。
    // 返回 affected == 0 表示「目标非顶层会话」或「已是同等/更高级状态」，无需广播。
    let affected = conn
        .execute(
            "UPDATE sessions SET unread_kind = ?2
             WHERE id = ?1
               AND (parent_session_id IS NULL OR parent_session_id = '')
               AND (?2 = 'aborted' OR unread_kind IS NULL OR unread_kind <> 'aborted')",
            params![session_id, kind],
        )
        .map_err(|e| e.to_string())?;
    Ok(affected > 0)
}

/// 清除未读（用户点进该会话查看即调用）。
///
/// 返回 `true` 表示确实清掉了一条未读（用于避免无未读时也广播一次事件）。
pub fn clear_session_unread(conn: &Connection, session_id: &str) -> Result<bool, String> {
    let affected = conn
        .execute(
            "UPDATE sessions SET unread_kind = NULL WHERE id = ?1 AND unread_kind IS NOT NULL",
            params![session_id],
        )
        .map_err(|e| e.to_string())?;
    Ok(affected > 0)
}

/// 是否存在任一未读的顶层会话（托盘/任务栏红点的唯一判定依据）。
pub fn has_any_unread(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT count(*) FROM sessions
         WHERE unread_kind IS NOT NULL
           AND (parent_session_id IS NULL OR parent_session_id = '')",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|c| c > 0)
    .unwrap_or(false)
}

/// 未读顶层会话总数（供日志/调试与未来数字角标复用）。
pub fn count_unread(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM sessions
         WHERE unread_kind IS NOT NULL
           AND (parent_session_id IS NULL OR parent_session_id = '')",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// 崩溃对账候选：上次运行停在 running/pending 的顶层会话。
///
/// 进程崩溃（被杀 / panic / 断电）时收尾代码根本没有执行机会，这些 run 会永远留在
/// running 状态；下次启动时它们必然不可能还活着，故一律视为「异常中断待查看」。
pub fn list_crash_candidates(conn: &Connection) -> Vec<String> {
    conn.prepare(
        "SELECT id FROM sessions
         WHERE last_run_status IN ('running', 'pending')
           AND (parent_session_id IS NULL OR parent_session_id = '')",
    )
    .and_then(|mut stmt| {
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect::<Vec<String>>())
    })
    .unwrap_or_default()
}

/// 未读标记纠正候选：`unread_kind = 'aborted'` 但 `last_run_status = 'done'` 的顶层会话。
///
/// 用于修复 2026-12-11 的历史脏数据：`session_kv.termination_cause` 早前只写不删，
/// 一次可恢复失败（llm_transport 重试后成功）会让该会话被永久标成中断，而 run 实际是 done。
pub fn list_aborted_but_done(conn: &Connection) -> Vec<String> {
    conn.prepare(
        "SELECT id FROM sessions
         WHERE unread_kind = 'aborted'
           AND last_run_status = 'done'
           AND (parent_session_id IS NULL OR parent_session_id = '')",
    )
    .and_then(|mut stmt| {
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect::<Vec<String>>())
    })
    .unwrap_or_default()
}

/// 把误标为中断的未读降级为已完成（历史脏数据纠正专用）。
///
/// 与 [`mark_session_unread`] 的区别：后者遵循「aborted 覆盖 completed、反向不覆盖」的优先级，
/// 因此**无法**用它把 aborted 降级。本函数是唯一允许 aborted → completed 的通路，
/// 仅限「last_run_status 已明确是 done」的会话，避免把真正中断的会话误降级。
pub fn downgrade_aborted_unread(conn: &Connection, session_id: &str) -> Result<bool, String> {
    let affected = conn
        .execute(
            "UPDATE sessions SET unread_kind = 'completed'
             WHERE id = ?1
               AND unread_kind = 'aborted'
               AND last_run_status = 'done'
               AND (parent_session_id IS NULL OR parent_session_id = '')",
            params![session_id],
        )
        .map_err(|e| e.to_string())?;
    Ok(affected > 0)
}

/// 扫描全部分库（sessions/*/session.db），收集其中仍在引用的快照哈希，并入传入的哈希集。
///
/// 性能约定（修复「重启后首次删除会话卡顿」）：
/// 此函数是纯文件系统 IO，冷启动（无文件缓存 + Defender 首扫）时最慢可达数秒，
/// 绝不能在持有主库锁（catalog）时调用——否则主线程上的同步命令会被整窗卡死。
pub fn collect_snapshot_hashes_from_session_dbs(
    data_dir: &std::path::Path,
    mut hashes: std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let sessions_dir = data_dir.join("sessions");
    if let Ok(entries) = std::fs::read_dir(sessions_dir) {
        for entry in entries.flatten() {
            let db_path = entry.path().join("session.db");
            if db_path.exists() {
                if let Ok(conn) = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    if let Ok(session_hashes) = collect_active_snapshot_hashes(&conn) {
                        hashes.extend(session_hashes);
                    }
                }
            }
        }
    }
    hashes
}

pub fn fork_session_sharded(
    catalog_conn: &Connection,
    src_conn: &Connection,
    dst_conn: &Connection,
    source_session_id: &str,
    new_session_id: &str,
    target_message_id: &str,
    new_title: Option<&str>,
    include_target: bool,
) -> Result<Session, String> {
    let source_session = get_session(catalog_conn, source_session_id)?
        .ok_or_else(|| format!("未找到原会话: {}", source_session_id))?;

    let (target_seq, target_role): (i64, String) = src_conn
        .query_row(
            "SELECT seq, role FROM messages WHERE id = ?1",
            params![target_message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("未找到指定消息节点: {}", e))?;

    let max_seq = if !include_target {
        target_seq - 1
    } else if target_role == "assistant" {
        let mut check_seq = target_seq;
        let mut stmt = src_conn
            .prepare(
                "SELECT seq, role FROM messages WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![source_session_id, target_seq], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            if row.1 == "tool" {
                check_seq = row.0;
            } else {
                break;
            }
        }
        check_seq
    } else {
        target_seq
    };

    let title = if let Some(t) = new_title.filter(|s| !s.trim().is_empty()) {
        t.trim().to_string()
    } else {
        format!("[分支] {}", source_session.title)
    };

    let now_str = now();
    let ws_path = if source_session.is_temp {
        source_session
            .source_workspace
            .clone()
            .unwrap_or_else(|| source_session.workspace_path.clone())
    } else {
        source_session.workspace_path.clone()
    };

    catalog_conn.execute(
        "INSERT INTO sessions (
            id, title, workspace_path, access_mode, project_id, status,
            last_message_at, created_at, updated_at, is_temp,
            temp_code, temp_root, source_workspace, merged_seq, merged_pending,
            parent_session_id, session_type, subagent_role, subagent_task,
            context_token_limit, last_reported_msg_id, auto_report,
            trigger_tool_event_id, provider_id, model_id, dispatch_rule,
            image_provider_id, image_model_id, vision_provider_id, vision_model_id,
            decision_provider_id, decision_model_id,
            forked_from_session_id, forked_from_message_id, reasoning_effort, max_steps
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'active',
            ?6, ?6, ?6, 0,
            NULL, NULL, NULL, NULL, 0,
            NULL, 'main', NULL, NULL,
            ?7, NULL, 1,
            NULL, ?8, ?9, NULL,
            ?10, ?11, ?12, ?13,
            ?14, ?15,
            ?16, ?17, ?18, ?19
        )",
        params![
            new_session_id,
            title,
            ws_path,
            source_session.access_mode,
            source_session.project_id,
            now_str,
            source_session.context_token_limit.map(|v| v as i64),
            source_session.provider_id,
            source_session.model_id,
            source_session.image_provider_id,
            source_session.image_model_id,
            source_session.vision_provider_id,
            source_session.vision_model_id,
            source_session.decision_provider_id,
            source_session.decision_model_id,
            source_session_id,
            target_message_id,
            source_session.reasoning_effort,
            source_session.max_steps.map(|v| v as i64),
        ],
    )
    .map_err(|e| format!("创建分支会话失败: {}", e))?;

    let mut stmt = src_conn
        .prepare(
            "SELECT id, run_id, seq, role, content, reasoning, tool_calls_json, tool_call_id,
                    queued, usage_json, created_at, prompt_tokens, completion_tokens,
                    total_tokens, duration_ms, turn_duration_ms, attachments_json,
                    cached_tokens, is_estimated, runtime_anchor
             FROM messages
             WHERE session_id = ?1 AND seq <= ?2 AND queued = 0
             ORDER BY seq ASC",
        )
        .map_err(|e| e.to_string())?;

    let old_msgs = stmt
        .query_map(params![source_session_id, max_seq], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, Option<i64>>(12)?,
                r.get::<_, Option<i64>>(13)?,
                r.get::<_, Option<i64>>(14)?,
                r.get::<_, Option<i64>>(15)?,
                r.get::<_, Option<String>>(16)?,
                r.get::<_, Option<i64>>(17)?,
                r.get::<_, Option<i64>>(18)?,
                r.get::<_, Option<String>>(19)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    let mut id_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut new_seq: i64 = 1;

    for old in &old_msgs {
        let old_id = &old.0;
        let new_id = uuid::Uuid::new_v4().to_string();
        id_map.insert(old_id.clone(), new_id.clone());

        dst_conn.execute(
            "INSERT INTO messages (
                id, session_id, run_id, seq, role, content, reasoning,
                tool_calls_json, tool_call_id, queued, usage_json, created_at,
                prompt_tokens, completion_tokens, total_tokens, duration_ms,
                turn_duration_ms, attachments_json, cached_tokens, is_estimated, runtime_anchor
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20, ?21
            )",
            params![
                new_id,
                new_session_id,
                old.1,
                new_seq,
                old.3,
                old.4,
                old.5,
                old.6,
                old.7,
                old.8,
                old.9,
                old.10,
                old.11,
                old.12,
                old.13,
                old.14,
                old.15,
                old.16,
                old.17.unwrap_or(0),
                old.18.unwrap_or(0),
                old.19,
            ],
        )
        .map_err(|e| format!("复制消息失败: {}", e))?;

        new_seq += 1;
    }

    for (old_id, new_id) in &id_map {
        let mut ev_stmt = src_conn
            .prepare(
                "SELECT tool_name, tool_call_id, params_json, result_text, status,
                        approval_scope, created_at, subprocess_id
                 FROM tool_events WHERE message_id = ?1 ORDER BY rowid ASC",
            )
            .map_err(|e| e.to_string())?;

        let ev_rows = ev_stmt
            .query_map(params![old_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        for ev in ev_rows {
            let new_ev_id = uuid::Uuid::new_v4().to_string();
            dst_conn.execute(
                "INSERT INTO tool_events (
                    id, message_id, tool_name, tool_call_id, params_json,
                    result_text, status, approval_scope, created_at, subprocess_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    new_ev_id,
                    new_id,
                    ev.0,
                    ev.1,
                    ev.2,
                    ev.3,
                    ev.4,
                    ev.5,
                    ev.6,
                    ev.7,
                ],
            )
            .map_err(|e| format!("复制工具事件失败: {}", e))?;
        }
    }

    let mut comp_stmt = src_conn
        .prepare(
            "SELECT start_seq, end_seq, summary_markdown, tokens_before, created_at
             FROM session_compactions WHERE session_id = ?1 AND end_seq <= ?2 ORDER BY end_seq ASC",
        )
        .map_err(|e| e.to_string())?;

    let comp_rows = comp_stmt
        .query_map(params![source_session_id, max_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    for c in comp_rows {
        let new_comp_id = uuid::Uuid::new_v4().to_string();
        dst_conn.execute(
            "INSERT INTO session_compactions (
                id, session_id, start_seq, end_seq, summary_markdown, tokens_before, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![new_comp_id, new_session_id, c.0, c.1, c.2, c.3, c.4],
        )
        .map_err(|e| format!("复制压缩备忘失败: {}", e))?;
    }

    let mut rules_stmt = src_conn
        .prepare("SELECT kind, pattern, created_at FROM session_rules_t WHERE session_id = ?1")
        .map_err(|e| e.to_string())?;

    let rule_rows = rules_stmt
        .query_map(params![source_session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    for r in rule_rows {
        let new_rule_id = uuid::Uuid::new_v4().to_string();
        dst_conn.execute(
            "INSERT INTO session_rules_t (id, session_id, kind, pattern, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new_rule_id, new_session_id, r.0, r.1, r.2],
        )
        .map_err(|e| format!("复制审批规则失败: {}", e))?;
    }

    let mut kv_stmt = src_conn
        .prepare("SELECT key, value FROM session_kv WHERE session_id = ?1")
        .map_err(|e| e.to_string())?;

    let kv_rows = kv_stmt
        .query_map(params![source_session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    for (k, v) in kv_rows {
        dst_conn.execute(
            "INSERT INTO session_kv (session_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
            params![new_session_id, k, v],
        )
        .map_err(|e| format!("复制会话KV失败: {}", e))?;
    }

    get_session(catalog_conn, new_session_id)?.ok_or_else(|| "无法获取新创建的分支会话".to_string())
}
