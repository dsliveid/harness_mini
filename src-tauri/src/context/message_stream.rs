use crate::models::{estimate_tokens, estimate_value_tokens, Attachment, TruncationNotice};
use crate::store;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub messages: Vec<Value>,
    pub est_tokens: usize,
    pub truncation_notice: Option<TruncationNotice>,
}

/// 单行预览委托 [`crate::text::clip_preview`]：折叠换行 + 按字符截断，不持有本地切片逻辑。
fn truncate_preview(s: &str, max_chars: usize) -> String {
    crate::text::clip_preview(s, max_chars, true)
}

/// 读取图片字节用于注入大模型：优先使用落盘时生成的降采样衍生文件（`*_llm.<ext>`），
/// 衍生文件不存在时回退原图。
///
/// 设计依据（详见 docs/VISION_REALTIME_DYNAMIC_PERCEPTION_AND_TOKEN_GOVERNANCE_SPEC.md §10）：
/// 1. 降采样在附件落盘阶段一次性完成，此处只做「选择读哪个文件」，**绝不做动态重压缩**——
///    否则同一图片在不同轮次可能产生微小字节差异，直接导致全前缀 KV Cache 失效。
/// 2. 原图始终保留在 `att.path`，本函数只影响送入模型的那一份，UI 预览不受影响。
fn read_image_for_inject(original_path: &str) -> Result<Vec<u8>, std::io::Error> {
    let original = std::path::Path::new(original_path);
    if let Some(derivative) = crate::commands::llm_derivative_path(original) {
        if let Ok(bytes) = std::fs::read(&derivative) {
            return Ok(bytes);
        }
    }
    std::fs::read(original)
}

/// tool 消息里图片附件读取失败时的占位文案（**形态稳定化的关键常量**）。
pub const TOOL_IMAGE_EXPIRED_PLACEHOLDER: &str = "[图片已过期：文件已被缓存回收]";

/// 构造 tool 消息的 `content`（**纯函数，形态只由「有没有图片附件」决定**）。
///
/// ## 为什么必须是纯函数 + 为什么形态与文件是否存在解耦
/// 事故实证（会话前缀缓存命中率 98.45% → 88.21%）：早前判据是 `!image_parts.is_empty()`，
/// 即 content 的 **JSON 类型**由「装配这一刻磁盘上文件还在不在」决定 ——
/// 文件在 → `[{type:text},{type:image_url}]` 数组；文件被 `sweep_tmp` 回收 → 纯字符串。
/// 同一 seq 的消息在两次请求间 JSON 类型都变了，该点之后的前缀必然 100% 分叉。
///
/// 现在的契约：`had_image_att`（只要附件里有 `is_image:true` 就为真，**不看是否可读**）
/// 为真则恒为数组，读失败只是把该槽位退化成占位 text part，绝不改变 content 的 JSON 类型，
/// 也绝不改变 parts 的排列顺序（`[主text, ...真图, ...占位]`，真图与占位各自内部保持原顺序）。
///
/// 参数 `allow_image`：仅「本轮活跃 + 主模型具备视觉」时为真。为假时**保持旧的字符串形态**——
/// 那是跨轮次的历史图片不再重发的既定语义（纯文本模型/历史轮次不吃 image_url），
/// 与本次事故路径（同一活跃轮次内文件被回收导致的形态翻转）无关，不做改动以免影响发图流程与协议兼容性。
///
/// 返回 `(content, est_delta)`：真图按 1000 token 估、占位按 20 token 估。
pub fn build_tool_content<F>(
    text: &str,
    atts: Option<&Vec<Attachment>>,
    allow_image: bool,
    read: F,
) -> (Value, usize)
where
    F: Fn(&str) -> Result<Vec<u8>, std::io::Error>,
{
    if !allow_image {
        return (Value::String(text.to_string()), 0);
    }

    let mut had_image_att = false;
    let mut image_parts: Vec<Value> = Vec::new();
    let mut placeholder_parts: Vec<Value> = Vec::new();
    let mut est_delta = 0usize;

    if let Some(att_list) = atts {
        for att in att_list {
            if !att.is_image {
                continue;
            }
            // ★ 关键：先置标志，再尝试读盘 —— 标志绝不受「文件是否还在」影响
            had_image_att = true;
            match read(&att.path) {
                Ok(bytes) => {
                    use base64::Engine;
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    let fallback = (!att.mime_type.is_empty()).then_some(att.mime_type.as_str());
                    let mime = crate::models::resolve_image_mime(&bytes, fallback);
                    let data_url = format!("data:{};base64,{}", mime, b64);
                    image_parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": data_url
                        }
                    }));
                    est_delta += 1000;
                }
                Err(_) => {
                    // 不再静默跳过：占位 part 让该槽位有稳定的文本对应物
                    placeholder_parts.push(json!({
                        "type": "text",
                        "text": TOOL_IMAGE_EXPIRED_PLACEHOLDER
                    }));
                    est_delta += 20;
                }
            }
        }
    }

    if !had_image_att {
        return (Value::String(text.to_string()), est_delta);
    }

    // 顺序固定：主 text → 真图 → 占位，不因文件状态改变顺序
    let mut parts = vec![json!({"type": "text", "text": text})];
    parts.extend(image_parts);
    parts.extend(placeholder_parts);
    (Value::Array(parts), est_delta)
}

/// 组装不可变执行上下文流 (Layer 1 ~ Layer 4)
/// 
/// 遵循不可变前缀范式：
/// 1. messages[0] 为纯静态 System Prompt；
/// 2. 历史消息（User/Assistant/Tool）严格保持 Append-only，废除事后篡改；
/// 3. 用户消息附带其产生时刻冻结的 runtime_anchor，保证多轮次间前缀 100% 字节级一致；
/// 4. 工具输出入库即定型，消息流装配绝不就地二次滑动折叠，保护全量 Prefix Cache；
/// 5. 仅在极端 token 压力（超 token_limit 水位）时才对远期历史实施轮次级原子裁切。
pub fn assemble_execution_context(
    conn: &Connection,
    session_id: &str,
    system_prompt: &str,
    token_limit: usize,
) -> (Result<Vec<Value>, String>, usize, Option<TruncationNotice>) {
    assemble_execution_context_with_vision(conn, session_id, system_prompt, token_limit, true)
}

pub fn assemble_execution_context_with_vision(
    conn: &Connection,
    session_id: &str,
    system_prompt: &str,
    token_limit: usize,
    main_has_vision: bool,
) -> (Result<Vec<Value>, String>, usize, Option<TruncationNotice>) {
    let msgs = match store::all_messages(conn, session_id) {
        Ok(m) => m,
        Err(e) => return (Err(e), 0, None),
    };
    let compactions = store::list_session_compactions(conn, session_id).unwrap_or_default();
    let max_compacted_seq = compactions.iter().map(|c| c.end_seq).max().unwrap_or(0);

    // tool_call_id -> (结果文本, 附件)
    let mut tool_results: HashMap<String, (String, Option<Vec<Attachment>>)> = HashMap::new();
    for m in &msgs {
        if m.reverted_at.is_some() {
            continue;
        }
        if m.role == "tool" {
            if let Some(id) = &m.tool_call_id {
                tool_results.insert(id.clone(), (m.content.clone().unwrap_or_default(), m.attachments.clone()));
            }
        }
    }

    let mut out = vec![json!({"role": "system", "content": system_prompt})];
    let mut est = estimate_tokens(system_prompt);

    // 如果存在已压缩的历史，将结构化备忘录作为上下文前置背景注入
    if max_compacted_seq > 0 && !compactions.is_empty() {
        let mut summaries = Vec::new();
        for c in &compactions {
            summaries.push(format!(
                "### 历史阶段备忘（第 {} ~ {} 条消息已压缩）\n{}",
                c.start_seq, c.end_seq, c.summary_markdown.trim()
            ));
        }
        let merged_summary = summaries.join("\n\n---\n\n");
        let memo_prompt = format!(
            "【系统历史对话结构化备忘录（以下为前文执行进展与关键信息归纳，已由用户确认并压缩替换早期消息）】:\n{}",
            merged_summary
        );
        est += estimate_tokens(&memo_prompt);
        out.push(json!({"role": "user", "content": memo_prompt}));
        let ack = "已掌握前文核心背景、技术约定及历史执行进展，我将在此基础上继续完成后续任务。";
        est += estimate_tokens(ack);
        out.push(json!({"role": "assistant", "content": ack}));
    }

    let last_user_seq = msgs
        .iter()
        .filter(|m| !m.queued && m.seq > max_compacted_seq && m.reverted_at.is_none() && m.role == "user")
        .map(|m| m.seq)
        .max()
        .unwrap_or(0);

    // 顺序消费未被压缩的消息（严格过滤已被软撤回的消息）
    for m in &msgs {
        if m.queued || m.seq <= max_compacted_seq || m.reverted_at.is_some() {
            continue;
        }
        match m.role.as_str() {
            "user" => {
                let mut text_content = m.content.clone().unwrap_or_default();

                // 挂载本消息产生时冻结的运行时环境附注（任务计划、最新知识索引）
                // 由于 runtime_anchor 在本轮写入后永久固化，未来轮次不再变动，完美保证历史前缀一致性
                if let Some(ref anchor) = m.runtime_anchor {
                    if !anchor.trim().is_empty() {
                        text_content.push_str("\n\n");
                        text_content.push_str(anchor.trim());
                    }
                }

                let mut image_parts: Vec<Value> = Vec::new();

                if let Some(ref atts) = m.attachments {
                    for att in atts {
                        if att.is_image {
                            if main_has_vision {
                                if let Ok(bytes) = read_image_for_inject(&att.path) {
                                    use base64::Engine;
                                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                                    let fallback = (!att.mime_type.is_empty()).then_some(att.mime_type.as_str());
                                    let mime = crate::models::resolve_image_mime(&bytes, fallback);
                                    let data_url = format!("data:{};base64,{}", mime, b64);
                                    image_parts.push(json!({
                                        "type": "image_url",
                                        "image_url": {
                                            "url": data_url
                                        }
                                    }));
                                    est += 1000;
                                }
                            } else {
                                // 方式 B：纯文本主模型不发送 image_url，附加物理路径并引导调用 recognize_image
                                let display_path = att.path.replace('\\', "/");
                                let hint = format!(
                                    "\n\n### 🖼️ 附带图片附件: {} (大小: {} 字节)\n本地物理路径: `{}`\n> 提示：当前主对话模型不具备原生视觉能力，请先调用 `recognize_image(path=\"{}\", prompt=\"...\")` 识别图像内容后再作答。",
                                    att.name, att.size, display_path, display_path
                                );
                                text_content.push_str(&hint);
                                est += estimate_tokens(&hint);
                            }
                        } else {
                            let file_path = std::path::Path::new(&att.path);
                            if let Ok(meta) = std::fs::metadata(file_path) {
                                let size = meta.len();
                                if size < 50 * 1024 {
                                    if let Ok(bytes) = std::fs::read(file_path) {
                                        let is_binary = bytes.iter().take(1024).any(|&b| b == 0);
                                        if !is_binary {
                                            let text = String::from_utf8_lossy(&bytes);
                                            let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("txt");
                                            text_content.push_str(&format!(
                                                "\n\n### 📎 附件参考文件: {} (大小: {} 字节)\n```{ext}\n{}\n```",
                                                att.name, size, text
                                            ));
                                            est += estimate_tokens(&text);
                                            continue;
                                        }
                                    }
                                }
                                text_content.push_str(&format!(
                                    "\n\n### 📎 附件参考文件: {} (大小: {} 字节)\n本地物理路径: `{}`",
                                    att.name, size, att.path
                                ));
                            }
                        }
                    }
                }

                est += estimate_tokens(&text_content);

                if !image_parts.is_empty() {
                    let mut parts = vec![json!({"type": "text", "text": text_content})];
                    parts.extend(image_parts);
                    out.push(json!({"role": "user", "content": parts}));
                } else {
                    out.push(json!({"role": "user", "content": text_content}));
                }
            }
            "assistant" => {
                let mut obj = json!({"role": "assistant"});
                let content = m.content.clone().unwrap_or_default();
                // 核心准则：历史 reasoning 仅用于 UI 展示与入库审计，发往模型的消息流严禁回传历史思维链反刍
                match &m.tool_calls {
                    Some(tcs) if !tcs.is_null() && tcs.as_array().map(|a| !a.is_empty()).unwrap_or(false) => {
                        if !content.is_empty() {
                            obj["content"] = Value::String(content.clone());
                        } else {
                            obj["content"] = Value::Null;
                        }
                        obj["tool_calls"] = tcs.clone();
                        est += estimate_tokens(&content) + estimate_value_tokens(tcs);
                        out.push(obj);

                        // 紧随其后补齐每个调用的 tool 结果（缺失则合成，避免协议错误）
                        if let Some(arr) = tcs.as_array() {
                            for tc in arr {
                                let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                                let (text, atts) = tool_results
                                    .remove(&id)
                                    .unwrap_or_else(|| ("(执行被中断，无结果)".into(), None));

                                // ★ 核心准则：保持工具结果不可变！彻底废除 is_historical_turn 事后篡改逻辑 ★
                                // 工具输出在入库时已由 normalizer 规整，此处直接稳定消费，保护全前缀 KV Cache
                                est += estimate_tokens(&text);

                                let is_active_turn = m.seq >= last_user_seq;
                                // ★ 形态稳定化（P0-1）：content 的 JSON 形态只由「有没有图片附件」决定，
                                // 绝不由「此刻磁盘上文件还在不在」决定。详见 build_tool_content 的注释。
                                let (content_val, delta) = build_tool_content(
                                    &text,
                                    atts.as_ref(),
                                    is_active_turn && main_has_vision,
                                    read_image_for_inject,
                                );
                                est += delta;
                                out.push(json!({"role": "tool", "tool_call_id": id, "content": content_val}));
                            }
                        }
                    }
                    _ => {
                        let has_reasoning = m.reasoning.as_deref().map(|r| !r.trim().is_empty()).unwrap_or(false);
                        if !content.is_empty() || has_reasoning {
                            obj["content"] = Value::String(content.clone());
                            est += estimate_tokens(&content);
                            out.push(obj);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // ★ 核心架构准则：不可变执行上下文（Immutable Execution Context） ★
    // 1. 工具结果在初次入库时已由 ingress_normalizer 结构化定型；
    // 2. 装配消息流时终生保持只读不可变，严禁在单轮多步执行中进行任何就地滑动篡改，确保服务端 Prefix Cache 100% 字节级命中；
    // 3. 超长会话的宏观瘦身由治理引擎（governance::propose_and_execute_compaction）在阶段检查点生成结构化备忘，
    //    或由下方的「轮次级原子截断防护」在超出极限物理水位时做整轮安全裁切。

    // ---- 轮次级原子截断防护（Turn-based Atomic Pruning） ----
    let mut notice: Option<TruncationNotice> = None;
    if est > token_limit {
        let est_before = est;
        let mut user_indices: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(idx, m)| *idx > 0 && m.get("role").and_then(|r| r.as_str()) == Some("user"))
            .map(|(idx, _)| idx)
            .collect();

        let mut dropped_turns = 0usize;
        let mut dropped_messages = 0usize;
        let mut total_dropped_tokens = 0usize;
        let mut first_preview = String::new();

        while est > token_limit && user_indices.len() > 1 {
            let turn_start = user_indices[0];
            let turn_end = user_indices[1];
            if first_preview.is_empty() {
                let first_c = out[turn_start].get("content").and_then(|v| v.as_str()).unwrap_or("");
                first_preview = truncate_preview(first_c, 50);
            }
            let dropped_tokens: usize = out[turn_start..turn_end]
                .iter()
                .map(|m| {
                    let c = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    let tc = m.get("tool_calls").map(estimate_value_tokens).unwrap_or(0);
                    estimate_tokens(c) + tc
                })
                .sum();
            dropped_turns += 1;
            dropped_messages += turn_end - turn_start;
            total_dropped_tokens += dropped_tokens;

            est = est.saturating_sub(dropped_tokens);
            out.drain(turn_start..turn_end);

            user_indices = out
                .iter()
                .enumerate()
                .filter(|(idx, m)| *idx > 0 && m.get("role").and_then(|r| r.as_str()) == Some("user"))
                .map(|(idx, _)| idx)
                .collect();
        }

        if dropped_turns > 0 {
            notice = Some(TruncationNotice {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                dropped_turns,
                dropped_messages,
                dropped_tokens: total_dropped_tokens,
                token_limit,
                est_tokens_before: est_before,
                est_tokens_after: est,
                first_preview,
                created_at: chrono::Utc::now().to_rfc3339(),
            });
        }
    }

    // 协议防御：末尾不能以 assistant 消息结束
    while let Some(last) = out.last() {
        if last.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            out.pop();
        } else {
            break;
        }
    }

    (Ok(out), est, notice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn test_tool_results_immutable_across_steps() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "衰减测试", "confirm").unwrap();

        let _u1 = store::new_message(&conn, &s.id, "user", Some("开始探索".into()), false).unwrap();

        // 模拟 12 轮工具调用：
        // 第 1 步 (step 1, 最远期)：read_file 短文件 (3,000 字符，<= 5,000) -> 必须 100% 完整保留！
        // 第 2 步 (step 2, 最远期)：read_file 超大文件 (10,000 字符，> 5,000) -> 必须温和收敛至 2,000 字符骨架！
        // 第 3 步 (step 3, 最远期)：run_command 超长编译日志 (8,000 字符，> 2,500) -> 必须保留头部 500 字符 + 尾部 2,000 字符！
        // 第 4~12 步 (近 9 步)：各类工具 -> 位于 10 步滑窗保护期内，无论多大 100% 原文保留！

        let short_code = "fn small() {\n    println!(\"hello\");\n}\n".repeat(80); // ~3,000 字符
        let long_code = "pub fn large_module_feature_code_block() {\n    let x = 1;\n}\n".repeat(200); // ~10,000 字符
        let long_log = format!("cargo build --verbose\n{}\nerror[E0308]: mismatched types\nexpected `bool`, found `usize`\nFAIL: 1 test failed", "middle compile log line\n".repeat(300)); // ~8,000 字符

        // Step 1: read_file short
        let tc1 = json!([{"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"short.rs\"}"}}]);
        let a1 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a1.id, &tc1, "", None).unwrap();
        let m_t1 = crate::models::Message {
            id: "t1".into(), session_id: s.id.clone(), run_id: None, seq: 3, role: "tool".into(),
            content: Some(short_code.clone()), reasoning: None, tool_calls: None, tool_call_id: Some("call_1".into()),
            queued: false, usage: None, created_at: "2026-01-01T00:00:01Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_t1).unwrap();

        // Step 2: read_file long
        let tc2 = json!([{"id": "call_2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"long.rs\"}"}}]);
        let a2 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a2.id, &tc2, "", None).unwrap();
        let m_t2 = crate::models::Message {
            id: "t2".into(), session_id: s.id.clone(), run_id: None, seq: 5, role: "tool".into(),
            content: Some(long_code.clone()), reasoning: None, tool_calls: None, tool_call_id: Some("call_2".into()),
            queued: false, usage: None, created_at: "2026-01-01T00:00:02Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_t2).unwrap();

        // Step 3: run_command long log
        let tc3 = json!([{"id": "call_3", "type": "function", "function": {"name": "run_command", "arguments": "{\"command\":\"cargo test\"}"}}]);
        let a3 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a3.id, &tc3, "", None).unwrap();
        let m_t3 = crate::models::Message {
            id: "t3".into(), session_id: s.id.clone(), run_id: None, seq: 7, role: "tool".into(),
            content: Some(long_log.clone()), reasoning: None, tool_calls: None, tool_call_id: Some("call_3".into()),
            queued: false, usage: None, created_at: "2026-01-01T00:00:03Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_t3).unwrap();

        // Step 4 ~ 12: 追加 9 个工具组（使 Step 1~3 处于 10 步之前）
        for step in 4..=14 {
            let tc_id = format!("call_{}", step);
            let tc = json!([{"id": tc_id, "type": "function", "function": {"name": "list_dir", "arguments": "{}"}}]);
            let a = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
            store::update_message_tool_calls(&conn, &a.id, &tc, "", None).unwrap();
            let m_t = crate::models::Message {
                id: format!("t{}", step), session_id: s.id.clone(), run_id: None, seq: (step * 2) as i64, role: "tool".into(),
                content: Some(format!("dir output for step {}", step)), reasoning: None, tool_calls: None, tool_call_id: Some(tc_id),
                queued: false, usage: None, created_at: format!("2026-01-01T00:00:{:02}Z", step), tool_events: vec![],
                duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
                cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
            };
            store::insert_message(&conn, &m_t).unwrap();
        }

        let (msgs, _, _) = assemble_execution_context(&conn, &s.id, "sys", 128000);
        let msgs = msgs.unwrap();

        // 验证不可变前缀准则：所有工具结果（无论距当前步多远）均 100% 完整保留原文，杜绝中途折叠篡改引发 Prefix Cache 击穿
        let t1_msg = msgs.iter().find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_1")).unwrap();
        assert_eq!(t1_msg["content"].as_str().unwrap(), &short_code, "短文件工具输出保持原文");

        let t2_msg = msgs.iter().find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_2")).unwrap();
        assert_eq!(t2_msg["content"].as_str().unwrap(), &long_code, "长代码工具输出保持原文不可变");

        let t3_msg = msgs.iter().find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_3")).unwrap();
        assert_eq!(t3_msg["content"].as_str().unwrap(), &long_log, "编译日志工具输出保持原文不可变");

        let t13_msg = msgs.iter().find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_13")).unwrap();
        assert_eq!(t13_msg["content"].as_str().unwrap(), "dir output for step 13");
    }

    #[test]
    fn test_prefix_immutability_across_turns() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "主会话", "confirm").unwrap();

        // Turn 1: User message with frozen runtime anchor
        let u1 = store::new_message(&conn, &s.id, "user", Some("第一轮请求：请阅读文件".into()), false).unwrap();
        store::update_message_runtime_anchor(&conn, &u1.id, "<runtime_environment_anchor>\nPlan: 0/3\n</runtime_environment_anchor>").unwrap();

        // Turn 1: Assistant calls tool
        let tc = json!([{"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}}]);
        let a1 = store::new_message(&conn, &s.id, "assistant", Some("我将读取文件".into()), false).unwrap();
        store::update_message_tool_calls(&conn, &a1.id, &tc, "", None).unwrap();

        // Turn 1: Tool message
        let m_tool = crate::models::Message {
            id: "t1".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: 3,
            role: "tool".into(),
            content: Some("文件内容: Hello World".into()),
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
        store::insert_message(&conn, &m_tool).unwrap();

        // Turn 1: Assistant final response
        let _a2 = store::new_message(&conn, &s.id, "assistant", Some("这是读取结果：Hello World".into()), false).unwrap();

        let sys_prompt = "你是 harness_mini 纯静态系统基座。";
        let (msgs_turn1, est1, _) = assemble_execution_context(&conn, &s.id, sys_prompt, 32000);
        let msgs_turn1 = msgs_turn1.unwrap();

        // System + User1 + Assistant1(calls) + Tool1 + Assistant2(final)
        assert!(!msgs_turn1.is_empty());

        // Turn 2: User sends second request with updated plan in runtime_anchor
        let u2 = store::new_message(&conn, &s.id, "user", Some("第二轮请求：请修改文件".into()), false).unwrap();
        store::update_message_runtime_anchor(&conn, &u2.id, "<runtime_environment_anchor>\nPlan: 1/3\n</runtime_environment_anchor>").unwrap();

        let (msgs_turn2, est2, _) = assemble_execution_context(&conn, &s.id, sys_prompt, 32000);
        let msgs_turn2 = msgs_turn2.unwrap();

        // Prefix Verification:
        // msgs_turn2 must contain all messages of Turn 1 as its EXACT, BIT-IDENTICAL prefix!
        assert!(msgs_turn2.len() > msgs_turn1.len());
        for i in 0..msgs_turn1.len() {
            assert_eq!(
                msgs_turn2[i], msgs_turn1[i],
                "Prefix divergence detected at index {}: Turn 1 has {:?}, Turn 2 has {:?}",
                i, msgs_turn1[i], msgs_turn2[i]
            );
        }

        // Verify that Turn 1's tool message was NOT mutated or altered by Turn 2
        let tool_msg_in_turn2 = msgs_turn2.iter().find(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool")).unwrap();
        assert_eq!(tool_msg_in_turn2["content"], "文件内容: Hello World");

        // Verify that Turn 2's User message has its own new anchor, but Turn 1's User message retained its original anchor
        let u1_rendered = msgs_turn2[1]["content"].as_str().unwrap();
        assert!(u1_rendered.contains("Plan: 0/3"));
        assert!(!u1_rendered.contains("Plan: 1/3"));

        let u2_rendered = msgs_turn2.last().unwrap()["content"].as_str().unwrap();
        assert!(u2_rendered.contains("Plan: 1/3"));

        assert!(est2 > est1);
    }

    #[test]
    fn test_empty_anchor_does_not_pollute_user_message() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "主会话", "confirm").unwrap();

        let u1 = store::new_message(&conn, &s.id, "user", Some("纯净消息".into()), false).unwrap();
        // runtime_anchor is None
        let (msgs, _, _) = assemble_execution_context(&conn, &s.id, "sys", 32000);
        let msgs = msgs.unwrap();
        assert_eq!(msgs[1]["content"], "纯净消息");

        // runtime_anchor is empty whitespace
        store::update_message_runtime_anchor(&conn, &u1.id, "   \n  ").unwrap();
        let (msgs2, _, _) = assemble_execution_context(&conn, &s.id, "sys", 32000);
        let msgs2 = msgs2.unwrap();
        assert_eq!(msgs2[1]["content"], "纯净消息");
    }

    // ═══════════════ 阶段 4a：投影层契约（缓存硬约束 C1） ═══════════════
    //
    // 以下三条测试把「装配层零折叠、投影纯函数、前缀逐字节稳定」从**注释约定**
    // 升级为**机械断言**。它们是阶段 4b 的前置保障：
    //   - 若装配层偷偷加了裁剪，4b 的「入库保真 = 请求可补取」立论即刻失效；
    //   - 若投影引入任何不确定性，前缀缓存会静默退化（不报错，只变贵）。
    //
    // 注意：本条测试的旧注释（367-370 行）曾描述「10 步滑窗衰减 + 分级折叠」，
    // 那是历史设计，已被 434 行的「100% 完整保留原文」断言取代。

    /// C1-a：投影是纯函数 —— 同一 DB 状态连续投影，结果必须逐字节相同。
    ///
    /// 任何「按当前剩余预算动态裁剪」的实现都会让本测试变红，
    /// 因为那会导致同一历史消息在不同请求里被渲染成不同文本 → 前缀分叉。
    #[test]
    fn projection_is_pure_and_deterministic() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "投影纯函数", "confirm").unwrap();

        store::new_message(&conn, &s.id, "user", Some("开始".into()), false).unwrap();
        let tc = json!([{"id": "call_p", "type": "function", "function": {"name": "browser_navigate", "arguments": "{}"}}]);
        let a1 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a1.id, &tc, "", None).unwrap();
        let m_tool = crate::models::Message {
            id: "tp".into(), session_id: s.id.clone(), run_id: None, seq: 3, role: "tool".into(),
            content: Some("页面元素：\n".to_string() + &"<button @e1>登录</button>\n".repeat(400)),
            reasoning: None, tool_calls: None, tool_call_id: Some("call_p".into()),
            queued: false, usage: None, created_at: "2026-01-01T00:00:02Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_tool).unwrap();

        let render = || {
            let (msgs, _, _) = assemble_execution_context(&conn, &s.id, "sys", 128000);
            serde_json::to_string(&msgs.unwrap()).unwrap()
        };

        let r1 = render();
        let r2 = render();
        let r3 = render();
        assert_eq!(r1, r2, "连续两次投影结果必须逐字节相同");
        assert_eq!(r2, r3, "连续三次投影结果必须逐字节相同");
    }

    /// C1-b：装配层必须**逐字注入**入库内容，不得二次折叠。
    ///
    /// 这条锁死了一个关键事实：入库折叠是全链路唯一折叠。
    /// 如果未来有人在装配层加裁剪，这条会变红——那是正确的，
    /// 因为那会让 4b 的「入库全量落盘即可保证 agent 可补取」失去意义。
    #[test]
    fn projection_preserves_tool_content_verbatim() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "逐字保真", "confirm").unwrap();

        store::new_message(&conn, &s.id, "user", Some("开始".into()), false).unwrap();
        // 远超任何折叠预算的超长内容（含中文，顺带覆盖字符边界）
        let huge = "登录按钮组与表单结构说明\n".repeat(2000); // 约 26,000 字符
        let tc = json!([{"id": "call_v", "type": "function", "function": {"name": "browser_navigate", "arguments": "{}"}}]);
        let a1 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a1.id, &tc, "", None).unwrap();
        let m_tool = crate::models::Message {
            id: "tv".into(), session_id: s.id.clone(), run_id: None, seq: 3, role: "tool".into(),
            content: Some(huge.clone()), reasoning: None, tool_calls: None, tool_call_id: Some("call_v".into()),
            queued: false, usage: None, created_at: "2026-01-01T00:00:02Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_tool).unwrap();

        let (msgs, _, _) = assemble_execution_context(&conn, &s.id, "sys", 128000);
        let msgs = msgs.unwrap();
        let injected = msgs
            .iter()
            .find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_v"))
            .expect("必须找到 tool 消息");
        assert_eq!(
            injected["content"].as_str().unwrap(),
            huge,
            "装配层必须逐字注入，绝不可二次折叠"
        );
    }

    /// C1-c：追加新轮次后，旧前缀序列化结果必须不变（前缀稳定 → 缓存可命中）。
    #[test]
    fn prefix_stable_across_appended_turns() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "前缀稳定", "confirm").unwrap();

        store::new_message(&conn, &s.id, "user", Some("第一轮".into()), false).unwrap();
        let tc = json!([{"id": "call_s", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]);
        let a1 = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a1.id, &tc, "", None).unwrap();
        let m_tool = crate::models::Message {
            id: "ts".into(), session_id: s.id.clone(), run_id: None, seq: 3, role: "tool".into(),
            content: Some("文件内容：核心逻辑说明".into()), reasoning: None, tool_calls: None,
            tool_call_id: Some("call_s".into()), queued: false, usage: None,
            created_at: "2026-01-01T00:00:02Z".into(), tool_events: vec![],
            duration_ms: None, turn_duration_ms: None, prompt_tokens: None, completion_tokens: None, total_tokens: None,
            cached_tokens: None, is_estimated: None, attachments: None, reverted_at: None, runtime_anchor: None,
        };
        store::insert_message(&conn, &m_tool).unwrap();

        let before = {
            let (m, _, _) = assemble_execution_context(&conn, &s.id, "sys", 128000);
            m.unwrap()
        };
        let before_len = before.len();

        // 追加第二轮
        store::new_message(&conn, &s.id, "user", Some("第二轮".into()), false).unwrap();
        store::new_message(&conn, &s.id, "assistant", Some("第二轮答复".into()), false).unwrap();

        let after = {
            let (m, _, _) = assemble_execution_context(&conn, &s.id, "sys", 128000);
            m.unwrap()
        };
        assert!(after.len() > before_len, "追加后消息数应增加");
        // 旧前缀逐条逐字节相同
        for (i, old) in before.iter().enumerate() {
            assert_eq!(
                serde_json::to_string(old).unwrap(),
                serde_json::to_string(&after[i]).unwrap(),
                "第 {i} 条消息的前缀被破坏，缓存将在此处分叉"
            );
        }
    }

    #[test]
    fn test_image_attachment_magic_correction_and_text_only_bypass() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "主会话", "confirm").unwrap();

        let temp_dir = std::env::temp_dir().join(format!("harness_msg_img_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let fake_png_path = temp_dir.join("screenshot.png");
        // 写入 JPEG 魔数内容但扩展名为 .png、mime_type 错标为 image/png
        let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00];
        std::fs::write(&fake_png_path, &jpeg_bytes).unwrap();

        let atts = vec![Attachment {
            id: "att1".into(),
            name: "screenshot.png".into(),
            mime_type: "image/png".into(),
            size: jpeg_bytes.len() as u64,
            path: fake_png_path.to_string_lossy().to_string(),
            is_image: true,
        }];
        let _u1 = store::new_message_with_attachments(
            &conn,
            &s.id,
            "user",
            Some("这是截图".into()),
            Some(atts),
            false,
            None,
        )
        .unwrap();

        // 1. 多模态主模型：应生成 image_url，且 data URL 自动纠偏为 data:image/jpeg;base64,...
        let (msgs_vision, _, _) = assemble_execution_context_with_vision(&conn, &s.id, "sys", 32000, true);
        let msgs_vision = msgs_vision.unwrap();
        let parts = msgs_vision[1]["content"].as_array().unwrap();
        let url = parts[1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,"), "实际 URL: {url}");

        // 2. 纯文本主模型（方式 B）：绝不生成 image_url，转为附带路径和 recognize_image 调用提示
        let (msgs_text, _, _) = assemble_execution_context_with_vision(&conn, &s.id, "sys", 32000, false);
        let msgs_text = msgs_text.unwrap();
        let content_str = msgs_text[1]["content"].as_str().unwrap();
        assert!(content_str.contains("recognize_image"));
        assert!(content_str.contains("screenshot.png"));
        assert!(!content_str.contains("data:image/"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    // ───────── 形态稳定化（P0-1）：tool 消息 content 的 JSON 形态不随文件存亡翻转 ─────────

    fn att_of(path: &str, is_image: bool) -> Attachment {
        Attachment {
            id: "att_x".into(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            size: 8,
            path: path.into(),
            is_image,
        }
    }

    const FAKE_PNG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    #[test]
    fn tool_content_is_array_when_image_file_missing() {
        // 文件不存在（模拟被 sweep_tmp 回收）
        let atts = vec![att_of("X:/definitely/not/exists/shot.png", true)];
        let (content, delta) = build_tool_content("截图完成", Some(&atts), true, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"))
        });
        assert!(
            content.is_array(),
            "文件缺失时 content 仍必须是数组，否则同一 seq 的 JSON 类型会翻转"
        );
        assert_eq!(delta, 20, "占位 part 按 20 token 估算");
    }

    #[test]
    fn tool_content_placeholder_part_present_when_file_missing() {
        let atts = vec![att_of("X:/gone/shot.png", true)];
        let (content, _) = build_tool_content("截图完成", Some(&atts), true, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"))
        });
        let parts = content.as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "截图完成", "主 text 必须在首位");
        assert_eq!(parts[1]["type"], "text");
        assert!(
            parts[1]["text"]
                .as_str()
                .unwrap()
                .starts_with("[图片已过期"),
            "应含占位文案，实际: {}",
            parts[1]["text"]
        );
        // 缺失时绝不出现 image_url
        assert!(!parts.iter().any(|p| p["type"] == "image_url"));
    }

    #[test]
    fn tool_content_has_image_url_when_file_exists() {
        let atts = vec![att_of("C:/tmp/shot.png", true)];
        let (content, delta) = build_tool_content("截图完成", Some(&atts), true, |_| {
            Ok(FAKE_PNG.to_vec())
        });
        let parts = content.as_array().unwrap();
        assert_eq!(parts[0]["text"], "截图完成");
        assert_eq!(parts[1]["type"], "image_url");
        assert!(parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert_eq!(delta, 1000, "真图按 1000 token 估算");
    }

    #[test]
    fn tool_content_stays_string_without_image_attachments() {
        // 无附件
        let (c1, d1) = build_tool_content("普通工具输出", None, true, |_| unreachable!());
        assert!(c1.is_string(), "无附件时必须保持字符串形态（不破坏普通消息）");
        assert_eq!(d1, 0);

        // 只有非图片附件
        let atts = vec![att_of("C:/tmp/a.txt", false)];
        let (c2, d2) = build_tool_content("普通工具输出", Some(&atts), true, |_| unreachable!());
        assert!(c2.is_string(), "非图片附件同样保持字符串形态");
        assert_eq!(d2, 0);
    }

    /// ★ 核心契约：同一条消息，文件在 / 不在两种情况下 content **都是数组**。
    #[test]
    fn tool_content_json_type_is_stable_across_file_lifecycle() {
        let atts = vec![att_of("C:/tmp/shot.png", true)];
        let (when_present, _) = build_tool_content("截图完成", Some(&atts), true, |_| {
            Ok(FAKE_PNG.to_vec())
        });
        let (when_gone, _) = build_tool_content("截图完成", Some(&atts), true, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"))
        });
        assert!(when_present.is_array());
        assert!(when_gone.is_array());
        assert_eq!(
            when_present.as_array().unwrap().len(),
            when_gone.as_array().unwrap().len(),
            "parts 数量也必须一致（槽位稳定，只是退化内容不同）"
        );
        // 槽位稳定：数量一致、首位恒为 text（内容退化只发生在单个槽位内部，
        // JSON 类型与数组长度不变 —— 这才是前缀缓存能命中的字节级前提）
        let types_head = |v: &Value| -> String {
            v.as_array().unwrap()[0]["type"].as_str().unwrap_or("?").to_string()
        };
        assert_eq!(types_head(&when_present), "text");
        assert_eq!(types_head(&when_gone), "text");
    }

    /// 端到端：真正经过 assemble 链路，验证「同一 session 内文件被删前后 content 都是数组」。
    #[test]
    fn assembled_tool_message_shape_survives_file_deletion() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\workspace", None, "形态稳定", "confirm").unwrap();

        let temp_dir =
            std::env::temp_dir().join(format!("harness_shape_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let img = temp_dir.join("shot.png");
        std::fs::write(&img, FAKE_PNG).unwrap();

        // user 消息（使 tool 消息处于活跃轮次：m.seq >= last_user_seq）
        let u = store::new_message(&conn, &s.id, "user", Some("截个图".into()), false).unwrap();
        let tc = json!([{"id": "call_shot", "type": "function", "function": {"name": "desktop_screenshot", "arguments": "{}"}}]);
        let a = store::new_message(&conn, &s.id, "assistant", None, false).unwrap();
        store::update_message_tool_calls(&conn, &a.id, &tc, "", None).unwrap();

        let atts = vec![Attachment {
            id: "att1".into(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            size: FAKE_PNG.len() as u64,
            path: img.to_string_lossy().to_string(),
            is_image: true,
        }];
        let m_tool = crate::models::Message {
            id: "t_shot".into(),
            session_id: s.id.clone(),
            run_id: None,
            seq: u.seq + 2,
            role: "tool".into(),
            content: Some("已保存截图".into()),
            reasoning: None,
            tool_calls: None,
            tool_call_id: Some("call_shot".into()),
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
            attachments: Some(atts),
            reverted_at: None,
            runtime_anchor: None,
        };
        store::insert_message(&conn, &m_tool).unwrap();

        let find_tool = |msgs: &Vec<Value>| -> Value {
            msgs.iter()
                .find(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some("call_shot"))
                .cloned()
                .unwrap()
        };

        // ① 文件在 → 数组且含 image_url
        let (m1, _, _) = assemble_execution_context_with_vision(&conn, &s.id, "sys", 128000, true);
        let t1 = find_tool(&m1.unwrap());
        assert!(t1["content"].is_array(), "文件在时 content 必须是数组");
        assert_eq!(t1["content"][1]["type"], "image_url");

        // ② 文件被回收 → 仍必须是数组（形态不翻转），且第 2 槽位退化为占位 text
        std::fs::remove_file(&img).unwrap();
        let (m2, _, _) = assemble_execution_context_with_vision(&conn, &s.id, "sys", 128000, true);
        let t2 = find_tool(&m2.unwrap());
        assert!(
            t2["content"].is_array(),
            "文件被回收后 content 必须仍是数组 —— 这是本次事故的核心契约"
        );
        assert_eq!(t2["content"][0]["type"], "text");
        assert!(t2["content"][1]["text"]
            .as_str()
            .unwrap()
            .starts_with("[图片已过期"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
