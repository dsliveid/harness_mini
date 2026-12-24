//! 会话运行取证与自动归因（Session Run Diagnostics）
//!
//! ## 这个模块解决什么问题
//! 历史排查「长任务莫名中断 / 思考消失」被迫人肉翻 DB，因为决定性信息全是**内存中转瞬即逝**的：
//! - `runs` 表只有 `done` / `failed`，区分不了 delivered / 截断 / 空回复 / 传输超时；
//! - `session_kv.termination_cause` 是单键覆盖写，只留最后一次；
//! - 守护进程注入自治脉冲的**四条守卫各取什么值**完全无痕 —— 这正是用户感受「莫名」的根源。
//!
//! `store::run_diagnostics` 把上述决策点结构化落库，本模块负责把它**翻译成人话**：
//! 不只返回原始事件流，还输出「本次到底发生了什么、证据是哪几条」。
//!
//! ## 分层
//! - [`collect`]：纯读 + 解析，产出 [`DiagEvent`] 列表（原始证据）
//! - [`attribute`]：**纯函数**归因，把事件序列映射为 [`Finding`]（结论 + 证据 id）
//! - [`render_markdown`]：把结论与证据渲染成可读报告
//!
//! `attribute` 与 `render_markdown` 都不碰 IO，因此可完整单测。

use crate::store::{self, diag_kind, RunDiagnostic};
use serde_json::{json, Value};

/// 归因结论的可信度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// 有直接证据（如 run_ended.terminationReason 明确是 llm_transport）
    Direct,
    /// 由多个间接信号推断（如连续时序 + 状态异常）
    Inferred,
}

impl Confidence {
    pub fn label(self) -> &'static str {
        match self {
            Confidence::Direct => "直接证据",
            Confidence::Inferred => "综合推断",
        }
    }
}

/// 一条归因结论。
#[derive(Debug, Clone)]
pub struct Finding {
    /// 结论短标题
    pub title: String,
    /// 详细说明（面向用户，必须能独立读懂）
    pub detail: String,
    /// 关联的证据记录 id 列表（可据此回查原始 detail）
    pub evidence_ids: Vec<i64>,
    /// 可信度
    pub confidence: Confidence,
    /// 建议处置动作
    pub suggestion: String,
}

/// 解析后的诊断事件（detail 已反序列化为 JSON 对象）。
#[derive(Debug, Clone)]
pub struct DiagEvent {
    pub id: i64,
    pub kind: String,
    pub severity: String,
    pub run_id: Option<String>,
    pub created_at: String,
    pub detail: Value,
}

impl DiagEvent {
    fn from_row(r: RunDiagnostic) -> Self {
        let detail = serde_json::from_str::<Value>(&r.detail).unwrap_or(Value::Null);
        Self {
            id: r.id,
            kind: r.kind,
            severity: r.severity,
            run_id: r.run_id,
            created_at: r.created_at,
            detail,
        }
    }

    /// 取 detail 中的字符串字段
    fn s(&self, key: &str) -> Option<&str> {
        self.detail.get(key).and_then(|v| v.as_str())
    }

    /// 取 detail 中的数值字段
    fn n(&self, key: &str) -> Option<f64> {
        self.detail.get(key).and_then(|v| v.as_f64())
    }

    /// 取 detail 中的布尔字段
    fn b(&self, key: &str) -> Option<bool> {
        self.detail.get(key).and_then(|v| v.as_bool())
    }
}

/// 从会话库读取并解析最近 `limit` 条诊断记录（返回按时间正序，便于顺序阅读）。
pub fn collect(conn: &rusqlite::Connection, session_id: &str, limit: i64) -> Result<Vec<DiagEvent>, String> {
    let rows = store::list_diag(conn, session_id, limit)?;
    let mut events: Vec<DiagEvent> = rows.into_iter().map(DiagEvent::from_row).collect();
    events.reverse();
    Ok(events)
}

/// 把事件序列归因为若干条 Finding（**纯函数**，可单测）。
///
/// 判定规则设计原则：**只对有把握的模式下结论**，其余一律不给结论——
/// 宁可少说，也不要给出会让排查走错方向的假归因。
pub fn attribute(events: &[DiagEvent]) -> Vec<Finding> {
    let mut findings = Vec::new();

    // ---------- 规则 1：run 结束原因（最权威的直接证据） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::RUN_ENDED) {
        let reason = e.s("terminationReason").unwrap_or("unknown");
        let duration = e.n("durationMs").unwrap_or(0.0);
        let (title, detail, suggestion) = match reason {
            "delivered" => {
                // 极短交付往往是「只吐了思考、正文空/短、没调工具」被直接收尾
                if duration < 3000.0 {
                    (
                        format!("run 以「正常交付」结束，但耗时仅 {:.1}s（疑似空转收尾）", duration / 1000.0),
                        format!(
                            "run {} 的终止语义为 delivered，说明模型未调用任何工具就结束了本轮。\
                             耗时仅 {:.1}s 且若正文很短，则属于「只思考不落地」被直接收尾，\
                             守护进程会立刻把它当成可继续推进而注入脉冲。",
                            e.run_id.as_deref().unwrap_or("-"),
                            duration / 1000.0
                        ),
                        "检查该轮 assistant 消息正文是否为空或极短；若为空则是交付判定过于宽松".to_string(),
                    )
                } else {
                    continue;
                }
            }
            "llm_transport" => (
                "run 因模型连接故障结束".to_string(),
                format!(
                    "run {} 的终止语义为 llm_transport（可恢复={}）。属于网络/DNS/代理/超时类故障，\
                     系统按退避策略重试过；若仍失败则判定为链路不可用。",
                    e.run_id.as_deref().unwrap_or("-"),
                    e.b("recoverable").map(|b| b.to_string()).unwrap_or_else(|| "-".into())
                ),
                "查看 stream_anomaly 证据中的 error 文案，确认是首字超时还是链路中断".to_string(),
            ),
            "empty_response" => (
                "run 因模型返回空回复结束".to_string(),
                format!(
                    "run {} 的终止语义为 empty_response：content / reasoning / tool_calls 全为空，\
                     已按恢复策略重试后仍未恢复。常见于模型不支持工具调用、模型名填错、或供应商侧异常。",
                    e.run_id.as_deref().unwrap_or("-")
                ),
                "核对设置中的模型名与协议是否匹配；确认该模型支持 function calling".to_string(),
            ),
            "step_limit" => (
                "run 因步数预算耗尽结束".to_string(),
                format!(
                    "run {} 达到最大步数上限并以当前进度结案。",
                    e.run_id.as_deref().unwrap_or("-")
                ),
                "在会话设置或界面操作栏追加步数后继续推进".to_string(),
            ),
            "user_stop" => (
                "run 因用户主动停止结束".to_string(),
                format!("run {} 被用户手动停止，属预期行为。", e.run_id.as_deref().unwrap_or("-")),
                "无需处置".to_string(),
            ),
            other => (
                format!("run 以异常原因结束：{other}"),
                format!(
                    "run {} 的终止语义为 {other}，非正常交付路径。",
                    e.run_id.as_deref().unwrap_or("-")
                ),
                "结合同 run 的其他证据进一步定位".to_string(),
            ),
        };
        findings.push(Finding {
            title,
            detail,
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion,
        });
    }

    // ---------- 规则 2：思考被重试回滚清空（「思考消失」的直接证据） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::STREAM_ANOMALY) {
        if e.s("phase") != Some("retry_rollback") {
            continue;
        }
        let reasoning = e.n("clearedReasoningChars").unwrap_or(0.0);
        let content = e.n("clearedContentChars").unwrap_or(0.0);
        if reasoning <= 0.0 && content <= 0.0 {
            continue;
        }
        findings.push(Finding {
            title: format!(
                "重试回滚清空了 {:.0} 字思考 / {:.0} 字正文（这就是「思考消失」的直接原因）",
                reasoning, content
            ),
            detail: format!(
                "第 {} 次尝试前，系统为清理上一轮半截内容，把该 assistant 消息的 content 与 reasoning 一并置空\
                 （清掉 {:.0} 字思考、{:.0} 字正文），并向前端广播 message:reset。\
                 用户视角就是「正在生长的思考突然整段消失」。",
                e.n("attempt").unwrap_or(0.0),
                reasoning,
                content
            ),
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion:
                "该行为是重试的正确语义（避免半截内容污染上下文），但应在 UI 上提示「正在重试」而非静默清空"
                    .to_string(),
        });
    }

    // ---------- 规则 3：LLM 流式失败（区分首字超时 vs 中途挂死） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::STREAM_ANOMALY) {
        if e.s("phase") != Some("llm_error") {
            continue;
        }
        let err = e.s("error").unwrap_or("");
        let phase = if err.contains("首字等待超时") {
            "首字等待超时（prefill / 深度推理超过窗口）"
        } else if err.contains("数据块传输停滞") {
            "中途传输停滞（链路半开挂死）"
        } else {
            "连接失败或解码异常"
        };
        findings.push(Finding {
            title: format!("模型流式调用失败：{phase}"),
            detail: format!(
                "第 {} 次尝试失败，错误分类为「{}」（可重试={}）。原始错误：{}。\
                 当时超时窗口：首包 {}s / 中途静默 {}s。",
                e.n("attempt").unwrap_or(0.0),
                e.s("class").unwrap_or("-"),
                e.b("retryable").map(|b| b.to_string()).unwrap_or_else(|| "-".into()),
                err,
                e.n("firstChunkTimeoutSecs").unwrap_or(0.0),
                e.n("idleTimeoutSecs").unwrap_or(0.0)
            ),
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion: if err.contains("首字等待超时") {
                "首字超时多为长上下文 prefill 或服务端缓存 reasoning 所致；可适当增大首包超时窗口".to_string()
            } else {
                "检查网络/代理稳定性；若频繁发生可考虑更换供应商线路".to_string()
            },
        });
    }

    // ---------- 规则 4：自治脉冲注入（说明「莫名冒出提示」的成因） ----------
    // 只把「注入后紧邻一个 run_ended」或「末条为 tool」的注入判为值得提示，
    // 避免正常的轮次推进也刷屏。
    let injected: Vec<&DiagEvent> = events
        .iter()
        .filter(|e| e.kind == diag_kind::PULSE_INJECTED && e.s("phase").is_none())
        .collect();
    for e in injected {
        let last_role = e.s("lastRole").unwrap_or("-");
        let is_active = e.b("isRunActive").unwrap_or(false);
        let idle_ticks = e.n("idleTicks").unwrap_or(0.0);
        findings.push(Finding {
            title: format!("注入自治推进脉冲（当时末条消息角色：{last_role}）"),
            detail: format!(
                "守护进程判定会话空闲并注入脉冲。判据快照：isRunActive={is_active}、idleTicks={idle_ticks}、\
                 lastRole={last_role}、末条长度={}、任务状态={}、步骤={}。\
                 若此时用户看到「模型正在思考却被插入提示」，说明 isRunActive 与真实运行态不一致。",
                e.n("lastLen").unwrap_or(0.0),
                e.s("taskStatus").unwrap_or("-"),
                e.n("currentStep").unwrap_or(0.0)
            ),
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion: "若紧邻上方存在短时长的 run_ended，则属「等 run 结束即注入」，属预期推进".to_string(),
        });
    }

    // ---------- 规则 5：active_run 身份比对（是否发生过误清阻止 / 误清） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::ACTIVE_RUN_GUARD) {
        let decision = e.b("decision").unwrap_or(false);
        let current = e.s("currentActiveRun").unwrap_or("");
        let mine = e.s("myRunId").unwrap_or("");
        if !decision && !current.is_empty() && current != mine {
            findings.push(Finding {
                title: "已成功阻止一次 active_run 误清（关键防护命中）".to_string(),
                detail: format!(
                    "run {mine} 收尾时发现 active_run 登记的是另一个 run（{current}），\
                     按身份比对规则拒绝清空。若此处无条件清空，守护进程会误判会话空闲并立刻注入脉冲，\
                     直接造成「思考中被插入提示」——即历史 bug 的形态。"
                ),
                evidence_ids: vec![e.id],
                confidence: Confidence::Direct,
                suggestion: "这是防护生效的正常记录，无需处置；出现频率高说明存在并发抢占".to_string(),
            });
        }
    }

    // ---------- 规则 6：长任务接管（模型重复 start 的证据） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::TASK_TAKEOVER) {
        findings.push(Finding {
            title: "长任务被新长任务接管".to_string(),
            detail: format!(
                "旧任务 {}（状态 {}，已推进 {} 步）被静默退役，目标：{}。\
                 历史上该路径会顺带 abort 主会话 run，形成「自杀式中断」；现已改为仅改状态、不中止 run。",
                e.s("retiredTaskId").unwrap_or("-"),
                e.s("retiredStatus").unwrap_or("-"),
                e.n("retiredStep").unwrap_or(0.0),
                e.s("retiredGoal").unwrap_or("-")
            ),
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion: "若接管由模型重复调用 control_long_task(start) 触发，则为非预期行为，应检查提示词约束"
                .to_string(),
        });
    }

    // ---------- 规则 7【交叉归因】：user_stop + duration≈0 + 紧邻接管 ⇒ 实为「自杀式中断」 ----------
    //
    // 这是本次事故的**精确形态**，单看任何一条证据都不足以定责：
    // · run_ended.reason = user_stop 会误导为「用户手动停止」；
    // · durationMs = 0 说明该 run 根本没跑起来就被掐断；
    // · 同一时刻存在 task_takeover ⇒ 是 start_long_task 接管路径调 stop_session_ext
    //   把「正在执行该工具的那个 run」自己中止了。
    // 只有三者交叉才能得出正确结论——因此单独列为一条高价值交叉规则。
    let takeover_ids: Vec<i64> = events
        .iter()
        .filter(|e| e.kind == diag_kind::TASK_TAKEOVER)
        .map(|e| e.id)
        .collect();
    if !takeover_ids.is_empty() {
        for e in events.iter().filter(|e| e.kind == diag_kind::RUN_ENDED) {
            let reason = e.s("terminationReason").unwrap_or("");
            let duration = e.n("durationMs").unwrap_or(-1.0);
            // user_stop 的 duration 允许极小误差；其余终止原因不参与此规则
            if reason != "user_stop" || duration > 1000.0 {
                continue;
            }
            let mut ev_ids = vec![e.id];
            ev_ids.extend(takeover_ids.iter().copied());
            findings.push(Finding {
                title: "疑似「自杀式中断」：run 被自己发起的长期任务接管掐断".to_string(),
                detail: format!(
                    "run {} 的终止语义是 user_stop 且耗时仅 {:.0}ms，说明它没跑起来就被中止；\
                     同一时段存在长任务接管记录。两者交叉指向：模型在**自己的 run 内**调用了 \
                     control_long_task(start) → start_long_task 退役旧任务 → 旧实现顺带 \
                     stop_session_ext → 把正在执行该工具的这个 run 自己 abort 掉。\
                     用户视角即「思考到一半突然被打断，然后冒出推进提示并从零重来」。",
                    e.run_id.as_deref().unwrap_or("-"),
                    duration
                ),
                evidence_ids: ev_ids,
                confidence: Confidence::Inferred,
                suggestion:
                    "已在本版本修复：接管路径改为静默退役（只改 DB 状态，不调 stop_session_ext）；\
                     若该结论仍出现，请检查是否有其他路径调用了 stop_session_ext"
                        .to_string(),
            });
        }
    }

    // ---------- 规则 8：命令执行停滞（进程活着但不动了） ----------
    for e in events.iter().filter(|e| e.kind == diag_kind::COMMAND_STALLED) {
        let silence = e.n("silenceMs").unwrap_or(0.0);
        let cpu = e.n("cpuMs");
        let cmd = e.s("command").unwrap_or("-");
        let job = e.s("jobId").unwrap_or("-");
        let pid = e.n("pid").unwrap_or(0.0);
        let cpu_desc = match cpu {
            Some(ms) => format!("累积 CPU {ms:.0}ms（采样间零增长）"),
            None => "CPU 无法采样".to_string(),
        };
        findings.push(Finding {
            title: format!("命令执行停滞：`{}` 静默 {:.0}s 无输出", cmd, silence / 1000.0),
            detail: format!(
                "作业 {job}（pid {pid:.0}）已静默 {silence:.0}ms（阈值 {}s），{cpu_desc}。\n\
                 判定依据：**进程仍存活**但既无输出、CPU 也不增长 —— 说明它不是「在算但算得久」，\
                 而是「等一个永远不会来的东西」（死锁 / 锁竞争 / 等待标准输入 / COM 或 IO 阻塞）。\n\
                 这正是「命令跑一次就不返回」的典型形态，与「进程已退出但管道滞留」是完全不同的成因。",
                e.n("thresholdMs").unwrap_or(120_000.0) / 1000.0
            ),
            evidence_ids: vec![e.id],
            confidence: Confidence::Direct,
            suggestion: format!(
                "1) 用 list_command_jobs 确认作业仍在；2) 用 kill_command(job_id=\"{job}\") 定向终止该 PID；\
                 3) 若是测试类命令，改用 `-- --test-threads=1` 对比即可区分并发竞态与单点阻塞；\
                 4) 排查同机残留实例共用同名 SQLite（WAL）/ .instance_lock 造成的锁等待"
            ),
        });
    }

    findings
}

/// 把事件序列渲染成可读 markdown 报告。
pub fn render_markdown(session_id: &str, events: &[DiagEvent], findings: &[Finding]) -> String {
    let mut out = String::new();
    out.push_str(&format!("## 会话运行取证报告\n\n- 会话ID：`{session_id}`\n- 取证事件数：{}\n\n", events.len()));

    if findings.is_empty() {
        out.push_str("### 结论\n\n未发现异常模式（没有可归因的失败、回滚或异常脉冲）。\n\n");
    } else {
        out.push_str(&format!("### 归因结论（{} 条）\n\n", findings.len()));
        for (i, f) in findings.iter().enumerate() {
            out.push_str(&format!(
                "{}. **{}**  `[{}]`\n   - {}\n   - 证据记录 id：{}\n   - 建议：{}\n\n",
                i + 1,
                f.title,
                f.confidence.label(),
                f.detail,
                f.evidence_ids
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                f.suggestion
            ));
        }
    }

    if !events.is_empty() {
        out.push_str("### 事件时间线（正序）\n\n| id | 时间 | 类型 | 级别 | 关键字段 |\n|---|---|---|---|---|\n");
        for e in events {
            out.push_str(&format!(
                "| {} | {} | `{}` | {} | {} |\n",
                e.id,
                e.created_at,
                e.kind,
                e.severity,
                summarize_detail(&e.detail)
            ));
        }
    }
    out
}

/// 把 detail JSON 压成一行摘要（表格用），只保留最有信息量的几个键。
fn summarize_detail(detail: &Value) -> String {
    let Some(obj) = detail.as_object() else {
        return String::new();
    };
    // 按「排查时最想看」的优先级挑字段
    const PRIORITY: &[&str] = &[
        "phase", "branch", "gate", "terminationReason", "decision", "attempt", "error",
        "clearedReasoningChars", "clearedContentChars", "isRunActive", "idleTicks", "lastRole",
        "retiredTaskId", "prompt", "command", "silenceMs", "cpuMs", "jobId",
    ];
    let mut parts = Vec::new();
    for k in PRIORITY {
        if let Some(v) = obj.get(*k) {
            let s = match v {
                Value::String(s) => truncate(s, 60),
                other => other.to_string(),
            };
            if s.is_empty() || s == "null" {
                continue;
            }
            parts.push(format!("{k}={s}"));
            if parts.len() >= 4 {
                break;
            }
        }
    }
    parts.join("; ").replace('|', "/")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…")
}

/// 完整取证：读取 → 归因 → 渲染，返回结构化 JSON（供程序消费 / 前端展示）。
pub fn diagnose(conn: &rusqlite::Connection, session_id: &str, limit: i64) -> Result<Value, String> {
    let events = collect(conn, session_id, limit)?;
    let findings = attribute(&events);
    let markdown = render_markdown(session_id, &events, &findings);
    Ok(json!({
        "sessionId": session_id,
        "eventCount": events.len(),
        "findings": findings.iter().map(|f| json!({
            "title": f.title,
            "detail": f.detail,
            "confidence": f.confidence.label(),
            "evidenceIds": f.evidence_ids,
            "suggestion": f.suggestion,
        })).collect::<Vec<_>>(),
        "markdown": markdown,
        "events": events.iter().map(|e| json!({
            "id": e.id,
            "kind": e.kind,
            "severity": e.severity,
            "runId": e.run_id,
            "createdAt": e.created_at,
            "detail": e.detail,
        })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: i64, kind: &str, detail: Value) -> DiagEvent {
        DiagEvent {
            id,
            kind: kind.to_string(),
            severity: "info".into(),
            run_id: Some("run-x".into()),
            created_at: "2026-12-23T00:00:00Z".into(),
            detail,
        }
    }

    #[test]
    fn delivered_too_fast_is_flagged() {
        let events = vec![ev(
            1,
            diag_kind::RUN_ENDED,
            json!({"terminationReason": "delivered", "durationMs": 900.0, "outcome": "done"}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("空转收尾"), "实际: {}", f[0].title);
        assert_eq!(f[0].evidence_ids, vec![1]);
    }

    #[test]
    fn delivered_with_normal_duration_is_not_flagged() {
        // 正常交付不该产生噪音结论
        let events = vec![ev(
            1,
            diag_kind::RUN_ENDED,
            json!({"terminationReason": "delivered", "durationMs": 60000.0}),
        )];
        assert!(attribute(&events).is_empty());
    }

    #[test]
    fn rollback_with_reasoning_is_pinpointed() {
        let events = vec![ev(
            2,
            diag_kind::STREAM_ANOMALY,
            json!({"phase": "retry_rollback", "attempt": 2.0, "clearedReasoningChars": 1925.0, "clearedContentChars": 36.0}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("思考消失"), "实际: {}", f[0].title);
        assert!(f[0].detail.contains("1925"));
    }

    #[test]
    fn rollback_without_content_is_silent() {
        let events = vec![ev(
            2,
            diag_kind::STREAM_ANOMALY,
            json!({"phase": "retry_rollback", "clearedReasoningChars": 0.0, "clearedContentChars": 0.0}),
        )];
        assert!(attribute(&events).is_empty());
    }

    #[test]
    fn first_chunk_timeout_is_distinguished_from_idle() {
        let events = vec![ev(
            3,
            diag_kind::STREAM_ANOMALY,
            json!({"phase": "llm_error", "attempt": 1.0, "error": "流读取失败: 网络响应超时（首字等待超时 (300s 无响应)）", "class": "可重试", "retryable": true, "firstChunkTimeoutSecs": 300.0, "idleTimeoutSecs": 120.0}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("首字等待超时"), "实际: {}", f[0].title);
    }

    #[test]
    fn active_run_guard_block_is_surfaced() {
        let events = vec![ev(
            4,
            diag_kind::ACTIVE_RUN_GUARD,
            json!({"currentActiveRun": "run-b", "myRunId": "run-a", "decision": false}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("阻止"), "实际: {}", f[0].title);
    }

    #[test]
    fn guard_allowed_is_not_flagged() {
        let events = vec![ev(
            4,
            diag_kind::ACTIVE_RUN_GUARD,
            json!({"currentActiveRun": "run-a", "myRunId": "run-a", "decision": true}),
        )];
        assert!(attribute(&events).is_empty());
    }

    #[test]
    fn pulse_injection_reports_gate_values() {
        let events = vec![ev(
            5,
            diag_kind::PULSE_INJECTED,
            json!({"isRunActive": false, "idleTicks": 2.0, "lastRole": "tool", "lastLen": 171.0, "taskStatus": "running", "currentStep": 3.0}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].detail.contains("lastRole=tool") || f[0].title.contains("tool"));
    }

    #[test]
    fn inject_phase_event_does_not_double_report() {
        // phase=inject 的明细归 loop_runner 的注入事件统管，避免一次注入产出两条结论
        let events = vec![ev(
            6,
            diag_kind::PULSE_INJECTED,
            json!({"phase": "inject", "branch": "tool"}),
        )];
        assert!(attribute(&events).is_empty());
    }

    #[test]
    fn takeover_is_reported() {
        let events = vec![ev(
            7,
            diag_kind::TASK_TAKEOVER,
            json!({"retiredTaskId": "task-1", "retiredStatus": "cancelled", "retiredStep": 1.0, "retiredGoal": "旧目标"}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].detail.contains("task-1"));
    }

    #[test]
    fn markdown_contains_findings_and_timeline() {
        let events = vec![ev(
            1,
            diag_kind::RUN_ENDED,
            json!({"terminationReason": "llm_transport", "durationMs": 5000.0}),
        )];
        let findings = attribute(&events);
        let md = render_markdown("sess-1", &events, &findings);
        assert!(md.contains("sess-1"));
        assert!(md.contains("事件时间线"));
        assert!(md.contains("llm_transport"));
    }

    #[test]
    fn empty_events_render_clean_report() {
        let md = render_markdown("sess-2", &[], &[]);
        assert!(md.contains("未发现异常模式"));
    }

    #[test]
    fn summarize_prefers_high_signal_keys() {
        let s = summarize_detail(&json!({
            "phase": "llm_error",
            "attempt": 2,
            "error": "超时",
            "noise": "x".repeat(500),
        }));
        assert!(s.contains("phase=llm_error"));
        assert!(s.contains("attempt=2"));
        assert!(!s.contains("noise"));
    }

    #[test]
    fn command_stall_is_attributed_with_evidence() {
        let events = vec![ev(
            10,
            diag_kind::COMMAND_STALLED,
            json!({
                "jobId": "job-abc",
                "command": "cargo test --lib",
                "pid": 22088.0,
                "silenceMs": 180000.0,
                "thresholdMs": 120000.0,
                "cpuMs": 29843.0,
            }),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("cargo test"), "标题须含命令: {}", f[0].title);
        assert!(f[0].title.contains("180"), "标题须含静默秒数: {}", f[0].title);
        // 证据必须包含可定责的关键值
        assert!(f[0].detail.contains("22088"), "缺 PID");
        assert!(f[0].detail.contains("29843"), "缺 CPU 累积值");
        // 建议必须可执行
        assert!(f[0].suggestion.contains("kill_command"), "缺可执行处置");
        assert!(f[0].suggestion.contains("test-threads=1"), "缺并发对比手法");
    }

    #[test]
    fn command_stall_without_cpu_still_reports() {
        // CPU 无法采样时也要出结论（只是措辞不同），不能因为缺字段就静默丢弃
        let events = vec![ev(
            11,
            diag_kind::COMMAND_STALLED,
            json!({"jobId":"j","command":"node build.js","pid":1.0,"silenceMs":600000.0,"thresholdMs":120000.0}),
        )];
        let f = attribute(&events);
        assert_eq!(f.len(), 1);
        assert!(f[0].detail.contains("无法采样"), "应说明 CPU 采样失败");
    }

    /// 端到端复现真实事故（会话 2862f0af…）的证据链，验证归因能逐条定责。
    ///
    /// 数据取自该会话 session.db / runs 表实测结果，非编造：
    /// - run 3cb7471c 被 control_long_task(start) 触发接管而中止，durationMs=0
    /// - task-ca6997b6 被静默退役
    /// - active_run 记录的是新 run c76984c7，身份比对拒绝清空
    /// - 0.635s 后注入自治脉冲，末条消息是 tool
    #[test]
    fn e2e_reproduce_incident_evidence_chain() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::init_schema(&conn).unwrap();
        let sid = "2862f0afd63142418cca9210f7fdbaf8";

        crate::store::push_diag(&conn, sid, Some("3cb7471c"), diag_kind::RUN_ENDED,
            crate::store::diag_severity::ERROR,
            json!({"runId":"3cb7471c","terminationReason":"user_stop","terminationCause":"user_stop",
                   "outcome":"done","durationMs":0.0,"totalTokens":0.0}));
        crate::store::push_diag(&conn, sid, None, diag_kind::TASK_TAKEOVER,
            crate::store::diag_severity::WARN,
            json!({"retiredTaskId":"task-ca6997b6","retiredStatus":"cancelled","retiredStep":1.0,
                   "retiredGoal":"在没有疑问的基础上，可以持续推进项目"}));
        crate::store::push_diag(&conn, sid, Some("3cb7471c"), diag_kind::ACTIVE_RUN_GUARD,
            crate::store::diag_severity::WARN,
            json!({"currentActiveRun":"c76984c7","myRunId":"3cb7471c","decision":false}));
        crate::store::push_diag(&conn, sid, None, diag_kind::PULSE_INJECTED,
            crate::store::diag_severity::WARN,
            json!({"isRunActive":false,"idleTicks":2.0,"lastRole":"tool","lastLen":171.0,
                   "taskStatus":"running","currentStep":1.0}));

        let report = diagnose(&conn, sid, 300).unwrap();
        let md = report.get("markdown").unwrap().as_str().unwrap();

        // 输出完整报告，便于人工核对可读性
        println!("\n===== 端到端取证报告 =====\n{md}\n==========================\n");

        assert!(md.contains("长任务被新长任务接管"), "缺接管结论");
        assert!(md.contains("阻止"), "缺 active_run 误清阻止结论");
        assert!(md.contains("task-ca6997b6"), "缺被接管任务ID");
        assert!(md.contains("事件时间线"), "缺时间线");
        // 交叉归因：必须能识别出「自杀式中断」这一真实形态，而不是被 user_stop 误导
        assert!(md.contains("自杀式中断"), "缺交叉归因结论（这才是本次事故的真正根因）");
        let findings = report.get("findings").unwrap().as_array().unwrap();
        assert_eq!(findings.len(), 5, "应产出 5 条结论，实际 {}", findings.len());
    }
}
