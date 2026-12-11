//! LLM 错误分类（Error Classification）
//!
//! ## 背景：为什么需要这一层
//! 历史实现在 `agent/mod.rs` 里用**字符串白名单**判断「这个错误值不值得重试」：
//! ```ignore
//! let is_network_error = e.contains("流读取失败") || e.contains("请求失败")
//!     || e.contains("timed out") || e.contains("connection reset")
//!     || e.contains("429") || e.contains("502") || e.contains("503") || e.contains("504");
//! ```
//! 只有命中这 8 个关键词才会进入退避重试；**不命中就直接判为不可恢复、终止本轮**。
//!
//! 实证后果（会话 2f78d6db）：一次 DNS/连接层面的瞬态故障，因为错误文本不含上述关键词，
//! 表现为「只发了 1 次请求、0 token、1.7 秒就 failed」，而 `recovery_for(LlmTransport)`
//! 精心设计的退避重试表**根本没被用上**——闸门开在错误的判定方式上。
//!
//! ## 设计原则：默认可重试，白名单只列「不可恢复」
//! 网络世界的不确定性决定了：**无法穷举所有瞬态故障的文案**。
//! 因此本模块反转判定方向：
//! - 只有**明确的永久性故障**（鉴权失败、模型不存在、请求非法、额度耗尽）才判为不可恢复；
//! - 其余一律视为**可重试**，交给 [`super::recovery::recovery_for`] 的退避表裁决次数上限。
//!
//! 这样即使出现从未见过的错误文案，也只会多试两次再失败，而不会一次就放弃整轮任务。

/// LLM 调用失败的分类结果。
///
/// 与 [`super::termination::TerminationReason`] 的分工：
/// 本枚举只描述**这次失败的性质**，不关心 run 如何收尾；
/// 由调用方据此决定「重试」还是「终止」，并把终止归因映射为 `LlmTransport` 或 `Fatal`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LlmErrorClass {
    /// 瞬态故障：网络抖动、超时、限流、网关 5xx、DNS/TLS 握手失败等。
    /// **默认可重试** —— 这是本模块的兜底类别。
    Transient,
    /// 永久性故障：鉴权失败、模型不存在、请求参数非法、额度耗尽。
    /// 重试无意义，应立即终止并告知用户检查配置。
    Permanent,
}

impl LlmErrorClass {
    pub fn is_retryable(self) -> bool {
        matches!(self, LlmErrorClass::Transient)
    }

    /// 供日志与前端提示使用的中文说明。
    pub fn label(self) -> &'static str {
        match self {
            LlmErrorClass::Transient => "模型连接中断（可重试）",
            LlmErrorClass::Permanent => "模型配置或鉴权错误（不可重试）",
        }
    }
}

/// 判定错误文本属于「永久性」的特征片段（**只有列在这里的才不可重试**）。
///
/// 收录标准：这些状态的共同特点是「原样重发一百次结果也不会变」。
const PERMANENT_MARKERS: &[&str] = &[
    // 鉴权与权限
    "401", "403", "Unauthorized", "unauthorized", "Forbidden", "forbidden",
    "invalid_api_key", "invalid api key", "API key", "api_key",
    // 模型不存在 / 未启用
    "model_not_found", "model not found", "does not exist", "no such model",
    // 请求本身非法
    "400", "Bad Request", "invalid_request_error", "invalid request",
    "context_length_exceeded", "maximum context length", "too many tokens",
    // 额度与计费
    "insufficient_quota", "insufficient quota", "余额不足", "配额",
    // 404 端点/路由错误（配置写错地址）
    "404",
];

/// 判定错误文本属于「瞬态」的强特征（用于提高判定信心与可读性，不影响兜底逻辑）。
///
/// 注意：**即使不命中这里的任何一项，也会被判为 `Transient`**。
/// 这张表的作用只是让意图更清晰、并让单测能表达「这些典型瞬态必须可重试」。
const TRANSIENT_MARKERS: &[&str] = &[
    "流读取失败", "请求失败", "error decoding response body", "timed out", "timeout",
    "connection reset", "connection refused", "connection closed", "broken pipe",
    "dns", "Name or service not known", "temporary failure in name resolution",
    "tls", "handshake", "handshake failure", "certificate",
    "429", "500", "502", "503", "504",
    "eof", "unexpected eof", "incomplete",
    "proxy", "代理",
];

/// 对一次 LLM 调用失败做分类（纯函数，无 IO，可独立单测）。
///
/// 判定顺序：
/// 1. 命中 [`PERMANENT_MARKERS`] → `Permanent`（唯一不可重试出口）
/// 2. 其余一切（含命中 [`TRANSIENT_MARKERS`] 与从未见过的文案）→ `Transient`
///
/// 这条「默认 Transient」规则是本模块的核心：
/// 历史上正是因为要求「必须在白名单里才算网络错误」，导致 DNS/代理类故障一次就放弃整轮。
pub fn classify_llm_error(message: &str) -> LlmErrorClass {
    if message.trim().is_empty() {
        // 空错误文本无法判断成因，按可重试处理（重试两次的代价远小于丢失整轮任务）
        return LlmErrorClass::Transient;
    }
    let lower = message.to_lowercase();
    for marker in PERMANENT_MARKERS {
        if lower.contains(&marker.to_lowercase()) {
            return LlmErrorClass::Permanent;
        }
    }
    LlmErrorClass::Transient
}

/// 判断错误文本是否命中「典型瞬态特征」（仅用于诊断展示与测试断言）。
///
/// 与 [`classify_llm_error`] 的关系：本函数**不参与**重试决策，
/// 只为「这个错误看起来像什么」提供人类可读线索。
pub fn looks_like_known_transient(message: &str) -> bool {
    let lower = message.to_lowercase();
    TRANSIENT_MARKERS.iter().any(|m| lower.contains(&m.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_error_defaults_to_transient() {
        // 核心回归：会话 2f78d6db 中那个「1 次请求就 failed」的错误
        // 很可能就是这类未被白名单收录的文案。默认必须可重试。
        let unseen = "调用模型时发生未知异常：reqwest error: builder error";
        assert_eq!(classify_llm_error(unseen), LlmErrorClass::Transient);
        assert!(classify_llm_error(unseen).is_retryable());
    }

    #[test]
    fn typical_transient_errors_are_retryable() {
        for msg in [
            "流读取失败: connection reset by peer",
            "请求失败: timed out",
            "connection refused",
            "dns error: temporary failure in name resolution",
            "tls handshake failure",
            "502 Bad Gateway",
            "503 Service Unavailable",
            "429 Too Many Requests",
            "error decoding response body",
            "proxy connect error",
        ] {
            assert_eq!(
                classify_llm_error(msg),
                LlmErrorClass::Transient,
                "应可重试却没判为 Transient: {msg}"
            );
        }
    }

    #[test]
    fn permanent_errors_are_not_retryable() {
        for msg in [
            "401 Unauthorized",
            "403 Forbidden",
            "invalid_api_key provided",
            "model_not_found: deepseek-x",
            "400 Bad Request: invalid_request_error",
            "context_length_exceeded",
            "insufficient_quota",
            "404 page not found",
        ] {
            assert_eq!(
                classify_llm_error(msg),
                LlmErrorClass::Permanent,
                "应不可重试却判成 Transient: {msg}"
            );
            assert!(!classify_llm_error(msg).is_retryable());
        }
    }

    #[test]
    fn empty_message_is_treated_as_transient() {
        assert_eq!(classify_llm_error(""), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("   "), LlmErrorClass::Transient);
    }

    #[test]
    fn permanent_takes_precedence_over_transient_markers() {
        // 同时含 503（瞬态）与 unauthorized（永久）时，以永久为准，避免无意义重试
        let mixed = "503 Service Unavailable but 401 Unauthorized in body";
        assert_eq!(classify_llm_error(mixed), LlmErrorClass::Permanent);
    }

    #[test]
    fn classification_is_case_insensitive() {
        assert_eq!(classify_llm_error("UNAUTHORIZED"), LlmErrorClass::Permanent);
        assert_eq!(classify_llm_error("Timeout"), LlmErrorClass::Transient);
    }

    #[test]
    fn labels_are_non_empty() {
        for c in [LlmErrorClass::Transient, LlmErrorClass::Permanent] {
            assert!(!c.label().is_empty());
        }
    }

    #[test]
    fn known_transient_helper_recognizes_samples_but_gates_nothing() {
        assert!(looks_like_known_transient("connection reset"));
        assert!(!looks_like_known_transient("完全未见过的新错误"));
        // 诊断辅助函数不影响分类：未命中也会被判为 Transient
        assert_eq!(
            classify_llm_error("完全未见过的新错误"),
            LlmErrorClass::Transient
        );
    }
}
