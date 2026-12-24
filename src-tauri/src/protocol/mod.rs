//! 模型请求协议抽象与分发网关
//!
//! 支持四类协议：
//! - ChatCompletions: OpenAI 标准接口 (/chat/completions)
//! - Messages: Anthropic Claude 原生接口 (/v1/messages)
//! - Response: OpenAI Responses 新版统一接口 (/v1/responses)
//! - SystemOne: TypeSafe Jev 专用极速决策门控接口 (/v1/systemone)

pub mod anthropic;
pub mod openai_chat;
pub mod openai_responses;
pub mod transpiler;

#[cfg(test)]
pub mod tests;

use crate::llm::{LlmCfg, LlmResult};
use crate::models::RequestProtocol;
use serde_json::Value;

/// 流式读取「首包」的最长等待（秒）。
///
/// 这是长任务首轮最容易被误杀的地方：系统规则 + 项目记忆 + 长 goal 提示词一起灌进去，
/// prefill 本就最久；推理型模型还会把 reasoning 缓存在服务端，客户端在该窗口内收不到任何可见增量。
/// 历史值 120s 对长上下文 + 深度推理明显偏紧（实证：长任务首轮思考中途被判「网络响应超时」）。
pub const STREAM_FIRST_CHUNK_TIMEOUT_SECS: u64 = 300;

/// 已经吐过 token 后，允许的最长「静默间隔」（秒）。
///
/// 超过则判定为网络半开挂死（连接还在但不来数据）。相比首包窗口更短，因为此时语义上
/// 模型已在生成中，长时间无数据基本只有链路故障一种解释。
pub const STREAM_IDLE_TIMEOUT_SECS: u64 = 120;

/// 统一流式入口：根据 cfg.protocol 自动路由至对应协议适配器
pub async fn dispatch_chat_stream(
    cfg: &LlmCfg,
    messages: &[Value],
    tools: &[Value],
    on_text: impl FnMut(&str) + Send,
    on_reasoning: impl FnMut(&str) + Send,
) -> Result<LlmResult, String> {
    dispatch_chat_stream_full(cfg, messages, tools, on_text, on_reasoning, |_| {}).await
}

pub async fn dispatch_chat_stream_full(
    cfg: &LlmCfg,
    messages: &[Value],
    tools: &[Value],
    on_text: impl FnMut(&str) + Send,
    on_reasoning: impl FnMut(&str) + Send,
    on_tool: impl FnMut(crate::llm::ToolCallChunk) + Send,
) -> Result<LlmResult, String> {
    match cfg.protocol {
        RequestProtocol::ChatCompletions => {
            openai_chat::chat_stream_full(cfg, messages, tools, on_text, on_reasoning, on_tool).await
        }
        RequestProtocol::Messages => {
            anthropic::chat_stream_full(cfg, messages, tools, on_text, on_reasoning, on_tool).await
        }
        RequestProtocol::Response => {
            openai_responses::chat_stream_full(cfg, messages, tools, on_text, on_reasoning, on_tool).await
        }
        RequestProtocol::SystemOne => Err(
            "SystemOne 协议为极速结构化决策门控协议（POST /v1/systemone），不支持通用对话补全。\n\
            请在设置中为主对话选择 OpenAI Chat、Claude Messages 或 OpenAI Response 协议，将 SystemOne 分配为决策模型。"
                .into(),
        ),
    }
}
