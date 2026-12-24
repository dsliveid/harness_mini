//! OpenAI Responses 协议流式适配器 (/v1/responses)

use super::transpiler::transpile_to_responses;
use crate::llm::{get_client, finish, truncate, LlmCfg, LlmResult, ToolCallAcc};
use futures::StreamExt;
use serde_json::{json, Value};

/// 规范化 OpenAI /v1/responses 端点
pub fn endpoint(base_url: &str) -> String {
    let b = base_url.trim().trim_end_matches('/');
    let b = b
        .strip_suffix("/v1/responses")
        .or_else(|| b.strip_suffix("/responses"))
        .unwrap_or(b);
    if b.ends_with("/v1") {
        format!("{b}/responses")
    } else {
        format!("{b}/v1/responses")
    }
}

pub async fn chat_stream(
    cfg: &LlmCfg,
    messages: &[Value],
    tools: &[Value],
    on_text: impl FnMut(&str) + Send,
    on_reasoning: impl FnMut(&str) + Send,
) -> Result<LlmResult, String> {
    chat_stream_full(cfg, messages, tools, on_text, on_reasoning, |_| {}).await
}

pub async fn chat_stream_full(
    cfg: &LlmCfg,
    messages: &[Value],
    tools: &[Value],
    mut on_text: impl FnMut(&str) + Send,
    mut on_reasoning: impl FnMut(&str) + Send,
    mut on_tool: impl FnMut(crate::llm::ToolCallChunk) + Send,
) -> Result<LlmResult, String> {
    let url = endpoint(&cfg.base_url);
    let payload = transpile_to_responses(messages, tools);

    let mut body = json!({
        "model": cfg.model,
        "input": payload.input,
        "stream": true,
    });

    if let Some(inst) = payload.instructions {
        body["instructions"] = Value::String(inst);
    }

    if !payload.tools.is_empty() {
        body["tools"] = Value::Array(payload.tools);
    }

    let session_id = cfg.effective_session_id();
    let resp = get_client(cfg.proxy_url.as_deref())
        .post(&url)
        .bearer_auth(&cfg.api_key)
        .header("content-type", "application/json")
        .header("x-opencode-session", &session_id)
        .header("x-session-id", &session_id)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Responses 请求失败: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("Responses API 返回 {status}: {}", truncate(&text, 2000)));
    }

    let mut stream = resp.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut result = LlmResult::default();
    let mut calls: Vec<Option<ToolCallAcc>> = Vec::new();

    let mut curr_event_name = String::new();
    let mut curr_call_idx: Option<usize> = None;

    // 超时策略与 OpenAI Chat 协议对齐（唯一来源：protocol::STREAM_*_TIMEOUT_SECS）。
    // 历史实现是裸 `stream.next().await`，无任何超时：链路半开时会永久挂住，
    // 表现为「界面一直停在思考中」且长任务守护进程永远等不到空闲。
    let mut has_received_token = false;
    loop {
        let chunk_timeout = if !has_received_token {
            std::time::Duration::from_secs(super::STREAM_FIRST_CHUNK_TIMEOUT_SECS)
        } else {
            std::time::Duration::from_secs(super::STREAM_IDLE_TIMEOUT_SECS)
        };
        let chunk = match tokio::time::timeout(chunk_timeout, stream.next()).await {
            Ok(Some(c)) => c.map_err(|e| format!("流读取失败: {e}"))?,
            Ok(None) => break,
            Err(_) => {
                let reason = if !has_received_token {
                    format!("首字等待超时 ({}s 无响应)", super::STREAM_FIRST_CHUNK_TIMEOUT_SECS)
                } else {
                    format!("数据块传输停滞 ({}s 无新数据)", super::STREAM_IDLE_TIMEOUT_SECS)
                };
                return Err(format!("流读取失败: 网络响应超时（{reason}），远程模型服务停止响应"));
            }
        };
        buffer.extend_from_slice(&chunk);

        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();

            if let Some(event) = line.strip_prefix("event:") {
                curr_event_name = event.trim().to_string();
                continue;
            }

            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }

            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // 获取事件类型（可能在 event 行，也可能在 JSON 内部的 type 字段）
            let event_type = v
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or(&curr_event_name);

            match event_type {
                "response.output_item.added" => {
                    if let Some(item) = v.get("item") {
                        if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                            let call_id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(|i| i.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("")
                                .to_string();
                            let idx = calls.len();
                            calls.push(Some(ToolCallAcc {
                                id: call_id.clone(),
                                name: name.clone(),
                                args: String::new(),
                            }));
                            curr_call_idx = Some(idx);
                            on_tool(crate::llm::ToolCallChunk {
                                index: idx,
                                id: Some(&call_id),
                                name: Some(&name),
                                args_delta: None,
                            });
                        }
                    }
                }
                "response.text.delta" => {
                    if let Some(delta) = v.get("delta").and_then(|d| d.as_str()) {
                        if !delta.is_empty() {
                            has_received_token = true;
                            result.content.push_str(delta);
                            on_text(delta);
                        }
                    }
                }
                "response.reasoning.delta" | "response.thought.delta" => {
                    if let Some(delta) = v.get("delta").and_then(|d| d.as_str()) {
                        if !delta.is_empty() {
                            has_received_token = true;
                            result.reasoning.push_str(delta);
                            on_reasoning(delta);
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    if let Some(delta) = v.get("delta").and_then(|d| d.as_str()) {
                        has_received_token = true;
                        let idx = curr_call_idx.unwrap_or(calls.len().saturating_sub(1));
                        if let Some(idx_val) = curr_call_idx {
                            if idx_val < calls.len() {
                                if let Some(ref mut c) = calls[idx_val] {
                                    c.args.push_str(delta);
                                }
                            }
                        } else if let Some(last) = calls.last_mut().and_then(|c| c.as_mut()) {
                            last.args.push_str(delta);
                        }
                        on_tool(crate::llm::ToolCallChunk {
                            index: idx,
                            id: None,
                            name: None,
                            args_delta: Some(delta),
                        });
                    }
                }
                "response.output_item.done" => {
                    curr_call_idx = None;
                }
                "response.completed" | "response.done" => {
                    if let Some(response_obj) = v.get("response") {
                        if let Some(usage) = response_obj.get("usage") {
                            result.usage = Some(usage.clone());
                        }
                    }
                    return Ok(finish(result, &mut calls));
                }
                "error" => {
                    let msg = v
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("Responses API 返回错误");
                    return Err(msg.to_string());
                }
                _ => {}
            }
        }
    }

    let partial_len = result.content.chars().count() + result.reasoning.chars().count();
    Err(format!(
        "流读取失败: 远程模型服务未收到 response.completed 即异常关闭连接 (Unexpected EOF, 已接收 {} 字符)",
        partial_len
    ))
}
