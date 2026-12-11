use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 模型请求协议定义
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RequestProtocol {
    #[default]
    ChatCompletions, // OpenAI 兼容标准接口 (/chat/completions)
    Messages,        // Anthropic Claude 接口 (/v1/messages)
    Response,        // OpenAI 新一代 Responses 接口 (/v1/responses)
    #[serde(rename = "systemone", alias = "system_one")]
    SystemOne,       // Jev / TypeSafe 决策专用接口 (/v1/systemone)
}

impl RequestProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Messages => "messages",
            Self::Response => "response",
            Self::SystemOne => "systemone",
        }
    }

    /// 判断该协议是否具备作为 Agent 主会话多轮对话的能力
    pub fn is_chat_capable(&self) -> bool {
        matches!(self, Self::ChatCompletions | Self::Messages | Self::Response)
    }

    /// 启发式智能推断默认协议（用于老配置自动迁移与用户未指定时）
    pub fn infer(base_url: &str, model_id: &str) -> Self {
        let b = base_url.to_lowercase();
        let m = model_id.to_lowercase();
        if b.contains("systemone")
            || b.contains("typesafe")
            || m.contains("systemone")
            || m.starts_with("jev")
            || (b.contains("opencode.ai/zen") && m.contains("jev"))
        {
            Self::SystemOne
        } else if b.contains("anthropic") || m.starts_with("claude") {
            Self::Messages
        } else if b.contains("responses") || b.ends_with("/responses") {
            Self::Response
        } else {
            Self::ChatCompletions
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCfg {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// 该厂商下配置的模型列表（同一厂商可配多个模型）
    #[serde(default)]
    pub models: Vec<String>,
    /// 旧版单模型字段，仅用于读取旧配置并迁移到 models
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    /// 每个模型绑定的请求协议 (chat_completions, messages, response, systemone)
    #[serde(default)]
    pub model_protocols: HashMap<String, RequestProtocol>,
}

impl ProviderCfg {
    pub fn get_model_protocol(&self, model: &str) -> RequestProtocol {
        self.model_protocols
            .get(model)
            .copied()
            .unwrap_or_else(|| RequestProtocol::infer(&self.base_url, model))
    }
}

fn default_access_mode() -> String {
    "confirm".into()
}

/// 规范化访问模式取值：仅接受 confirm / full_access，其余（含空串、历史 NULL）一律按 confirm。
/// 访问模式为会话级、无“跟随全局”状态，因此运行时与落库始终是具体值。
pub fn normalize_access_mode(mode: &str) -> String {
    if mode == "full_access" {
        "full_access".into()
    } else {
        "confirm".into()
    }
}
pub fn default_max_steps() -> u32 {
    100
}
pub fn default_task_subtask_max_steps() -> u32 {
    50
}
fn default_cmd_timeout() -> u64 {
    120
}
fn default_ctx_tokens() -> usize {
    64000
}

pub fn default_proxy_url() -> Option<String> {
    Some("http://127.0.0.1:7890".to_string())
}

fn default_jev_base_url() -> String {
    "https://api.typesafe.ai".into()
}
fn default_jev_model() -> String {
    "jev-latest".into()
}
fn default_jev_timeout() -> u64 {
    800
}
fn default_jev_min_confidence() -> f32 {
    0.60
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct JevCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_jev_base_url")]
    pub base_url: String,
    #[serde(default = "default_jev_model")]
    pub model: String,
    /// 鉴权 API Key（经 secrets 表 AES-256-GCM 加密，入库时清空，读出时注入）
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_jev_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_jev_min_confidence")]
    pub min_confidence: f32,
    #[serde(default)]
    pub features: JevFeatures,
}

impl Default for JevCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_jev_base_url(),
            model: default_jev_model(),
            api_key: String::new(),
            timeout_ms: default_jev_timeout(),
            min_confidence: default_jev_min_confidence(),
            features: JevFeatures::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct JevFeatures {
    /// 痛点 1：记忆写入与提炼门控
    #[serde(default = "default_true")]
    pub memory_gate: bool,
    /// 痛点 2 & 3：任务复杂度感知与思考深度/调研路由
    #[serde(default = "default_true")]
    pub thinking_depth: bool,
    /// 场景 4：命令破坏性高危语义双保险
    #[serde(default = "default_true")]
    pub command_guard: bool,
    /// 场景 5：方案可行性体检（手动按钮）
    #[serde(default = "default_true")]
    pub plan_review_manual: bool,
    /// 场景 5：方案自动体检
    #[serde(default)]
    pub plan_review_auto: bool,
}

impl Default for JevFeatures {
    fn default() -> Self {
        Self {
            memory_gate: true,
            thinking_depth: true,
            command_guard: true,
            plan_review_manual: true,
            plan_review_auto: false,
        }
    }
}



#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub risk: String,
    pub is_temp: bool,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub scope_label: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SettingsData {
    #[serde(default)]
    pub providers: Vec<ProviderCfg>,
    #[serde(default)]
    pub active_provider_id: Option<String>,
    /// 全局激活的模型（属于 active_provider_id 指向的厂商），缺省时取该厂商第一个模型
    #[serde(default)]
    pub active_model_id: Option<String>,
    #[serde(default)]
    pub active_model: Option<String>,
    #[serde(default = "default_access_mode")]
    pub global_access_mode: String,
    /// 全局新建主对话的默认最大工具调用步数（默认 100）
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    /// 专职子任务默认最大工具调用步数（默认 50）
    #[serde(default = "default_task_subtask_max_steps")]
    pub task_subtask_max_steps: u32,
    #[serde(default = "default_cmd_timeout")]
    pub command_timeout_secs: u64,
    #[serde(default = "default_ctx_tokens")]
    pub context_token_limit: usize,
    #[serde(default)]
    pub model_context_limits: std::collections::HashMap<String, usize>,
    /// 各模型的能力映射：key 为 "provider_id:model_name" 或 "model_name"，value 为能力列表如 ["chat", "image_gen", "vision"]
    #[serde(default)]
    pub model_capabilities: std::collections::HashMap<String, Vec<String>>,
    /// 全局默认生图模型配置
    #[serde(default)]
    pub active_image_provider_id: Option<String>,
    #[serde(default)]
    pub active_image_model_id: Option<String>,
    /// 全局默认视觉感知模型配置
    #[serde(default)]
    pub active_vision_provider_id: Option<String>,
    #[serde(default)]
    pub active_vision_model_id: Option<String>,
    /// 全局默认判断决策模型配置
    #[serde(default)]
    pub active_decision_provider_id: Option<String>,
    #[serde(default)]
    pub active_decision_model_id: Option<String>,
    #[serde(default)]
    pub last_workspace_path: Option<String>,
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    #[serde(default)]
    pub disabled_sops: Vec<String>,
    /// 全局默认思考程度（"low" | "medium" | "high" | None / "default" 不传）
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 是否启用全局网络代理
    #[serde(default)]
    pub proxy_enabled: bool,
    /// 自定义代理地址（例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7890）
    #[serde(default = "default_proxy_url")]
    pub proxy_url: Option<String>,
    /// Jev 兼容配置（已废弃独立网关模式，保留兼容反序列化）
    #[serde(default)]
    pub jev: JevCfg,
}

impl Default for SettingsData {
    fn default() -> Self {
        Self {
            providers: vec![],
            active_provider_id: None,
            active_model_id: None,
            active_model: None,
            global_access_mode: default_access_mode(),
            max_steps: default_max_steps(),
            task_subtask_max_steps: default_task_subtask_max_steps(),
            command_timeout_secs: default_cmd_timeout(),
            context_token_limit: default_ctx_tokens(),
            model_context_limits: std::collections::HashMap::new(),
            model_capabilities: std::collections::HashMap::new(),
            active_image_provider_id: None,
            active_image_model_id: None,
            active_vision_provider_id: None,
            active_vision_model_id: None,
            active_decision_provider_id: None,
            active_decision_model_id: None,
            last_workspace_path: None,
            disabled_tools: vec![],
            disabled_sops: vec![],
            reasoning_effort: None,
            proxy_enabled: false,
            proxy_url: default_proxy_url(),
            jev: JevCfg::default(),
        }
    }
}

/// 生效上下文上限的解析来源层级（用于设置页如实展示，消除口径误导）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLimitSource {
    /// 来自 `provider_id:model` 精确键
    ProviderModel,
    /// 来自模型名键
    Model,
    /// 来自模型名启发式推断
    Inferred,
    /// 回落到全局默认 `contextTokenLimit`
    GlobalDefault,
}

impl ContextLimitSource {
    /// 中文来源说明（前端直接消费，避免各处硬编码文案漂移）。
    pub fn label(self) -> &'static str {
        match self {
            ContextLimitSource::ProviderModel => "厂商+模型精确配置",
            ContextLimitSource::Model => "模型配置表",
            ContextLimitSource::Inferred => "模型名启发式推断",
            ContextLimitSource::GlobalDefault => "全局默认值",
        }
    }
}

/// 生效上下文上限及其来源（`Settings::resolve_context_limit_explained` 的返回体）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextLimitResolution {
    pub value: usize,
    pub source: ContextLimitSource,
}

impl ContextLimitResolution {
    /// 用于日志/设置页展示的单行说明，例如 `800000（来自 模型配置表）`。
    pub fn describe(&self) -> String {
        format!("{}（来自 {}）", self.value, self.source.label())
    }
}

/// 根据模型名称启发式推断预设上下文上限
pub fn infer_model_context_limit(model: &str) -> usize {
    let lower = model.to_lowercase();
    // 优先检查显式上下文规格标识（避免被厂商名提前拦截，例如 deepseek-64k 或 deepseek-1m）
    if lower.contains("2m") || lower.contains("2000k") || lower.contains("200w") {
        1_600_000
    } else if lower.contains("1m") || lower.contains("1000k") || lower.contains("100w") {
        800_000
    } else if lower.contains("500k") {
        400_000
    } else if lower.contains("200k") {
        180_000
    } else if lower.contains("128k") {
        110_000
    } else if lower.contains("64k") {
        56_000
    } else if lower.contains("32k") {
        28_000
    } else if lower.contains("16k") {
        14_000
    } else if lower.contains("8k") {
        7_000
    // 海外阵营旗舰 1M 窗口
    } else if lower.contains("gpt-5") || lower.contains("gpt5") {
        800_000
    } else if lower.contains("opus-5") || lower.contains("claude-5") || lower.contains("claude-opus-5") {
        800_000
    } else if lower.contains("gemini") {
        // Gemini 系列（如 Gemini 1.5 / 2.0 / 3.8 Flash 等）支持 1M - 2M 窗口
        800_000
    } else if lower.contains("deepseek") {
        // DeepSeek 原生支持 1M 窗口（如 DeepSeek-v4-flash、deepseek-chat 等）
        800_000
    } else if lower.contains("qwen-3") || lower.contains("qwen3") {
        // Qwen3 / Qwen3.8 系列（如 Qwen3.8-flash）原生 1M 窗口
        800_000
    } else if lower.contains("glm-5") || lower.contains("glm5") {
        // GLM-5 / GLM-5.3 系列（如 GLM-5.3-flash）原生 1M 窗口
        800_000
    } else if lower.contains("claude") {
        180_000
    } else if lower.contains("o1") || lower.contains("o3") {
        180_000
    } else if lower.contains("gpt-4o") || lower.contains("gpt-4.5") {
        110_000
    } else if lower.contains("qwen") || lower.contains("千问") {
        if lower.contains("long") {
            800_000
        } else {
            110_000
        }
    } else if lower.contains("glm") {
        if lower.contains("long") {
            800_000
        } else {
            110_000
        }
    } else if lower.contains("kimi") || lower.contains("moonshot") {
        if lower.contains("long") {
            800_000
        } else {
            180_000
        }
    } else if lower.contains("llama-3.1") || lower.contains("llama-3.2") || lower.contains("llama-3.3") || lower.contains("mistral-large") || lower.contains("codestral") {
        110_000
    } else {
        64_000
    }
}

impl SettingsData {
    /// 旧版配置迁移：models 为空且 model 非空时，把单模型迁移进 models
    pub fn migrate_legacy_model(&mut self) {
        for p in self.providers.iter_mut() {
            if p.models.is_empty() && !p.model.is_empty() {
                p.models = vec![p.model.clone()];
            }
        }
    }

    /// 统一 active_model_id 与 active_model 两个字段，双向兼容
    pub fn normalize(&mut self) {
        self.migrate_legacy_model();
        let m = self.active_model_id.clone().or_else(|| self.active_model.clone());
        self.active_model_id = m.clone();
        self.active_model = m;
        // 若厂商明确属于通用对话网关且不是 SystemOne/Jev 兼容节点，但模型被误设为 SystemOne，进行纠偏
        for p in &mut self.providers {
            let is_systemone_capable = p.base_url.contains("typesafe")
                || p.base_url.contains("systemone")
                || p.base_url.contains("opencode.ai/zen");
            if !is_systemone_capable {
                for (model_name, proto) in p.model_protocols.iter_mut() {
                    if *proto == RequestProtocol::SystemOne && !model_name.to_lowercase().starts_with("jev") {
                        *proto = if p.base_url.contains("anthropic") || model_name.to_lowercase().starts_with("claude") {
                            RequestProtocol::Messages
                        } else if p.base_url.contains("responses") || p.base_url.ends_with("/responses") {
                            RequestProtocol::Response
                        } else {
                            RequestProtocol::ChatCompletions
                        };
                    }
                }
            }
        }
    }

    /// 获取当前生效的代理地址（若未启用代理或地址为空则返回 None）
    pub fn effective_proxy_url(&self) -> Option<String> {
        if self.proxy_enabled {
            self.proxy_url
                .as_ref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(default_proxy_url)
        } else {
            None
        }
    }

    /// 解析指定模型的生效上下文上限（三级回落）：
    /// 1. provider_id:model
    /// 2. model
    /// 3. infer_model_context_limit
    /// 4. self.context_token_limit
    pub fn resolve_context_limit(&self, provider_id: Option<&str>, model: &str) -> usize {
        self.resolve_context_limit_explained(provider_id, model).value
    }

    /// 与 `resolve_context_limit` 同源，但同时返回「值从哪一层回落而来」。
    ///
    /// 动机：全局 `contextTokenLimit`（默认 28000）与 `modelContextLimits`（如 800000）
    /// 差距悬殊，历史上排障时极易误判成「上下文被截断」。本函数让设置页能够如实展示
    /// 「生效值 + 来源层级」，从信息源头消除误导。
    pub fn resolve_context_limit_explained(
        &self,
        provider_id: Option<&str>,
        model: &str,
    ) -> ContextLimitResolution {
        if let Some(pid) = provider_id {
            let key = format!("{}:{}", pid, model);
            if let Some(&lim) = self.model_context_limits.get(&key) {
                return ContextLimitResolution { value: lim, source: ContextLimitSource::ProviderModel };
            }
        }
        if let Some(&lim) = self.model_context_limits.get(model) {
            return ContextLimitResolution { value: lim, source: ContextLimitSource::Model };
        }
        let inferred = infer_model_context_limit(model);
        if inferred != 64_000 {
            return ContextLimitResolution { value: inferred, source: ContextLimitSource::Inferred };
        }
        ContextLimitResolution { value: self.context_token_limit, source: ContextLimitSource::GlobalDefault }
    }

    /// 获取指定模型的能力列表（优先用户显式配置，缺省时启发式推断）
    pub fn resolve_model_capabilities(&self, provider_id: Option<&str>, model: &str) -> Vec<String> {
        if let Some(pid) = provider_id {
            let key = format!("{}:{}", pid, model);
            if let Some(caps) = self.model_capabilities.get(&key) {
                return caps.clone();
            }
        }
        if let Some(caps) = self.model_capabilities.get(model) {
            return caps.clone();
        }
        infer_default_capabilities(model)
    }

    /// 检查指定模型是否具备某项能力（如 "chat", "image_gen", "vision"）
    pub fn has_capability(&self, provider_id: Option<&str>, model: &str, cap: &str) -> bool {
        if cap == "chat" {
            if let Some(pid) = provider_id {
                if let Some(p) = self.providers.iter().find(|x| x.id == pid) {
                    if !p.get_model_protocol(model).is_chat_capable() {
                        return false;
                    }
                }
            } else if let Some(p) = self.providers.iter().find(|x| x.models.iter().any(|m| m == model)) {
                if !p.get_model_protocol(model).is_chat_capable() {
                    return false;
                }
            }
        }
        let caps = self.resolve_model_capabilities(provider_id, model);
        caps.iter().any(|c| c == cap)
    }
}

/// 根据模型名称推断默认能力集合（未显式配置时的平滑初始推断）
pub fn infer_default_capabilities(model: &str) -> Vec<String> {
    let lower = model.to_lowercase();
    if lower.contains("embedding") || lower.contains("rerank") {
        return vec![];
    }
    let is_img = lower.contains("seedream")
        || lower.contains("seedance")
        || lower.contains("seed-edit")
        || lower.contains("cogview")
        || lower.contains("dall-e")
        || lower.contains("dalle")
        || lower.contains("flux")
        || lower.contains("sdxl")
        || lower.contains("stable-diffusion")
        || lower.contains("wanx")
        || lower.contains("kolors")
        || lower.contains("t2i")
        || lower.contains("imagen")
        || lower.contains("image-gen")
        || lower.contains("image_gen");
    if is_img {
        return vec!["image_gen".to_string()];
    }
    let is_decision = lower.contains("jev")
        || lower.contains("judge")
        || lower.contains("eval")
        || lower.contains("systemone");
    if is_decision {
        return vec!["decision".to_string()];
    }
    let is_vis = lower.contains("vl")
        || lower.contains("vision")
        || lower.contains("4v")
        || lower.contains("omni")
        || lower.contains("gpt-4o")
        || lower.contains("claude-3")
        || lower.contains("gemini");
    if is_vis {
        return vec!["chat".to_string(), "vision".to_string(), "decision".to_string()];
    }
    vec!["chat".to_string(), "decision".to_string()]
}

/// 预设角色的默认调度触发规则（主进程 System Prompt 注入使用）
pub fn default_dispatch_rule_for_role(role: &str) -> &'static str {
    match role {
        "image_gen" => "当用户提出画图、生成图片、插图、海报、Logo、图标、配图制作等视觉生成需求时，必须优先委派本协作者。",
        "frontend" => "当涉及 UI 界面设计、页面实现、组件重构、Vue/React 模板与 CSS 交互开发时，必须优先委派本协作者。",
        "backend" => "当涉及服务端业务逻辑、API 接口、数据库 CRUD、后台架构开发时，必须优先委派本协作者。",
        "pm" => "当涉及需求分析梳理、PRD 方案编写、功能边界与业务流程设计时，必须优先委派本协作者。",
        "pmo" => "当涉及任务拆解(WBS)、里程碑节点排期、进度与风险追踪时，必须优先委派本协作者。",
        "vision" => "当用户发送图片、截图、设计稿并要求视觉识别分析时，必须优先委派本协作者。",
        "testing" => "当需要编写自动化测试用例、单元测试、执行回归测试与缺陷验证时，必须优先委派本协作者。",
        "review" => "当需要对代码实现进行质量审查、重构优化与架构防劣化时，必须优先委派本协作者。",
        "fullstack" => "当涉及端到端打通前后端完整功能链路开发时，必须优先委派本协作者。",
        _ => "当用户任务属于本协作者专业领域范围时，必须优先委派本协作者处理。",
    }
}

/// 解析全局生效的 (生图厂商, 生图模型)：优先全局激活项，若无则在已配置厂商中寻找具备 image_gen 能力的模型
pub fn resolve_active_image_model(settings: &SettingsData) -> Option<(&ProviderCfg, &str)> {
    if let (Some(pid), Some(mid)) = (&settings.active_image_provider_id, &settings.active_image_model_id) {
        if let Some(p) = settings.providers.iter().find(|p| &p.id == pid && p.models.iter().any(|m| m == mid)) {
            return Some((p, mid.as_str()));
        }
    }
    // 回落：查找任意配置了 image_gen 能力的模型
    for p in &settings.providers {
        for m in &p.models {
            if settings.has_capability(Some(&p.id), m, "image_gen") {
                return Some((p, m.as_str()));
            }
        }
    }
    None
}

/// 解析全局生效的 (视觉厂商, 视觉模型)：优先全局激活项，若无则在已配置厂商中寻找具备 vision 能力的模型
pub fn resolve_active_vision_model(settings: &SettingsData) -> Option<(&ProviderCfg, &str)> {
    if let (Some(pid), Some(mid)) = (&settings.active_vision_provider_id, &settings.active_vision_model_id) {
        if let Some(p) = settings.providers.iter().find(|p| &p.id == pid && p.models.iter().any(|m| m == mid)) {
            return Some((p, mid.as_str()));
        }
    }
    // 回落：查找任意配置了 vision 能力的模型
    for p in &settings.providers {
        for m in &p.models {
            if settings.has_capability(Some(&p.id), m, "vision") {
                return Some((p, m.as_str()));
            }
        }
    }
    None
}

/// 决策执行路由配置：封装首选决策模型与兜底主对话模型
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DecisionRoute {
    pub primary_provider: ProviderCfg,
    pub primary_model: String,
    pub fallback: Option<(ProviderCfg, String)>,
}

/// 全局统一解析决策路由：
/// - 首选决策模型 (primary)：按 显式指定 > 会话决策模型 > 全局决策模型 > 会话主模型 > 全局主模型 严格解析
/// - 兜底模型 (fallback)：解析当前会话/全局主对话模型（且必须具备对话能力），若与 primary 相同则置为 None
pub fn resolve_decision_route(
    session: Option<&Session>,
    parent_session: Option<&Session>,
    settings: &SettingsData,
    requested_model: Option<&str>,
) -> Result<DecisionRoute, String> {
    // 1. 优先解析主对话模型（作为 fallback 候选）
    let main_pid = session.and_then(|s| s.provider_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.provider_id.as_deref()));
    let main_mid = session.and_then(|s| s.model_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.model_id.as_deref()));

    let main_model = if let (Some(pid), Some(mid)) = (main_pid, main_mid) {
        settings.providers.iter()
            .find(|p| &p.id == pid && p.models.iter().any(|m| m == mid))
            .map(|p| (p.clone(), mid.to_string()))
    } else {
        None
    }
    .or_else(|| {
        resolve_active_model(settings).map(|(p, m)| (p.clone(), m.to_string()))
    });

    // 2. 解析首选决策模型 (primary)
    let dec_pid = session.and_then(|s| s.decision_provider_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.decision_provider_id.as_deref()));
    let dec_mid = session.and_then(|s| s.decision_model_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.decision_model_id.as_deref()));

    let primary = if let Some(req_m) = requested_model.filter(|s| !s.trim().is_empty()) {
        settings.providers.iter()
            .find(|p| p.models.iter().any(|m| m == req_m))
            .map(|p| (p.clone(), req_m.to_string()))
            .or_else(|| main_model.as_ref().map(|(p, _)| (p.clone(), req_m.to_string())))
    } else if let (Some(pid), Some(mid)) = (dec_pid, dec_mid) {
        settings.providers.iter()
            .find(|p| &p.id == pid && p.models.iter().any(|m| m == mid))
            .map(|p| (p.clone(), mid.to_string()))
    } else if let (Some(pid), Some(mid)) = (&settings.active_decision_provider_id, &settings.active_decision_model_id) {
        settings.providers.iter()
            .find(|p| &p.id == pid && p.models.iter().any(|m| m == mid))
            .map(|p| (p.clone(), mid.to_string()))
    } else {
        main_model.clone()
    };

    let (primary_provider, primary_model) = primary
        .ok_or_else(|| "未找到可用的决策模型，请在设置中配置模型厂商与模型".to_string())?;

    // 3. 计算 fallback：若与 primary 相同，或者 fallback 不支持对话，则不提供 fallback
    let fallback = main_model.filter(|(p, m)| {
        !(p.id == primary_provider.id && m == &primary_model) && p.get_model_protocol(m).is_chat_capable()
    });

    Ok(DecisionRoute {
        primary_provider,
        primary_model,
        fallback,
    })
}


/// 解析全局默认能力模型中的主对话模型；未配置或失效时返回 None（不回退到列表首个模型）
pub fn resolve_active_model(settings: &SettingsData) -> Option<(&ProviderCfg, &str)> {
    let pid = settings.active_provider_id.as_deref()?;
    let provider = settings.providers.iter().find(|p| p.id == pid)?;
    let active = settings
        .active_model_id
        .as_deref()
        .or(settings.active_model.as_deref())?;
    let model = provider.models.iter().find(|x| x.as_str() == active)?;
    Some((provider, model.as_str()))
}

/// 统一解析当前会话实际生效的主对话模型（唯一真相源）：
/// 优先级：会话显式绑定 > 父会话继承 > 全局激活对话模型（且必须具备 chat 能力）；
/// 任何情况下均不会因包含图片附件而切换为视觉模型。
pub fn resolve_effective_chat_model(
    session: Option<&Session>,
    parent_session: Option<&Session>,
    settings: &SettingsData,
) -> Option<(ProviderCfg, String)> {
    let effective_provider_id = session
        .and_then(|s| s.provider_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.provider_id.as_deref()));
    let effective_model_id = session
        .and_then(|s| s.model_id.as_deref())
        .or_else(|| parent_session.and_then(|p| p.model_id.as_deref()));

    if let (Some(pid), Some(mid)) = (effective_provider_id, effective_model_id) {
        if let Some(p) = settings.providers.iter().find(|p| p.id == pid) {
            if p.models.iter().any(|m| m == mid) && settings.has_capability(Some(pid), mid, "chat") {
                return Some((p.clone(), mid.to_string()));
            }
            if let Some(chat_m) = p.models.iter().find(|m| settings.has_capability(Some(pid), m, "chat")) {
                return Some((p.clone(), chat_m.clone()));
            }
        }
    }

    resolve_active_model(settings).map(|(p, m)| (p.clone(), m.to_string()))
}

/// 根据图片二进制魔数检测真实的 `(mime_type, 扩展名)`；魔数优先级高于文件名扩展名与历史声明。
pub fn detect_image_mime_and_ext(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return Some(("image/png", "png"));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if bytes.starts_with(b"BM") {
        return Some(("image/bmp", "bmp"));
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return Some(("image/x-icon", "ico"));
    }
    let head_len = bytes.len().min(512);
    if let Ok(head) = std::str::from_utf8(&bytes[..head_len]) {
        let trimmed = head.trim_start_matches('\u{feff}').trim_start();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg")) {
            return Some(("image/svg+xml", "svg"));
        }
    }
    None
}

/// 解析图像最终 MIME 类型：优先使用字节魔数，未知格式时回退到传入扩展名或已声明 MIME。
pub fn resolve_image_mime(bytes: &[u8], fallback_ext_or_mime: Option<&str>) -> &'static str {
    if let Some((mime, _)) = detect_image_mime_and_ext(bytes) {
        return mime;
    }
    match fallback_ext_or_mime
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg" | "image/jpeg" | "image/jpg") => "image/jpeg",
        Some("webp" | "image/webp") => "image/webp",
        Some("gif" | "image/gif") => "image/gif",
        Some("bmp" | "image/bmp") => "image/bmp",
        Some("svg" | "image/svg+xml") => "image/svg+xml",
        Some("ico" | "image/x-icon") => "image/x-icon",
        _ => "image/png",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_limit_resolution_reports_source_layer() {
        // 场景复刻本次排障现场：全局默认 28000，但模型表里 deepseek-v4.1-flash 是 800000。
        // 旧实现只返回数字，导致「17 万 prompt 是否超限」被误判；新实现把来源一并暴露。
        let mut s = SettingsData::default();
        s.context_token_limit = 28_000;
        s.model_context_limits
            .insert("deepseek-v4.1-flash".to_string(), 800_000);

        let r = s.resolve_context_limit_explained(Some("6wiox4ktpjg"), "deepseek-v4.1-flash");
        assert_eq!(r.value, 800_000);
        assert_eq!(r.source, ContextLimitSource::Model);
        assert!(r.describe().contains("800000"));

        // 精确键优先于模型名键
        s.model_context_limits
            .insert("prov:deepseek-v4.1-flash".to_string(), 123_456);
        let r2 = s.resolve_context_limit_explained(Some("prov"), "deepseek-v4.1-flash");
        assert_eq!(r2.value, 123_456);
        assert_eq!(r2.source, ContextLimitSource::ProviderModel);

        // 无任何配置时回落到全局默认，且来源如实标注
        let r3 = s.resolve_context_limit_explained(None, "完全不认识的模型名-xyz");
        assert_eq!(r3.source, ContextLimitSource::GlobalDefault);
        assert_eq!(r3.value, s.context_token_limit);

        // 旧入口保持零行为变化
        assert_eq!(s.resolve_context_limit(Some("prov"), "deepseek-v4.1-flash"), 123_456);
    }

    #[test]
    fn context_limit_source_labels_are_non_empty() {
        for src in [
            ContextLimitSource::ProviderModel,
            ContextLimitSource::Model,
            ContextLimitSource::Inferred,
            ContextLimitSource::GlobalDefault,
        ] {
            assert!(!src.label().is_empty());
        }
    }

    fn provider(id: &str, name: &str, models: &[&str]) -> ProviderCfg {
        ProviderCfg {
            id: id.into(),
            name: name.into(),
            base_url: "https://example.com".into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            model: String::new(),
            api_key: String::new(),
            model_protocols: HashMap::new(),
        }
    }

    #[test]
    fn legacy_single_model_migrates_into_models() {
        let mut s = SettingsData::default();
        s.providers = vec![ProviderCfg {
            id: "p1".into(),
            name: "智谱".into(),
            base_url: "https://example.com".into(),
            models: vec![],
            model: "glm-4.6".into(),
            api_key: String::new(),
            model_protocols: HashMap::new(),
        }];
        s.migrate_legacy_model();
        assert_eq!(s.providers[0].models, vec!["glm-4.6".to_string()]);
        s.active_provider_id = Some("p1".into());
        s.active_model = Some("glm-4.6".into());
        let (p, m) = resolve_active_model(&s).unwrap();
        assert_eq!(p.id, "p1");
        assert_eq!(m, "glm-4.6");
    }

    #[test]
    fn resolves_active_provider_and_model() {
        let mut s = SettingsData::default();
        s.providers = vec![
            provider("a", "厂商A", &["model-a1", "model-a2"]),
            provider("b", "厂商B", &["model-b1"]),
        ];
        s.active_provider_id = Some("b".into());
        s.active_model = Some("model-b1".into());
        let (p, m) = resolve_active_model(&s).unwrap();
        assert_eq!(p.id, "b");
        assert_eq!(m, "model-b1");

        // active_model 不属于当前厂商时返回 None（不再自动回落到第一个模型）
        s.active_model = Some("model-a1".into());
        assert!(resolve_active_model(&s).is_none());

        // 激活厂商没有模型时返回 None
        s.providers = vec![
            provider("c", "空厂商", &[]),
            provider("b", "厂商B", &["model-b1"]),
        ];
        s.active_provider_id = Some("c".into());
        s.active_model = None;
        assert!(resolve_active_model(&s).is_none());
    }

    #[test]
    fn no_models_yields_none() {
        let mut s = SettingsData::default();
        s.providers = vec![provider("c", "空厂商", &[])];
        assert!(resolve_active_model(&s).is_none());
        s.providers = vec![];
        assert!(resolve_active_model(&s).is_none());
    }

    #[test]
    fn resolves_active_model_id_and_normalizes() {
        let json = r#"{
            "providers": [
                {"id": "p1", "name": "厂商1", "baseUrl": "https://example.com", "models": ["m1", "m2"], "model": "", "apiKey": ""}
            ],
            "activeProviderId": "p1",
            "activeModelId": "m2"
        }"#;
        let mut s: SettingsData = serde_json::from_str(json).unwrap();
        assert_eq!(s.active_model_id.as_deref(), Some("m2"));
        let (_p, m) = resolve_active_model(&s).unwrap();
        assert_eq!(m, "m2");

        s.normalize();
        assert_eq!(s.active_model.as_deref(), Some("m2"));
        assert_eq!(s.active_model_id.as_deref(), Some("m2"));

        let serialized = serde_json::to_string(&s).unwrap();
        assert!(serialized.contains(r#""activeModelId":"m2""#));
        assert!(serialized.contains(r#""activeModel":"m2""#));
    }

    #[test]
    fn resolves_model_context_limit_with_fallbacks() {
        let mut s = SettingsData::default();
        s.context_token_limit = 64_000;

        // 1. 智能推断测试 - 旗舰 1M 阵营
        assert_eq!(s.resolve_context_limit(None, "gpt-5.5"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "claude-opus-5"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "gemini-3.8-flash"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "deepseek-v4-flash"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "qwen3.8-flash"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "glm-5.3-flash"), 800_000);

        // 智能推断测试 - 经典/显式规格与其他模型
        assert_eq!(s.resolve_context_limit(None, "deepseek-chat"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "deepseek-64k"), 56_000);
        assert_eq!(s.resolve_context_limit(None, "deepseek-128k"), 110_000);
        assert_eq!(s.resolve_context_limit(None, "deepseek-v3-1m"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "gemini-1.5-pro"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "claude-3-5-sonnet"), 180_000);
        assert_eq!(s.resolve_context_limit(None, "gpt-4o"), 110_000);
        assert_eq!(s.resolve_context_limit(None, "o1-preview"), 180_000);
        assert_eq!(s.resolve_context_limit(None, "qwen-max"), 110_000);
        assert_eq!(s.resolve_context_limit(None, "qwen-long"), 800_000);
        assert_eq!(s.resolve_context_limit(None, "llama-3-8k"), 7_000);
        assert_eq!(s.resolve_context_limit(None, "unknown-model"), 64_000);

        // 2. 自定义覆盖测试（model 级别）
        s.model_context_limits.insert("unknown-model".into(), 45_000);
        assert_eq!(s.resolve_context_limit(None, "unknown-model"), 45_000);

        // 3. 自定义覆盖测试（providerId:model 优先于 model）
        s.model_context_limits.insert("deepseek-chat".into(), 60_000);
        assert_eq!(s.resolve_context_limit(None, "deepseek-chat"), 60_000);
        s.model_context_limits.insert("p1:deepseek-chat".into(), 62_000);
        assert_eq!(s.resolve_context_limit(Some("p1"), "deepseek-chat"), 62_000);
        assert_eq!(s.resolve_context_limit(Some("p2"), "deepseek-chat"), 60_000);
    }

    #[test]
    fn effective_chat_model_never_overridden_by_vision_settings() {
        let mut s = SettingsData::default();
        s.providers = vec![provider("p1", "CommandCode", &["deepseek-v4.1-flash", "glm-5.3-flash"])];
        s.active_provider_id = Some("p1".into());
        s.active_model_id = Some("deepseek-v4.1-flash".into());
        s.active_vision_provider_id = Some("p1".into());
        s.active_vision_model_id = Some("glm-5.3-flash".into());
        s.model_capabilities.insert("p1:deepseek-v4.1-flash".into(), vec!["chat".into(), "vision".into()]);
        s.model_capabilities.insert("p1:glm-5.3-flash".into(), vec!["chat".into(), "vision".into()]);

        let mut sess = Session {
            id: "s1".into(),
            title: "t".into(),
            workspace_path: "".into(),
            access_mode: None,
            project_id: None,
            status: "active".into(),
            last_message_at: None,
            created_at: "".into(),
            updated_at: "".into(),
            is_temp: false,
            temp_code: None,
            temp_root: None,
            source_workspace: None,
            merged_seq: None,
            merged_pending: false,
            total_tokens: None,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            cache_hit_rate: None,
            parent_session_id: None,
            session_type: "main".into(),
            subagent_role: None,
            subagent_task: None,
            context_token_limit: None,
            last_reported_msg_id: None,
            auto_report: None,
            trigger_tool_event_id: None,
            provider_id: Some("p1".into()),
            model_id: Some("deepseek-v4.1-flash".into()),
            dispatch_rule: None,
            image_provider_id: None,
            image_model_id: None,
            vision_provider_id: Some("p1".into()),
            vision_model_id: Some("glm-5.3-flash".into()),
            decision_provider_id: None,
            decision_model_id: None,
            forked_from_session_id: None,
            forked_from_message_id: None,
            reasoning_effort: None,
            max_steps: None,
            last_run_status: None,
            msg_count: 0,
            tool_event_count: 0,
            last_preview: None,
            storage_state: "hot".into(),
            bundle_bytes: 0,
            schema_version: 0,
            logical_deleted_at: None,
            unread_kind: None,
            subagent_status_code: None,
            subagent_status_label: None,
            subagent_delivered: None,
        };

        let (_, m) = resolve_effective_chat_model(Some(&sess), None, &s).unwrap();
        assert_eq!(m, "deepseek-v4.1-flash");

        // 即使会话角色是 vision 且未单独绑定主模型，也继承父会话/全局对话模型，不被视觉模型劫持
        let mut sub = sess.clone();
        sub.id = "sub1".into();
        sub.session_type = "collaborator".into();
        sub.subagent_role = Some("vision".into());
        sub.provider_id = None;
        sub.model_id = None;
        sess.model_id = Some("deepseek-v4.1-flash".into());
        let (_, m_sub) = resolve_effective_chat_model(Some(&sub), Some(&sess), &s).unwrap();
        assert_eq!(m_sub, "deepseek-v4.1-flash");
    }

    #[test]
    fn image_magic_detection_overrides_wrong_extension_or_mime() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        assert_eq!(detect_image_mime_and_ext(&jpeg), Some(("image/jpeg", "jpg")));
        assert_eq!(resolve_image_mime(&jpeg, Some("image/png")), "image/jpeg");
        assert_eq!(resolve_image_mime(&jpeg, Some("png")), "image/jpeg");

        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(detect_image_mime_and_ext(&png), Some(("image/png", "png")));
        assert_eq!(resolve_image_mime(&png, Some("image/jpeg")), "image/png");

        let webp = b"RIFF\x12\x00\x00\x00WEBP";
        assert_eq!(detect_image_mime_and_ext(webp), Some(("image/webp", "webp")));

        let gif = b"GIF89a\x01\x00";
        assert_eq!(detect_image_mime_and_ext(gif), Some(("image/gif", "gif")));

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        assert_eq!(detect_image_mime_and_ext(svg), Some(("image/svg+xml", "svg")));

        let unknown = b"not-an-image";
        assert_eq!(detect_image_mime_and_ext(unknown), None);
        assert_eq!(resolve_image_mime(unknown, Some("image/webp")), "image/webp");
        assert_eq!(resolve_image_mime(unknown, None), "image/png");
    }
}

/// 审批规则：仅对所属对话生效（会话级；不跨对话共享，也不存在全局规则）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRule {
    pub id: String,
    /// 所属对话 id：规则仅在该对话内参与判定，随对话删除一并清理
    pub session_id: String,
    pub kind: String, // "command_prefix" | "path_write" | "tool"
    pub pattern: String,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    /// 项目绑定的目录（工作区即项目）；早期手动创建的项目可能为空
    #[serde(default)]
    pub path: Option<String>,
    pub pinned: bool,
    pub created_at: String,
    #[serde(default)]
    pub last_activity_at: Option<String>,
    /// 项目约束（Markdown：规范 / 注意事项等）；空 = 未设置。
    /// 该项目下每个新对话都会把此内容注入 system prompt
    #[serde(default)]
    pub constraints: String,
    /// 交付前自检 SOP 命令（如 cargo check, npm test 等）
    #[serde(default)]
    pub sop_verify_cmd: Option<String>,
    /// 是否开启交付前自检
    #[serde(default = "default_true")]
    pub sop_enabled: bool,
    /// 计划与执行模式："standard" | "always_plan" | "always_proceed"
    #[serde(default = "default_plan_mode")]
    pub plan_mode: String,
}

fn default_true() -> bool {
    true
}

fn default_plan_mode() -> String {
    "standard".to_string()
}

/// 关联项目：当前项目对另一目录的引用 + 说明（Markdown）。
/// 只存目录不存对方 project_id：对方项目被移除后目录关系仍成立，
/// 注入时按路径只读解析对方项目的自身约束
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLink {
    pub id: String,
    pub project_id: String,
    pub path: String,
    pub description: String,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub title: String,
    pub workspace_path: String,
    #[serde(default)]
    pub access_mode: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub status: String, // active | archived
    #[serde(default)]
    pub last_message_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// 临时空间对话：工作区为项目/关联项目的临时副本，合并前原目录不受影响
    #[serde(default)]
    pub is_temp: bool,
    #[serde(default)]
    pub temp_code: Option<String>,
    #[serde(default)]
    pub temp_root: Option<String>,
    /// 临时空间来源：主项目原始目录
    #[serde(default)]
    pub source_workspace: Option<String>,
    /// 最近一次合并时的消息序号边界：该序号（含）之前的消息永久不可编辑重发
    #[serde(default)]
    pub merged_seq: Option<i64>,
    /// 已合并且临时空间尚未清空：期间禁止继续发送消息（清空后解除）
    #[serde(default)]
    pub merged_pending: bool,
    /// 统计：该会话消耗的累积总 Token
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub cache_hit_rate: Option<f64>,
    /// 父会话 ID（子 Agent 会话非空）
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// 会话类型：main | subagent
    #[serde(default = "default_session_type")]
    pub session_type: String,
    /// 子 Agent 角色标签
    #[serde(default)]
    pub subagent_role: Option<String>,
    /// 子 Agent 初始任务要求
    #[serde(default)]
    pub subagent_task: Option<String>,
    /// 会话专属上下文 Token 上限（覆盖全局及模型推荐值）
    #[serde(default)]
    pub context_token_limit: Option<usize>,
    /// 增量汇报水位线游标：上次已汇报的消息 ID（仅协作者使用）
    #[serde(default)]
    pub last_reported_msg_id: Option<String>,
    /// 是否在任务执行完成后自动汇报主进程（默认 true）
    #[serde(default = "default_auto_report")]
    pub auto_report: Option<bool>,
    /// 触发派生该子进程/子 Agent 的工具事件 ID
    #[serde(default)]
    pub trigger_tool_event_id: Option<String>,
    /// 会话专属模型厂商 ID（为空则跟随全局）
    #[serde(default)]
    pub provider_id: Option<String>,
    /// 会话专属模型标识（为空则跟随全局）
    #[serde(default)]
    pub model_id: Option<String>,
    /// 注入主进程的调度触发规则（由用户在创建/编辑协作者时配置）
    #[serde(default)]
    pub dispatch_rule: Option<String>,
    /// 会话专属生图模型厂商 ID（为空则跟随全局）
    #[serde(default)]
    pub image_provider_id: Option<String>,
    /// 会话专属生图模型标识（为空则跟随全局）
    #[serde(default)]
    pub image_model_id: Option<String>,
    /// 会话专属视觉感知模型厂商 ID（为空则跟随全局）
    #[serde(default)]
    pub vision_provider_id: Option<String>,
    /// 会话专属视觉感知模型标识（为空则跟随全局）
    #[serde(default)]
    pub vision_model_id: Option<String>,
    /// 会话专属判断决策模型厂商 ID（为空则跟随全局）
    #[serde(default)]
    pub decision_provider_id: Option<String>,
    /// 会话专属判断决策模型标识（为空则跟随全局）
    #[serde(default)]
    pub decision_model_id: Option<String>,
    /// 分支来源会话 ID（若从某个会话节点分叉出来）
    #[serde(default)]
    pub forked_from_session_id: Option<String>,
    /// 分支来源消息 ID
    #[serde(default)]
    pub forked_from_message_id: Option<String>,
    /// 会话专属思考程度（low / medium / high / None 即默认不传）
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 最近一次 Run 的执行终态（'done' | 'failed' | 'interrupted' | 'cancelled' | 'running'）
    #[serde(default)]
    pub last_run_status: Option<String>,
    /// 未读标记三态：None = 无未读；Some("completed") = 正常完成待查看（蓝点）；
    /// Some("aborted") = 中断待查看（黄点）。仅顶层会话（parent_session_id 为空）才可能有值，
    /// 子会话结束后折算到父会话，避免侧栏被大量子任务刷成未读。
    #[serde(default)]
    pub unread_kind: Option<String>,

    // ---- 子 Agent 状态单一事实源（统一审批/终止归因，读取时计算，不落库）----
    // 由 `enrich_session_subagent_status` 在 IPC 出口填充；DB 读写不感知这三个字段。
    // 前端必须直接消费它们，禁止再用 status 自行做 if-else 推导（历史 bug：else 兜底把 cancelled 显示成「已完成」）。
    /// 机器判定码：pending_approval | running | max_steps_reached | cancelled | failed | completed | interrupted
    #[serde(default)]
    pub subagent_status_code: Option<String>,
    /// 已本地化的展示文案（与 wait_subagents / get_subagent_status 完全同源）
    #[serde(default)]
    pub subagent_status_label: Option<String>,
    /// 是否计入「成功交付」——前端渲染成功态的唯一依据
    #[serde(default)]
    pub subagent_delivered: Option<bool>,
    /// 会话专属单次运行最大步数上限（为空则跟随全局默认）
    #[serde(default)]
    pub max_steps: Option<u32>,
    /// 三库分离·分库元数据：消息数（写消息路径增量维护，首屏列表直接读取，替代 COUNT(*)）
    #[serde(default)]
    pub msg_count: i64,
    #[serde(default)]
    pub tool_event_count: i64,
    /// 最近一条消息前 200 字符预览（列表展示直读该列，避免回查 session.db）
    #[serde(default)]
    pub last_preview: Option<String>,
    /// 存储状态：hot（活跃）| archived（已归档）| migrated（已迁移）
    #[serde(default = "default_storage_state")]
    pub storage_state: String,
    /// 会话专属库（session.db + wal）占用字节
    #[serde(default)]
    pub bundle_bytes: i64,
    /// 会话库 schema 版本（升级用）
    #[serde(default)]
    pub schema_version: i64,
    /// 逻辑删除时间（物理清理由后台任务执行）
    #[serde(default)]
    pub logical_deleted_at: Option<String>,
}

fn default_storage_state() -> String {
    "hot".into()
}

fn default_auto_report() -> Option<bool> {
    Some(true)
}

fn default_session_type() -> String {
    "main".into()
}

impl Default for Session {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            workspace_path: String::new(),
            access_mode: Some("confirm".into()),
            project_id: None,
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
            auto_report: Some(true),
            trigger_tool_event_id: None,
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
        }
    }
}

/// 临时空间中被拷贝的单个项目条目（主项目 key="main"，关联项目 key="link:<id>"）
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TempProjectEntry {
    pub key: String,
    pub name: String,
    pub source: String,
    pub temp: String,
    #[serde(default)]
    pub description: String,
    /// 拷贝后基线提交的 commit sha（变更检测与合并的对照基准）
    #[serde(default)]
    pub baseline: Option<String>,
}

/// 临时空间清单：会话与 `数据目录\temp-project\<code>` 的映射快照（存 session_kv）
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TempManifest {
    pub code: String,
    pub root: String,
    pub projects: Vec<TempProjectEntry>,
}

/// alloc_temp_code 返回给草稿的临时空间计划（首发落库时原样回传）
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TempAlloc {
    pub code: String,
    pub root: String,
    pub main_temp: String,
    pub source_workspace: String,
    pub projects: Vec<TempProjectEntry>,
}

/// get_temp_info：驱动临时对话按钮禁用态与消息编辑边界的运行时状态
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TempInfo {
    pub is_temp: bool,
    /// 临时空间目录当前是否存在
    pub exists: bool,
    pub has_changes: bool,
    pub changed_count: usize,
    pub merged: bool,
    pub merged_pending: bool,
    pub merged_seq: Option<i64>,
    pub temp_root: Option<String>,
    pub source_workspace: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MergeProjectSummary {
    pub name: String,
    pub source: String,
    /// 直接复制写回的文件数
    pub applied: usize,
    /// 经 AI 智能合并写回的文件数
    pub ai_merged: usize,
    /// 未能自动处理（需人工介入）的条目："路径: 原因"
    pub skipped: Vec<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MergeSummary {
    pub projects: Vec<MergeProjectSummary>,
    pub total_applied: usize,
    pub total_ai_merged: usize,
    pub total_skipped: usize,
}

// ---------- 变更列表 / 文件 diff（临时空间变更弹窗） ----------

/// 变更文件条目（左侧列表）
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TempChangeFile {
    /// 相对项目根的路径（正斜杠，来自 git 输出）
    pub path: String,
    pub name: String,
    /// added | modified | deleted
    pub change: String,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub too_large: bool,
}

/// 按项目分组的变更（左侧列表的分组头）
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TempChangeProject {
    pub key: String,
    pub name: String,
    pub source: String,
    pub temp: String,
    pub files: Vec<TempChangeFile>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TempChanges {
    pub total_files: usize,
    pub projects: Vec<TempChangeProject>,
}

/// diff 行：tag = same | del | add；old_no / new_no 为 1 起始行号（该侧无对应行时为 None）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    pub tag: String,
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    pub text: String,
}

/// diff 分块（±3 行上下文），同一份数据可渲染统一视图与并排对比
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<DiffLine>,
}

/// 单文件 diff（弹窗右侧）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TempFileDiff {
    pub project_key: String,
    pub project_name: String,
    pub path: String,
    pub name: String,
    pub change: String,
    pub binary: bool,
    pub too_large: bool,
    pub added: usize,
    pub removed: usize,
    /// diff 行数超限时截断
    pub truncated: bool,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolEvent {
    pub id: String,
    pub message_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub result_text: Option<String>,
    pub status: String, // pending_approval | running | success | failed | denied | timeout
    #[serde(default)]
    pub approval_scope: Option<String>, // mode | session | once | none
    pub created_at: String,
    /// 该工具调用派生创建的子进程/子 Agent 真实会话 ID
    #[serde(default)]
    pub subprocess_id: Option<String>,
    /// 工具快照软撤回时间（若该工具事件产生的快照已被撤回则非空）
    #[serde(default)]
    pub reverted_at: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub path: String,
    #[serde(default)]
    pub is_image: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub session_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    pub seq: i64,
    pub role: String, // user | assistant | tool | system
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<serde_json::Value>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub queued: bool,
    #[serde(default)]
    pub usage: Option<serde_json::Value>,
    pub created_at: String,
    #[serde(default)]
    pub tool_events: Vec<ToolEvent>,
    /// 本步单次推理耗时（毫秒）
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// 本次对话完整耗时（从发送消息到该计划执行完毕，毫秒）
    #[serde(default)]
    pub turn_duration_ms: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub is_estimated: Option<bool>,
    /// 消息携带的附件列表（图片或文件）
    #[serde(default)]
    pub attachments: Option<Vec<Attachment>>,
    /// 软撤回时间戳（若非空表示本消息已被软撤回，排除在上下文组装之外）
    #[serde(default)]
    pub reverted_at: Option<String>,
    /// 尾部运行时环境附注（任务计划、最新记忆、中断标记，注入在用户消息末尾，终生不可变以保护前缀缓存）
    #[serde(default)]
    pub runtime_anchor: Option<String>,
}

/// 代码文件影子快照条目（与 tool_event_id / message_id 关联）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolFileSnapshot {
    pub id: String,
    pub session_id: String,
    pub message_id: String,
    pub tool_event_id: String,
    pub file_path: String,
    pub before_hash: Option<String>,
    pub after_hash: String,
    #[serde(default)]
    pub is_new_file: bool,
    #[serde(default)]
    pub reverted_at: Option<String>,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RevertResult {
    pub success: bool,
    pub reverted_files: Vec<String>,
    pub has_conflict: bool,
    pub conflicted_files: Vec<String>,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ReapplyResult {
    pub success: bool,
    pub reapplied_files: Vec<String>,
    pub has_conflict: bool,
    pub conflicted_files: Vec<String>,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFileDiff {
    pub file_path: String,
    pub is_new_file: bool,
    pub added: usize,
    pub removed: usize,
    pub diff_text: String,
    pub before_content: Option<String>,
    pub after_content: String,
    #[serde(default)]
    pub tool_event_id: Option<String>,
    #[serde(default)]
    pub snapshot_id: Option<String>,
    #[serde(default)]
    pub reverted_at: Option<String>,
    #[serde(default = "default_one")]
    pub modify_count: usize,
    #[serde(default)]
    pub tool_event_ids: Vec<String>,
}

fn default_one() -> usize {
    1
}


#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RunTokenMetrics {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct StepExtensionData {
    pub current_steps: usize,
    pub max_steps: usize,
    #[serde(default)]
    pub session_role: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub event_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub params: serde_json::Value,
    pub risk: String,    // write | execute | path | step_extension
    pub preview: String, // 命令文本或 diff 预览
    pub force_once: bool,
    #[serde(default)]
    pub risk_source: Option<String>,
    #[serde(default)]
    pub jev_reason: Option<String>,
    #[serde(default)]
    pub kind: Option<String>, // tool | step_extension
    #[serde(default)]
    pub step_data: Option<StepExtensionData>,

    // ---- v1.0 新增：归属与时限（统一审批侧栏治理） ----
    /// 归属根会话 ID（= parent_session_id ?? 自身 id），侧栏过滤的唯一依据
    #[serde(default)]
    pub owner_session_id: String,
    /// 归属会话标题（侧栏展示"来自哪个子任务/协作者"）
    #[serde(default)]
    pub owner_session_title: String,
    /// 触发方角色标签（子会话有值，主会话自身为 None）
    #[serde(default)]
    pub owner_session_role: Option<String>,
    /// 服务端权威截止时刻（epoch 毫秒）；0 表示无倒计时（纯人工等待）
    #[serde(default)]
    pub deadline_ms: u64,
}

/// 意图对齐单轮历史记录
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntentAlignmentRound {
    pub attempt: usize,
    pub understanding: String,
    pub plan: String,
    pub score: f32,
    pub score_percent: u32,
    pub critique: String,
    pub passed: bool,
    #[serde(default)]
    pub decision_type: Option<String>,
    #[serde(default)]
    pub verdict: Option<bool>,
    #[serde(default)]
    pub selected_choice: Option<String>,
}

/// 日常对话意图对齐评估事件（全生命周期流式透明呈现）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntentAlignmentEvent {
    pub session_id: String,
    pub run_id: String,
    pub user_message: String,
    /// 状态："analyzing" | "evaluating" | "retrying" | "passed" | "requires_intervention" | "skipped"
    pub status: String,
    pub current_attempt: usize,
    pub max_retries: usize,
    #[serde(default)]
    pub understanding: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub score: f32,
    #[serde(default)]
    pub score_percent: u32,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub attempt: usize,
    #[serde(default)]
    pub passed: bool,
    #[serde(default)]
    pub history: Vec<IntentAlignmentRound>,
    #[serde(default)]
    pub intervention_id: Option<String>,
    #[serde(default)]
    pub decision_type: Option<String>,
    #[serde(default)]
    pub verdict: Option<bool>,
    #[serde(default)]
    pub selected_choice: Option<String>,
}

/// 意图对齐未达标人工干预请求
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntentInterventionRequest {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub user_message: String,
    pub understanding: String,
    pub plan: String,
    pub score: f32,
    pub critique: String,
    pub retry_count: usize,
    /// 候选多轮方案（例如第 1 轮方案与第 2 轮方案），用于人工对比与选择采纳
    #[serde(default)]
    pub rounds: Vec<IntentAlignmentRound>,
    /// 第 1 轮方案（快捷引用）
    #[serde(default)]
    pub plan1: Option<String>,
    /// 第 2 轮方案（快捷引用）
    #[serde(default)]
    pub plan2: Option<String>,
}

/// 意图对齐人工干预决策（adopt_plan_1 / adopt_plan_2 / hint / skip）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntentInterventionDecision {
    /// "adopt_plan_1" | "adopt_plan_2" | "hint" | "skip"
    pub action: String,
    pub hint: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SendResult {
    pub session_id: String,
    pub message_id: String,
    pub queued: bool,
    /// 会话实体（草稿首发落库时为新会话）：前端在切换会话前先入列，
    /// 避免「currentId 已切换、会话事件未到达」期间界面按草稿渲染造成闪现
    pub session: Option<Session>,
}

/// 粗略 token 估算：CJK 按字计、其余按 4 字符 1 token
pub fn estimate_tokens(s: &str) -> usize {
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in s.chars() {
        if ch.is_ascii() {
            other += 1;
        } else {
            cjk += 1;
        }
    }
    (cjk as f64 * 0.7) as usize + other / 4
}

/// 估算 JSON 结构体（例如 tool_calls、参数或 schema）的 token 开销
pub fn estimate_value_tokens(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Null => 1,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(_) => 1,
        serde_json::Value::String(s) => estimate_tokens(s),
        serde_json::Value::Array(arr) => {
            arr.iter().map(estimate_value_tokens).sum::<usize>() + 2
        }
        serde_json::Value::Object(obj) => {
            obj.iter()
                .map(|(k, val)| estimate_tokens(k) + estimate_value_tokens(val) + 2)
                .sum::<usize>() + 2
        }
    }
}

/// 归一化解析大模型实际返回的 Token 使用量与缓存命中详情
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ParsedTokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub is_estimated: bool,
}

pub fn parse_llm_usage(
    raw: Option<&serde_json::Value>,
    est_in: usize,
    est_out: usize,
) -> ParsedTokenUsage {
    let Some(u) = raw else {
        return ParsedTokenUsage {
            prompt_tokens: est_in as u64,
            completion_tokens: est_out as u64,
            total_tokens: (est_in + est_out) as u64,
            cached_tokens: 0,
            reasoning_tokens: None,
            is_estimated: true,
        };
    };

    // 1. 输入 Prompt 兼容提取 (OpenAI: prompt_tokens, Anthropic: input_tokens, Gemini: promptTokenCount)
    let p = u
        .get("prompt_tokens")
        .or_else(|| u.get("promptTokens"))
        .or_else(|| u.get("input_tokens"))
        .or_else(|| u.get("promptTokenCount"))
        .and_then(|v| v.as_u64());

    // 2. 缓存 Token 提取 (兼容 DeepSeek, OpenAI, Claude 原生与各种中转/代理)
    let cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens").or_else(|| d.get("cache_read_input_tokens")))
        .or_else(|| u.get("prompt_cache_hit_tokens"))
        .or_else(|| u.get("cache_read_input_tokens"))
        .or_else(|| u.get("cachedContentTokenCount"))
        .or_else(|| u.get("cached_tokens"))
        .or_else(|| u.get("cachedTokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    // 3. 输出 Completion 提取
    let c = u
        .get("completion_tokens")
        .or_else(|| u.get("completionTokens"))
        .or_else(|| u.get("output_tokens"))
        .or_else(|| u.get("candidatesTokenCount"))
        .and_then(|v| v.as_u64());

    // 4. 推理 Token 提取 (DeepSeek R1 / OpenAI o1 / o3)
    let reasoning = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .or_else(|| u.get("reasoning_tokens"))
        .and_then(|v| v.as_u64());

    let is_estimated = p.is_none() && c.is_none();
    let raw_prompt = p.unwrap_or(est_in as u64);
    let prompt_tokens = if raw_prompt < cached {
        // Anthropic 原生格式中 input_tokens 可能不包含 cache_read_input_tokens
        raw_prompt + cached
    } else {
        raw_prompt
    };

    let completion_tokens = c.unwrap_or(est_out as u64);
    let total_tokens = u
        .get("total_tokens")
        .or_else(|| u.get("totalTokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(prompt_tokens + completion_tokens);

    ParsedTokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cached_tokens: cached.min(prompt_tokens),
        reasoning_tokens: reasoning,
        is_estimated,
    }
}

fn default_compaction_timeout() -> u64 {
    30
}

/// 上下文自动压缩挂起请求（推送给前端展示可视化卡片并等待用户确认/补充）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CompactionRequest {
    pub event_id: String,
    pub session_id: String,
    pub start_seq: i64,
    pub end_seq: i64,
    pub start_preview: String,
    pub end_preview: String,
    pub message_count: usize,
    pub tokens_before: usize,
    pub summary: String,
    #[serde(default = "default_compaction_timeout")]
    pub timeout_seconds: u64,

    // ---- v1.0 新增：归属与时限（统一审批侧栏治理） ----
    /// 归属根会话 ID（= parent_session_id ?? 自身 id），侧栏过滤的唯一依据
    #[serde(default)]
    pub owner_session_id: String,
    /// 归属会话标题（侧栏展示"来自哪个子任务/协作者"）
    #[serde(default)]
    pub owner_session_title: String,
    /// 触发方角色标签（子会话有值，主会话自身为 None）
    #[serde(default)]
    pub owner_session_role: Option<String>,
    /// 服务端权威截止时刻（epoch 毫秒）；0 表示无倒计时（已转手动模式或无需等待）
    #[serde(default)]
    pub deadline_ms: u64,
}

/// 用户对压缩请求的确认决定（包含用户可能补充或编辑后的 Markdown 内容）
#[derive(Clone, Debug)]
pub struct CompactionDecision {
    pub approved: bool,
    pub final_summary: String,
}

/// 侧栏待办条目（统一审批侧栏的权威数据源）。
///
/// 由 `commands::list_sidebar_pending` 从后端内存 map 遍历产出，
/// 天然不产生幽灵条目：审批被处理即从 map 移除，列表随之消失。
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SidebarPendingItem {
    /// 工具审批 / 最大步数扩展审批
    #[serde(rename = "approval")]
    Approval {
        #[serde(flatten)]
        req: ApprovalRequest,
        /// true = 已自动通过（如步数 30s 超时自动追加），条目常驻等待用户确认
        settled: bool,
        /// settled 时的附加说明（如"已自动追加 50 步并继续运行"）
        settled_note: Option<String>,
    },
    /// 上下文自动压缩确认
    #[serde(rename = "compaction")]
    Compaction {
        #[serde(flatten)]
        req: CompactionRequest,
        /// true = 已自动应用，条目常驻等待用户确认
        settled: bool,
    },
}

/// 归属根会话解析结果：`(owner_session_id, owner_session_title, owner_session_role)`
///
/// 规则：`owner = parent_session_id ?? 自身 id`——无论多深派生一律归到根会话。
/// 当前架构已禁止递归派生（`tools/subagent.rs` 有前置校验），深度恒为 1。
pub fn resolve_owner(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> (String, String, Option<String>) {
    match crate::store::get_session(conn, session_id) {
        Ok(Some(s)) => {
            let owner_id = s
                .parent_session_id
                .clone()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| s.id.clone());
            let is_child = owner_id != s.id;
            if is_child {
                // 子会话：查父会话标题，角色取自身 subagent_role
                let title = crate::store::get_session(conn, &owner_id)
                    .ok()
                    .flatten()
                    .map(|p| p.title)
                    .unwrap_or_else(|| s.title.clone());
                (owner_id, title, s.subagent_role.clone())
            } else {
                // 主会话自身：owner 即自己，无角色
                (owner_id, s.title.clone(), None)
            }
        }
        _ => (session_id.to_string(), String::new(), None),
    }
}

/// 会话上下文压缩记录（持久化实体）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompaction {
    pub id: String,
    pub session_id: String,
    pub start_seq: i64,
    pub end_seq: i64,
    pub summary_markdown: String,
    pub tokens_before: usize,
    pub created_at: String,
}

/// 上下文硬截断提醒（推送给前端展示提醒卡片，待用户手动关闭）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TruncationNotice {
    pub id: String,
    pub session_id: String,
    pub dropped_turns: usize,
    pub dropped_messages: usize,
    pub dropped_tokens: usize,
    pub token_limit: usize,
    pub est_tokens_before: usize,
    pub est_tokens_after: usize,
    pub first_preview: String,
    pub created_at: String,
}

/// 交互轮次消息分页
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MessagesPage {
    pub messages: Vec<Message>,
    pub has_more: bool,
}

/// 工具结果上限
pub const TOOL_RESULT_LIMIT: usize = 64 * 1024;

pub fn truncate_result(s: &str) -> String {
    // 字节级护栏唯一合法实现：由 crate::text::clip_head_bytes 校准字符边界。
    let (head, folded) = crate::text::clip_head_bytes(s, TOOL_RESULT_LIMIT);
    if folded {
        format!("{head}\n\n[结果过长，已截断至 64KB]")
    } else {
        head.to_string()
    }
}

/// 运行中的会话（全局查询结果项）：界面刷新后恢复运行状态用
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RunningSession {
    pub session_id: String,
    pub run_id: String,
}

/// Agent 成长条目（经验反思与沉淀）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct GrowthItem {
    pub id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub session_title: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    pub trigger_type: String, // user_rejection | self_healed | user_taught | manual
    pub trigger_context: String,
    pub reflection_thought: String,
    pub category: String, // command_rule | code_style | build_test | pitfall | workflow
    pub title: String,
    pub rule_content: String,
    pub status: String, // proposed | accepted | rejected | disabled
    #[serde(default)]
    pub applied_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// 工作区技能条目（.harness/skills/<name>/）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SkillItem {
    pub name: String,
    pub description: String,
    pub script_type: String, // bat | ps1 | sh | py | js
    pub path: String,
    pub content: String,
    pub updated_at: String,
}

/// 项目 SOP 交付自检配置
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSopInfo {
    pub project_id: String,
    pub project_name: String,
    pub sop_verify_cmd: String,
    pub sop_enabled: bool,
    pub detected_stack: String,
    pub detected_default_cmd: String,
}

// ---------- Token 统计数据结构 ----------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenStatsSummary {
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub total_cached_tokens: u64,
    #[serde(default)]
    pub overall_cache_hit_rate: f64,
    pub today_prompt_tokens: u64,
    pub today_completion_tokens: u64,
    pub today_tokens: u64,
    #[serde(default)]
    pub today_cached_tokens: u64,
    #[serde(default)]
    pub today_cache_hit_rate: f64,
    pub total_sessions: u64,
    pub total_messages: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTokenStats {
    pub project_id: Option<String>,
    pub project_name: String,
    pub project_path: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_hit_rate: f64,
    pub session_count: u64,
    pub message_count: u64,
    pub last_used_at: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct DailyTokenStats {
    pub date: String, // YYYY-MM-DD
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_hit_rate: f64,
    pub message_count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionTokenStats {
    pub session_id: String,
    pub title: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_hit_rate: f64,
    pub message_count: u64,
    pub last_message_at: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenStatsReport {
    pub summary: TokenStatsSummary,
    pub by_project: Vec<ProjectTokenStats>,
    pub by_time: Vec<DailyTokenStats>,
    pub by_session: Vec<SessionTokenStats>,
}

// ==================== 长任务（Long-Running Task）模型 ====================

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LongTaskStatus {
    Planning,
    Running,
    Paused,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

impl LongTaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            LongTaskStatus::Planning => "planning",
            LongTaskStatus::Running => "running",
            LongTaskStatus::Paused => "paused",
            LongTaskStatus::WaitingApproval => "waiting_approval",
            LongTaskStatus::Completed => "completed",
            LongTaskStatus::Failed => "failed",
            LongTaskStatus::Cancelled => "cancelled",
        }
    }

    #[allow(dead_code)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "planning" => LongTaskStatus::Planning,
            "running" => LongTaskStatus::Running,
            "paused" => LongTaskStatus::Paused,
            "waiting_approval" => LongTaskStatus::WaitingApproval,
            "completed" => LongTaskStatus::Completed,
            "failed" => LongTaskStatus::Failed,
            "cancelled" => LongTaskStatus::Cancelled,
            _ => LongTaskStatus::Running,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskSubItem {
    pub id: String,
    pub index: usize,
    pub title: String,
    pub description: Option<String>,
    pub status: String, // "pending" | "in_progress" | "verifying" | "completed" | "failed" | "skipped"
    pub summary: Option<String>,
    pub error: Option<String>,
    pub verify_command: Option<String>,
    pub verify_output: Option<String>,
    #[serde(default)]
    pub wave: usize,
    #[serde(default)]
    pub scope_path: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct LongTask {
    pub id: String,
    pub session_id: String,
    pub workspace_path: String,
    pub goal: String,
    pub status: String, // "planning" | "running" | "paused" | "waiting_approval" | "completed" | "failed" | "cancelled"
    pub current_subtask_index: usize,
    pub subtasks: Vec<TaskSubItem>,
    pub max_budget_tokens: Option<u64>,
    pub total_tokens_used: u64,
    #[serde(default)]
    pub cached_tokens_used: u64,
    #[serde(default)]
    pub cache_hit_rate: f64,
    #[serde(default)]
    pub prompt_tokens_used: u64,
    #[serde(default)]
    pub completion_tokens_used: u64,
    pub current_step: usize,
    pub max_steps: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskCheckpoint {
    pub id: String,
    pub task_id: String,
    pub step_number: usize,
    pub subtask_id: Option<String>,
    pub status: String,
    pub summary: String,
    pub working_memory: String,
    pub git_commit_hash: Option<String>,
    pub created_at: String,
}

// ==================== 工具日志与异常审计模型 ====================

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolLogFilter {
    pub category: Option<String>, // "all" | "conversation" | "tool"
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub status: Option<String>, // "all" | "error_only" | "failed" | "denied" | "timeout" | "success"
    pub tool_name: Option<String>,
    pub keyword: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolLogItem {
    pub id: String,
    pub message_id: String,
    pub tool_name: String,
    pub tool_call_id: Option<String>,
    pub params: serde_json::Value,
    pub result_text: Option<String>,
    pub status: String,
    pub approval_scope: Option<String>,
    pub created_at: String,
    pub subprocess_id: Option<String>,
    pub session_id: String,
    pub session_title: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub reasoning: Option<String>,
    pub log_type: Option<String>, // "tool" | "user" | "assistant" | "system"
    pub role: Option<String>,
    pub content: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TopErrorSummary {
    pub tool_name: String,
    pub error_summary: String,
    pub count: u32,
    pub session_count: u32,
    pub latest_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolLogQueryResult {
    pub total_count: u32,
    pub error_count: u32,
    pub items: Vec<ToolLogItem>,
    pub top_errors: Vec<TopErrorSummary>,
    pub page: u32,
    pub page_size: u32,
    pub total_pages: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmRequestTrace {
    pub id: String,
    pub session_id: String,
    pub message_id: String,
    pub run_id: Option<String>,
    pub model: String,
    pub endpoint: String,
    pub payload_json: String,
    pub created_at: String,
}
