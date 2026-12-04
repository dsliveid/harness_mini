use crate::models::{ApprovalRequest, ApprovalRule};
use crate::tools::ToolCtx;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::oneshot;

#[derive(Clone, Debug)]
pub enum Decision {
    AllowOnce,
    /// 本会话允许：写入该对话的审批规则并持久化，仅对该对话生效
    AllowSession,
    /// 步数扩展申请允许，携带有追加步数载荷
    AllowStepExtension(u32),
    Deny(Option<String>),
}

impl Decision {
    pub fn from_str(s: &str, reason: Option<String>) -> Option<Decision> {
        match s {
            "allow_once" => Some(Decision::AllowOnce),
            "allow_session" => Some(Decision::AllowSession),
            "allow_step_extension" => {
                let extra = reason.as_deref().and_then(|r| r.parse::<u32>().ok()).unwrap_or(20);
                Some(Decision::AllowStepExtension(extra))
            }
            "deny" => Some(Decision::Deny(reason)),
            _ => {
                if let Some(extra_str) = s.strip_prefix("allow_step_extension:") {
                    let extra = extra_str.parse::<u32>().unwrap_or(20);
                    return Some(Decision::AllowStepExtension(extra));
                }
                None
            }
        }
    }

    pub fn scope_str(&self) -> &'static str {
        match self {
            Decision::AllowOnce => "once",
            Decision::AllowSession => "session",
            Decision::AllowStepExtension(_) => "step_extension",
            Decision::Deny(_) => "denied",
        }
    }
}

/// 向 UI 发起审批并等待结果；超时（5 分钟）自动拒绝（无人值守安全）
pub async fn request_approval(
    _app: &tauri::AppHandle,
    state: &crate::AppState,
    req: ApprovalRequest,
) -> Decision {
    let (tx, rx) = oneshot::channel();
    state.approvals.lock().insert(
        req.event_id.clone(),
        crate::PendingApproval {
            session_id: req.session_id.clone(),
            owner_session_id: req.owner_session_id.clone(),
            req: req.clone(),
            settled: false,
            settled_note: None,
            tx,
        },
    );
    state.emit("approval:request", &req);

    match tokio::time::timeout(Duration::from_secs(300), rx).await {
        Ok(Ok(d)) => d,
        Ok(Err(_)) | Err(_) => {
            // 超时必须广播 resolved，否则前端会残留"幽灵待审批"（后端已清、卡片仍挂）
            state.approvals.lock().remove(&req.event_id);
            state.emit(
                "approval:resolved",
                &serde_json::json!({
                    "eventId": req.event_id,
                    "sessionId": req.session_id,
                    "decision": "denied",
                    "reason": "审批超时自动拒绝",
                }),
            );
            Decision::Deny(None)
        }
    }
}

/// 向 UI 发起步数扩展审批。
///
/// 行为约定（统一审批侧栏治理 v1.0）：
/// - 会话级护栏：同一 `session_id` 累计自动通过达 `AUTO_STEP_EXT_LIMIT`(3) 次后，转为纯人工等待（无倒计时）；
/// - 有自动额度时：下发 `deadline_ms`（30 秒），超时自动追加 `AUTO_STEP_EXT_EXTRA`(50) 步并原地热续跑，
///   条目置 `settled=true` 常驻侧栏，等待用户"我知道了"；
/// - 人工确认任意决策后，该会话计数重置为 0，重新享有自动额度。
pub async fn request_step_approval(
    _app: &tauri::AppHandle,
    state: &crate::AppState,
    mut req: ApprovalRequest,
) -> Decision {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // 1. 会话级护栏判定（仅判定不递增；递增在真正自动通过时进行）
    let has_auto_quota = {
        let counts = state.auto_step_ext_count.lock();
        counts.get(&req.session_id).copied().unwrap_or(0) < crate::AUTO_STEP_EXT_LIMIT
    };

    let (tx, mut rx) = oneshot::channel();

    if !has_auto_quota {
        // 纯人工等待：无倒计时（deadline_ms = 0），条目永久保留直至用户操作
        req.deadline_ms = 0;
        state.approvals.lock().insert(
            req.event_id.clone(),
            crate::PendingApproval {
                session_id: req.session_id.clone(),
                owner_session_id: req.owner_session_id.clone(),
                req: req.clone(),
                settled: false,
                settled_note: None,
                tx,
            },
        );
        state.emit("approval:request", &req);
        return match rx.await {
            Ok(d) => {
                // 人工确认 → 重置该会话自动额度
                state.auto_step_ext_count.lock().remove(&req.session_id);
                d
            }
            Err(_) => Decision::Deny(Some("审批通道已关闭".into())),
        };
    }

    // 2. 有自动额度：下发 30 秒权威截止时刻
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let deadline_ms = now_ms + crate::STEP_EXT_AUTO_APPROVE_SECS * 1000;
    req.deadline_ms = deadline_ms;
    let pause_flag = Arc::new(AtomicBool::new(false));
    state.approvals.lock().insert(
        req.event_id.clone(),
        crate::PendingApproval {
            session_id: req.session_id.clone(),
            owner_session_id: req.owner_session_id.clone(),
            req: req.clone(),
            settled: false,
            settled_note: None,
            tx,
        },
    );
    state.emit("approval:request", &req);

    // 3. 可重入 deadline 等待（支持「点查看暂停」转手动模式）
    let manual = loop {
        if pause_flag.load(Ordering::SeqCst) {
            break Some(true);
        }
        let now = chrono::Utc::now().timestamp_millis() as u64;
        if now >= deadline_ms {
            break Some(false); // 倒计时到期 → 自动通过
        }
        let remain = Duration::from_millis(deadline_ms.saturating_sub(now));
        match tokio::time::timeout(remain.min(Duration::from_millis(500)), &mut rx).await {
            Ok(Ok(d)) => {
                // 人工确认 → 重置该会话自动额度
                state.auto_step_ext_count.lock().remove(&req.session_id);
                return d;
            }
            Ok(Err(_)) => return Decision::Deny(Some("审批通道已关闭".into())),
            Err(_) => continue, // 500ms 回环，重查 pause 标志与截止时刻
        }
    };

    // 4. 手动模式（暂停后永不超时）：纯等待用户操作
    if manual == Some(true) {
        return match rx.await {
            Ok(d) => {
                state.auto_step_ext_count.lock().remove(&req.session_id);
                d
            }
            Err(_) => Decision::Deny(Some("审批通道已关闭".into())),
        };
    }

    // 5. 自动通过：计数 +1，条目置 settled 常驻（等待用户确认）
    {
        let mut counts = state.auto_step_ext_count.lock();
        let c = counts.entry(req.session_id.clone()).or_insert(0);
        *c += 1;
    }
    if let Some(p) = state.approvals.lock().get_mut(&req.event_id) {
        p.settled = true;
        p.settled_note = Some(format!(
            "已自动追加 {} 步并继续运行（本会话自动续跑 {}/{} 次）",
            crate::AUTO_STEP_EXT_EXTRA,
            state
                .auto_step_ext_count
                .lock()
                .get(&req.session_id)
                .copied()
                .unwrap_or(0),
            crate::AUTO_STEP_EXT_LIMIT
        ));
    }
    state.emit(
        "approval:auto_granted",
        &serde_json::json!({
            "eventId": req.event_id,
            "sessionId": req.session_id,
            "ownerSessionId": req.owner_session_id,
            "extraSteps": crate::AUTO_STEP_EXT_EXTRA,
        }),
    );
    Decision::AllowStepExtension(crate::AUTO_STEP_EXT_EXTRA)
}

/// 审批规则匹配
#[allow(dead_code)]
pub fn rule_matches(rule: &ApprovalRule, tool_name: &str, args: &Value, ctx: &ToolCtx) -> bool {
    match rule.kind.as_str() {
        "tool" => rule.pattern == tool_name,
        "command_prefix" => args
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c.trim_start().starts_with(rule.pattern.as_str()))
            .unwrap_or(false),
        "path_write" => args
            .get("path")
            .and_then(|p| p.as_str())
            .map(|p| {
                let norm = |s: &str| s.trim().replace('\\', "/").trim_start_matches("./").to_string();
                norm(p).starts_with(&norm(&rule.pattern))
            })
            .unwrap_or(false),
        _ => {
            let _ = ctx;
            false
        }
    }
}

/// 根据工具调用生成可记忆的规则
pub fn rule_for(tool_name: &str, args: &Value) -> (String, String) {
    if tool_name == "run_command" {
        let prefix = args
            .get("command")
            .and_then(|c| c.as_str())
            .and_then(|c| c.split_whitespace().next())
            .unwrap_or("")
            .to_string();
        ("command_prefix".into(), prefix)
    } else if args.get("path").is_some() {
        ("path_write".into(), args["path"].as_str().unwrap_or("").to_string())
    } else {
        ("tool".into(), tool_name.to_string())
    }
}
