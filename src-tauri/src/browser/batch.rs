//! 浏览器批量执行器（browser_batch）
//!
//! 解决的核心痛点：原设计里「一次工具调用 = 一次原子操作 + 必定全量返回整页状态」，
//! 登录要输账号、输密码、点登录、选机构共 4~5 次 LLM 往返，每次都吃一份完整页面快照。
//! 本执行器让整条流程压缩为 **一次工具调用**，并按 `detail` 分级返回，token 下降 80%+。
//!
//! 设计要点：
//! - 优先走 CDP Input 域真实事件（isTrusted=true），拿不到坐标才回退 JS 合成；
//! - 等待类 op 用 Rust 侧真轮询，不用固定 sleep；
//! - `${secret:KEY}` 在执行前内存替换，返回值与日志一律回显 `***`；
//! - 连续失败达阈值熔断，避免 LLM 无限重试导致账号被锁。

use super::session::BrowserSession;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// 连续失败熔断阈值
pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;
/// 单步默认超时
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// 轮询间隔
const POLL_INTERVAL_MS: u64 = 100;

/// 单步执行结果
#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub i: usize,
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub ok: bool,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub echo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<String>,
    pub skipped: bool,
}

impl StepResult {
    fn ok(i: usize, op: &str) -> Self {
        Self {
            i,
            op: op.to_string(),
            target: None,
            desc: None,
            ok: true,
            ms: 0,
            echo: None,
            error: None,
            fallback: None,
            matched_text: None,
            candidates: None,
            skipped: false,
        }
    }
}

/// 批次执行结果
#[derive(Debug, Clone, Serialize)]
pub struct BatchOutcome {
    pub ok: bool,
    pub total: usize,
    pub executed: usize,
    pub skipped: usize,
    pub action_ms: u128,
    pub steps: Vec<StepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// 页面状态 markdown（按 detail 分级）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
}

/// 判断批次自身是否包含登录动作（用于避免 AUTH 门禁自锁）
///
/// 判定依据：存在 fill/type 目标含 password，或值里用了 `${secret:...}` 占位符。
pub fn batch_looks_like_login(args: &Value) -> bool {
    let Some(steps) = args.get("steps").and_then(|v| v.as_array()) else {
        return false;
    };
    steps.iter().any(|s| {
        let op = s.get("op").and_then(|v| v.as_str()).unwrap_or("");
        if op != "fill" && op != "type" {
            return false;
        }
        let target = s
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let value = s.get("value").and_then(|v| v.as_str()).unwrap_or("");
        target.contains("password") || value.contains("${secret:")
    })
}

/// 判断批次是否**包含会改动页面的写操作**（2026-11-30 九期新增）
///
/// 与 `batch_is_readonly_only` 互为补集：前者判定「有副作用」，后者判定「纯只读」。
/// 用于新的门禁策略：只读批次静默放行，写操作批次放行但附加提醒。
pub fn batch_has_write_ops(args: &Value) -> bool {
    const WRITE_OPS: [&str; 12] = [
        "click",
        "fill",
        "type",
        "press_key",
        "press_enter",
        "pick_first",
        "pick_by_index",
        "pick_by_text",
        "set_datetime",
        "close_picker",
        "scroll",
        "pause",
    ];
    let Some(steps) = args.get("steps").and_then(|v| v.as_array()) else {
        return false;
    };
    steps.iter().any(|s| {
        let op = s.get("op").and_then(|v| v.as_str()).unwrap_or("");
        WRITE_OPS.contains(&op)
    })
}

/// 判断批次是否**全部由只读诊断操作构成**（不含任何会改动页面的动作）。
///
/// 2026-11-30 定案（实测会话 ea4e3cf8 卡死在登录第一步）：
/// 登录硬门禁原本会拦截一切未登录时的 `browser_batch`，本意是防止 Agent 忽略提示继续点业务按钮。
/// 但它同时把 `probe_page` / `wait_for_function` / `wait_for_selector` 这类**纯只读诊断**
/// 也一并拦掉了，导致如下死锁：
///
///   页面异常（只渲染水印、表单未挂载）
///     → Agent 想知道「页面到底长什么样」
///     → 只能调 probe_page
///     → 被 AUTH_REQUIRED 拒绝
///     → 只能靠 screenshot + 视觉模型猜
///     → 猜不出根因，反复重试，彻底卡死
///
/// 只读操作对页面无副作用，放行它们不会带来「误点业务按钮」的风险，
/// 却能让 Agent 在登录页异常时具备自诊断能力。因此必须豁免。
pub fn batch_is_readonly_only(args: &Value) -> bool {
    // 2026-11-30 调整：移除 probe_options。
    // 理由：它在 auto_expand:true 时会调 real_click_by_selector 点击展开，
    // 属页面副作用操作，不应被当作「只读诊断」豁免登录门禁。
    const READONLY_OPS: [&str; 6] = [
        "probe_page",
        "wait_for_selector",
        "wait_for_url",
        "wait_for_function",
        "wait_for_network_idle",
        "pause",
    ];
    let Some(steps) = args.get("steps").and_then(|v| v.as_array()) else {
        return false;
    };
    if steps.is_empty() {
        return false;
    }
    steps.iter().all(|s| {
        let op = s.get("op").and_then(|v| v.as_str()).unwrap_or("");
        READONLY_OPS.contains(&op)
    })
}

/// 解析 `${secret:KEY}` 占位符
///
/// 返回 (替换后的值, 是否为敏感字段)。敏感字段的回显必须脱敏。
pub fn resolve_secret_placeholder(raw: &str, lookup: &dyn Fn(&str) -> Option<String>) -> (String, bool) {
    let mut out = String::new();
    let mut sensitive = false;
    let mut rest = raw;

    while let Some(start) = rest.find("${secret:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "${secret:".len()..];
        match after.find('}') {
            Some(end) => {
                let key = after[..end].trim();
                match lookup(key) {
                    Some(v) => {
                        out.push_str(&v);
                        sensitive = true;
                    }
                    None => {
                        // 未命中时保留原占位符，由调用方判定 SECRET_MISSING
                        out.push_str(&rest[start..start + "${secret:".len() + end + 1]);
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    (out, sensitive)
}

/// 检查字符串中是否仍残留未解析的 secret 占位符
pub fn has_unresolved_secret(s: &str) -> Option<String> {
    if let Some(start) = s.find("${secret:") {
        let after = &s[start + "${secret:".len()..];
        if let Some(end) = after.find('}') {
            return Some(after[..end].trim().to_string());
        }
    }
    None
}

#[derive(Debug, Clone, Deserialize)]
struct RawStep {
    op: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    index: Option<i64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    optional: Option<bool>,
    /// 关键步骤标记：即使同时标了 optional，失败也会使整批返回 ok=false
    #[serde(default)]
    critical: Option<bool>,
    #[serde(default)]
    desc: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}

/// 记录诊断信息到 browser_debug.log（2026-11-30 十一期新增）
///
/// 设计原则：
/// 1. **只落盘，不进对话** —— 避免诊断数据浪费 token
/// 2. **自动截断** —— 单条上限 8000 字符，超长标注总长度
/// 3. 用户只需提供日志文件路径，不必手动拷贝对话内容
///
/// 日志位置：dev = `.dev-data/browser_debug.log`；release = `<exe同级>/data/browser_debug.log`
fn diag_dump(stage: &str, payload: &str) {
    const MAX: usize = 8000;
    let body = if payload.chars().count() > MAX {
        let truncated: String = payload.chars().take(MAX).collect();
        format!(
            "{}\n...[截断，原始共 {} 字符]",
            truncated,
            payload.chars().count()
        )
    } else {
        payload.to_string()
    };
    super::diag::log(stage, body);
}

/// 参数归一化结果：归一化后的 args + 兼容告警列表
pub struct NormalizedArgs {
    pub args: Value,
    pub warnings: Vec<String>,
}

/// 归一化 browser_batch 参数（2026-11-30 七期新增）
///
/// 背景（会话 94aba16d seq=5-6 实测定案）：
/// 模型发出了 `{"action":"fill","ref":"@e123","value":"x"}`，
/// 正确字段应为 `{"op":"fill","target":"@e123","value":"x"}`。
///
/// 由于 `batch_looks_like_login()` / `batch_is_readonly_only()` 都读 `op`，
/// 字段名写错导致两个登录豁免判定都返回 false → 被登录门禁误报成 AUTH_REQUIRED。
/// 模型看到「需要登录」而非「参数错误」，只能去读 login_sop 后重发，白白浪费多步。
///
/// 本函数职责：
/// 1. **前移参数校验**：格式错误立即返回 INVALID_ARGUMENT，绝不再伪装成 AUTH_REQUIRED
/// 2. **别名兼容**：action/type → op，ref/selector → target，并记录告警引导模型纠正
pub fn normalize_batch_args(args: &Value) -> Result<NormalizedArgs, String> {
    let steps_val = args
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            "INVALID_ARGUMENT: 缺少必填参数 steps（动作数组）。\n\
             正确示例：{\"steps\":[{\"op\":\"click\",\"target\":\"@e123\"}],\"detail\":\"diff\"}"
                .to_string()
        })?;

    if steps_val.is_empty() {
        return Err(
            "INVALID_ARGUMENT: steps 不能为空数组。\n\
             正确示例：{\"steps\":[{\"op\":\"probe_page\"}]}"
                .to_string(),
        );
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut new_steps: Vec<Value> = Vec::with_capacity(steps_val.len());

    for (i, raw) in steps_val.iter().enumerate() {
        let mut obj = match raw.as_object() {
            Some(o) => o.clone(),
            None => {
                return Err(format!(
                    "INVALID_ARGUMENT: 第 {} 步不是对象。\n\
                     正确示例：{{\"op\":\"click\",\"target\":\"@e123\"}}",
                    i + 1
                ));
            }
        };

        let mut used_alias: Vec<&str> = Vec::new();

        // op 字段：依次尝试 op → action → type
        if !obj.contains_key("op") {
            if let Some(v) = obj.remove("action").or_else(|| obj.remove("type")) {
                obj.insert("op".to_string(), v);
                used_alias.push("action→op");
            }
        } else {
            // op 已存在时，移除多余别名避免 serde 冲突
            obj.remove("action");
            obj.remove("type");
        }

        // target 字段：依次尝试 target → ref → selector
        if !obj.contains_key("target") {
            if let Some(v) = obj.remove("ref").or_else(|| obj.remove("selector")) {
                obj.insert("target".to_string(), v);
                used_alias.push("ref→target");
            }
        } else {
            obj.remove("ref");
            obj.remove("selector");
        }

        // value 字段：依次尝试 value → text → content（2026-11-30 八期新增）
        //
        // 实测（会话 b7911acd seq=16）：模型发了 {"action":"fill","ref":"@ee...","text":"zyt"}。
        // 七期已兼容 action/ref，但 text 未兼容 → 归一化后没有 value 字段
        // → batch_looks_like_login 的 `value.contains("${secret:")` 判定失败
        // → 登录豁免失效 → 被门禁误报成 AUTH_REQUIRED。
        if !obj.contains_key("value") {
            if let Some(v) = obj.remove("text").or_else(|| obj.remove("content")) {
                obj.insert("value".to_string(), v);
                used_alias.push("text→value");
            }
        } else {
            obj.remove("text");
            obj.remove("content");
        }

        if !obj.contains_key("op") {
            return Err(format!(
                "INVALID_ARGUMENT: 第 {} 步缺少 op 字段。\n\
                 正确示例：{{\"op\":\"click\",\"target\":\"@e123\"}} 或 {{\"op\":\"fill\",\"target\":\"input[name=user]\",\"value\":\"x\"}}\n\
                 注意：字段名是 op 不是 action，是 target 不是 ref。",
                i + 1
            ));
        }

        if !used_alias.is_empty() {
            warnings.push(format!("第 {} 步使用了旧字段名（{}）", i + 1, used_alias.join("、")));
        }

        new_steps.push(Value::Object(obj));
    }

    let mut new_args = args.clone();
    if let Some(o) = new_args.as_object_mut() {
        o.insert("steps".to_string(), Value::Array(new_steps));
    }

    Ok(NormalizedArgs {
        args: new_args,
        warnings,
    })
}

/// 执行一个批次
///
/// `secret_lookup`：按 key 查询明文的回调（由调用方从加密凭据库解密后提供）
pub async fn execute_batch<F>(
    session: &BrowserSession,
    args: &Value,
    secret_lookup: &F,
) -> Result<BatchOutcome, String>
where
    F: Fn(&str) -> Option<String> + Send + Sync,
{
    let steps_val = args
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "缺少必填参数: steps（动作数组）".to_string())?;

    if steps_val.is_empty() {
        return Err("steps 不能为空数组".to_string());
    }

    let stop_on_error = args
        .get("stop_on_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let final_detail = args
        .get("detail")
        .and_then(|v| v.as_str())
        .unwrap_or("diff")
        .to_string();

    let steps: Vec<RawStep> = serde_json::from_value(Value::Array(steps_val.clone()))
        .map_err(|e| format!("steps 参数格式错误: {e}"))?;

    let started = std::time::Instant::now();
    let mut results: Vec<StepResult> = Vec::with_capacity(steps.len());
    let mut executed = 0usize;
    let mut skipped = 0usize;
    let mut failed_at: Option<usize> = None;
    let mut fail_code: Option<String> = None;
    let mut fail_msg: Option<String> = None;
    let mut fail_hint: Option<String> = None;

    for (idx, step) in steps.iter().enumerate() {
        let i = idx + 1;
        let step_start = std::time::Instant::now();
        let mut sr = StepResult::ok(i, &step.op);
        sr.target = step.target.clone();
        sr.desc = step.desc.clone();

        // 解析 secret 占位符
        let raw_value = step.value.clone().unwrap_or_default();
        let (resolved_value, is_sensitive) = resolve_secret_placeholder(&raw_value, secret_lookup);
        if let Some(missing_key) = has_unresolved_secret(&resolved_value) {
            sr.ok = false;
            sr.ms = step_start.elapsed().as_millis() as u64;
            sr.error = Some(format!("凭据未找到: ${{secret:{missing_key}}}"));
            fail_code = Some("SECRET_MISSING".to_string());
            fail_msg = Some(format!("凭据未找到: {missing_key}"));
            fail_hint = Some(format!("请先录入凭据 {missing_key}，例如在对话中告知「更新 {missing_key} 为 xxx」。"));
            results.push(sr);
            failed_at = Some(i);
            break;
        }
        if is_sensitive {
            sr.echo = Some("***".to_string());
        } else if !resolved_value.is_empty() {
            let echo = if resolved_value.chars().count() > 60 {
                let truncated: String = resolved_value.chars().take(60).collect();
                format!("{truncated}...")
            } else {
                resolved_value.clone()
            };
            sr.echo = Some(echo);
        }

        let timeout_ms = step.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let optional = step.optional.unwrap_or(false);

        let exec_res = exec_step(
            session,
            &step.op,
            step.target.as_deref(),
            &resolved_value,
            step.pattern.as_deref(),
            step.index,
            timeout_ms,
        )
        .await;

        sr.ms = step_start.elapsed().as_millis() as u64;

        // 下拉稳定等待（2026-11-30 四期新增）
        //
        // 实测问题（会话 8bc334cd seq=81）：同一个 batch 里
        //   [10] click input[placeholder='请选择请假类型']  → ✅
        //   [11] click .yh-select-dropdown__item:has-text('事假') → ❌ 未找到目标元素
        // 根因：点开下拉后组件异步渲染选项，或上一次点击的失焦逻辑把下拉关掉，
        // 导致紧随其后的选项点击落空。模型只能重试，白白多走好几步。
        //
        // 处理：当前步骤是 click 且成功、下一步是「选项类操作」时，插入短等待。
        if exec_res.is_ok() && step.op == "click" {
            // 注意：此处必须用 idx（0-based），不能用 i（1-based 展示序号），否则会跳过一步。
            let next_is_option_op = steps
                .get(idx + 1)
                .map(|n| {
                    let nop = n.op.as_str();
                    let nt = n.target.as_deref().unwrap_or("");
                    let looks_option = nt.contains("dropdown")
                        || nt.contains("__item")
                        || nt.contains("option")
                        || nt.contains("menuitem");
                    (nop == "click" || nop == "pick_by_text" || nop == "pick_first" || nop == "pick_by_index")
                        && looks_option
                })
                .unwrap_or(false);
            if next_is_option_op {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }

        match exec_res {
            Ok(StepOk {
                matched_text,
                candidates,
                fallback,
            }) => {
                sr.matched_text = matched_text;
                sr.candidates = candidates;
                sr.fallback = fallback;
                executed += 1;
                // 十三期：该字段本次成功，清零失败计数
                if let Some(t) = step.target.as_deref() {
                    session.clear_field_fail(&step.op, t).await;
                }
            }
            Err(StepErr { code, message, hint }) => {
                // 十三期（P0-3 失败熔断）：统计同字段连续失败次数并追加劝阻
                //
                // 实测（会话 6e9127f0）：模型在日期控件上连续试探 18 轮才换路。
                // 这里在第 2 次失败时就明确劝阻，避免继续烧 token。
                const FUSE_THRESHOLD: u32 = 2;
                let mut message = message;
                let mut hint = hint;
                if let Some(t) = step.target.as_deref() {
                    if !t.trim().is_empty() {
                        let cnt = session.bump_field_fail(&step.op, t).await;
                        if cnt >= FUSE_THRESHOLD {
                            let advice = match super::session::op_class_of(&step.op) {
                                "input" => {
                                    "① 若为日期/时间控件 → 改用 set_datetime（target 传本输入框选择器，value 传期望值）\n\
                                     ② 若为下拉选择 → 先 probe_options 看真实选项，再 pick_by_text\n\
                                     ③ 若为只读框 → 先 click 展开再选，不要直接 fill\n\
                                     ④ 确实操作不了就跳过该字段，并向用户说明原因"
                                }
                                "click" => {
                                    "① 先 probe_page 复核元素是否可见/被遮挡/编号是否已失效\n\
                                     ② 改用 @eX 稳定 ref 或 :has-text('可见文字') 精确定位\n\
                                     ③ 日期面板内的「确定」用 close_picker，不要用 :has-text('确定')\n\
                                     ④ 确实点不到就跳过，并向用户说明原因"
                                }
                                "datetime" => {
                                    "① 先 click 或 probe_page 确认日期面板确实已打开\n\
                                     ② 若控件只接受日历点选，用 probe_page 看面板结构后按格点选\n\
                                     ③ 确实选不到目标日期就改用当前可用日期，并向用户说明"
                                }
                                _ => "① 先 probe_page 复核页面真实状态\n② 换一种定位方式\n③ 确实做不到就向用户说明",
                            };
                            message = format!(
                                "{}\n\n⛔ 该字段已连续失败 {} 次（target=`{}`）。请勿再用同样方式重试。建议：\n{}",
                                message, cnt, t, advice
                            );
                            if let Some(h) = hint.as_mut() {
                                h.push_str("\n⛔ 同字段已多次失败，已触发熔断提示：请更换策略或跳过。");
                            } else {
                                hint = Some(
                                    "⛔ 同字段已多次失败，已触发熔断提示：请更换策略或跳过。"
                                        .to_string(),
                                );
                            }
                        }
                    }
                }

                // 十一期：所有步骤失败统一落盘（含 op/target/code/message/hint）
                // 便于事后定位，无需用户手动拷贝对话
                diag_dump(
                    "step.fail",
                    &format!(
                        "step#{} op={} target={:?} value={:?}\ncode={}\nmessage={}\nhint={:?}",
                        i,
                        step.op,
                        step.target.as_deref().unwrap_or(""),
                        step.value.as_deref().unwrap_or(""),
                        code,
                        message,
                        hint
                    ),
                );
                let is_critical = step.critical.unwrap_or(false);
                if optional && !is_critical {
                    // 可选步骤：失败不中断，标记跳过
                    sr.ok = false;
                    sr.skipped = true;
                    sr.error = Some(format!("[可选步骤已跳过] {message}"));
                    skipped += 1;
                } else {
                    // 必失败步骤，或标记为 critical 的关键可选步骤（如登录后的 URL 断言）
                    sr.ok = false;
                    if optional {
                        sr.skipped = true;
                        skipped += 1;
                        sr.error = Some(format!("[关键步骤失败] {message}"));
                    } else {
                        sr.error = Some(message.clone());
                    }
                    failed_at = Some(i);
                    fail_code = Some(code);
                    fail_msg = Some(message);
                    fail_hint = hint;
                    results.push(sr);
                    if stop_on_error {
                        break;
                    }
                    continue;
                }
            }
        }

        results.push(sr);
    }

    let total = steps.len();
    let ok = failed_at.is_none();

    // 【2026-12-02 决策】此处原有「登录成功后自动固化登录态快照」逻辑
    // （命中 batch_looks_like_login 即 save_storage_state 落盘），属用户要求取消的
    // 「自动登录」链路，已整体删除。免登完全依赖持久化 profile 的浏览器原生缓存。

    // 批次结束取一次页面状态（供 Agent 判断下一步）
    let page = match session.get_debug_state().await {
        Ok(st) => Some(render_detail(&st, &final_detail, session).await),
        Err(_) => None,
    };

    Ok(BatchOutcome {
        ok,
        total,
        executed,
        skipped,
        action_ms: started.elapsed().as_millis(),
        steps: results,
        failed_at,
        code: fail_code,
        message: fail_msg,
        hint: fail_hint,
        page,
    })
}

/// 按 detail 级别渲染页面状态
async fn render_detail(
    state: &super::session::BrowserDebugState,
    detail: &str,
    session: &BrowserSession,
) -> String {
    match detail {
        "full" => {
            // 记录快照供后续 diff
            let snap = super::snapshot::PageSnapshot::from_state(state);
            let cursor_arc = session.snapshot_cursor();
            let mut holder = cursor_arc.lock().await;
            *holder = Some(snap);
            state.to_markdown()
        }
        "summary" => {
            let snap = super::snapshot::PageSnapshot::from_state(state);
            let cursor_arc = session.snapshot_cursor();
            let mut holder = cursor_arc.lock().await;
            let summary = match holder.as_ref() {
                Some(prev) => {
                    let mut d = super::snapshot::compute_diff(prev, &snap);
                    fill_new_logs(session, &mut d).await;
                    super::snapshot::render_summary(&snap, &d)
                }
                None => {
                    let mut d = super::snapshot::SnapshotDiff::default();
                    fill_new_logs(session, &mut d).await;
                    super::snapshot::render_summary(&snap, &d)
                }
            };
            *holder = Some(snap);
            summary
        }
        _ => {
            // diff：只回变化项
            let snap = super::snapshot::PageSnapshot::from_state(state);
            let cursor_arc = session.snapshot_cursor();
            let mut holder = cursor_arc.lock().await;
            let body = match holder.as_ref() {
                Some(prev) => {
                    let mut d = super::snapshot::compute_diff(prev, &snap);
                    fill_new_logs(session, &mut d).await;
                    super::snapshot::render_diff(&snap, &d)
                }
                None => {
                    let mut d = super::snapshot::SnapshotDiff::default();
                    fill_new_logs(session, &mut d).await;
                    super::snapshot::render_diff(&snap, &d)
                }
            };
            *holder = Some(snap);
            body
        }
    }
}

/// 用游标切片填充「自上次以来新增」的 console / network 错误
///
/// 这是修掉「反复回吐陈旧错误」的关键：cdp.rs 的缓冲只截断不清空，若不做游标切片，
/// 每次返回都会固定带上末 5 条 console + 末 8 条 network，纯浪费 token 且误导归因。
async fn fill_new_logs(session: &BrowserSession, diff: &mut super::snapshot::SnapshotDiff) {
    let console_logs = {
        let logs = session.cdp().console_logs.lock().await;
        logs.iter()
            .filter(|l| {
                l.contains("[Console.error]")
                    || l.contains("[Uncaught Exception]")
                    || l.contains("[Log.error]")
            })
            .cloned()
            .collect::<Vec<String>>()
    };
    let network_logs = {
        let net = session.cdp().network_errors.lock().await;
        net.clone()
    };

    // 读出并推进游标
    let (console_new, network_new) = {
        let cursor_arc = session.log_cursor();
        let mut cursor = cursor_arc.lock().await;
        let (c_new, c_next, _) = super::snapshot::slice_since(&console_logs, cursor.0);
        let (n_new, n_next, _) = super::snapshot::slice_since(&network_logs, cursor.1);
        cursor.0 = c_next;
        cursor.1 = n_next;
        (c_new, n_new)
    };

    diff.console_new = console_new;
    diff.network_new = network_new;
}

struct StepOk {
    matched_text: Option<String>,
    candidates: Option<String>,
    fallback: Option<String>,
}

struct StepErr {
    code: String,
    message: String,
    hint: Option<String>,
}

fn err(code: &str, message: impl Into<String>, hint: Option<String>) -> StepErr {
    StepErr {
        code: code.to_string(),
        message: message.into(),
        hint,
    }
}

/// 关闭日期面板并在关闭后验证（2026-11-30 五期新增）
///
/// 实测缺陷（会话 7106d478 seq=66）：`click :has-text('确定')` 报成功，但实际点错了
/// 另一个「确定」，面板没关掉，紧接着的保存按钮被面板遮挡 → CLICK_BLOCKED。
/// 因此关闭后**必须验证面板不可见**，否则不能返回成功。
async fn close_picker_panel(session: &BrowserSession) -> Result<bool, StepErr> {
    // 1. 在可见面板内精确找确认按钮（不用全局 :has-text，避免匹配到别处的「确定」）
    let script = super::dom_script::build_picker_confirm_script();
    let res = eval_once(session, &script).await?;
    let found = res.get("found").and_then(|v| v.as_bool()).unwrap_or(false);

    if found {
        let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        // 直接按坐标派发真实鼠标事件（坐标已由「面板内按钮」算出，定位可靠）
        session
            .user_click(x, y)
            .await
            .map_err(|e| err("CLICK_FAILED", format!("点击面板确认按钮失败: {e}"), None))?;
    } else {
        // 面板内没有确认按钮：发送真实 Escape 键让组件收起
        session.dispatch_escape().await;
    }

    // 2. 轮询验证面板确实不可见
    //
    // 八期调整：8×150ms(1.2s) → 12×200ms(2.4s)，且首次检测前先等动画启动。
    // 实测（会话 b7911acd seq=35）set_datetime 报「面板未能确认关闭」，
    // 但紧接着独立的 close_picker 却报「已关闭」——说明原轮询时序过早，
    // 面板关闭动画尚未完成就判定失败。
    let check = super::dom_script::build_picker_closed_check_script();
    tokio::time::sleep(Duration::from_millis(250)).await;
    for _ in 0..12 {
        if let Ok(r) = eval_once(session, &check).await {
            if r.get("closed").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Ok(true);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 3. 兜底：再发一次真实 Escape，然后最后确认一次
    session.dispatch_escape().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let closed = eval_once(session, &check)
        .await
        .ok()
        .and_then(|r| r.get("closed").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    Ok(closed)
}

/// `set_datetime` 的实现：把「点开面板 → 填日期 → 填时间 → 确认 → 验证关闭 → 回读实际值」封装成一步。
///
/// 支持 value 格式：`YYYY-MM-DD HH:mm[:ss]`、`YYYY-MM-DD`、`HH:mm[:ss]`
async fn set_datetime_impl(
    session: &BrowserSession,
    target: &str,
    value: &str,
) -> Result<StepOk, StepErr> {
    let raw = value.trim();
    if raw.is_empty() {
        return Err(err(
            "INVALID_ARGUMENT",
            "set_datetime 缺少 value（期望 YYYY-MM-DD HH:mm 或 YYYY-MM-DD）",
            None,
        ));
    }

    // 解析出日期部分与时间部分
    let mut date_part: Option<String> = None;
    let mut time_part: Option<String> = None;
    for seg in raw.split_whitespace() {
        if seg.contains('-') && seg.matches('-').count() >= 2 {
            date_part = Some(seg.to_string());
        } else if seg.contains(':') {
            time_part = Some(seg.to_string());
        }
    }
    if date_part.is_none() && time_part.is_none() {
        return Err(err(
            "INVALID_ARGUMENT",
            format!("无法解析时间值 `{raw}`，期望 YYYY-MM-DD HH:mm"),
            None,
        ));
    }

    // 1. 点开面板
    session
        .real_click_by_selector(target)
        .await
        .map_err(|e| err("CLICK_FAILED", format!("点开日期面板失败: {e}"), None))?;

    // 2. 等待面板出现（最多 1.5s）
    let probe = super::dom_script::build_picker_probe_script();
    let mut opened = false;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Ok(r) = eval_once(session, &probe).await {
            if r.get("panel_open").and_then(|v| v.as_bool()).unwrap_or(false) {
                opened = true;
                break;
            }
        }
    }
    if !opened {
        return Err(err(
            "PICKER_NOT_OPEN",
            format!("点击 `{target}` 后未检测到日期面板出现"),
            Some("确认该输入框确实是日期/时间选择器；若是普通文本框请改用 fill".to_string()),
        ));
    }

    // 3. 填日期（面板内）
    if let Some(ref d) = date_part {
        if let Ok(()) = session
            .real_fill_by_selector("input[placeholder='选择日期']", d)
            .await
        {
            let _ = session
                .interact("press_enter", "input[placeholder='选择日期']", None)
                .await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    // 4. 填时间（面板内）
    if let Some(ref tm) = time_part {
        if let Ok(()) = session
            .real_fill_by_selector("input[placeholder='选择时间']", tm)
            .await
        {
            let _ = session
                .interact("press_enter", "input[placeholder='选择时间']", None)
                .await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    // 5. 精确点击面板内确认按钮，并验证关闭
    let closed = close_picker_panel(session).await?;

    // 6. 回读主输入框实际生效值 —— 这是关键：实测组件可能丢弃 fill 的值
    //   （填 08:00 但实际变成当前系统时间 14:08:23），必须显式告知模型，不能静默成功。
    let read_script = super::dom_script::build_read_input_value_script(target);
    let actual = eval_once(session, &read_script)
        .await
        .ok()
        .and_then(|r| r.get("value").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();

    let expect_desc = match (&date_part, &time_part) {
        (Some(d), Some(t)) => format!("{d} {t}"),
        (Some(d), None) => d.clone(),
        (None, Some(t)) => t.clone(),
        _ => raw.to_string(),
    };

    // 宽松比对：只要实际值包含日期（若指定）与时间（若指定）的关键部分即视为一致
    let date_ok = date_part
        .as_ref()
        .map(|d| actual.contains(d.as_str()))
        .unwrap_or(true);
    let time_ok = time_part
        .as_ref()
        .map(|t| {
            // 允许 HH:mm 与 HH:mm:ss 两种粒度
            let short: String = t.chars().take(5).collect();
            actual.contains(t.as_str()) || actual.contains(&short)
        })
        .unwrap_or(true);

    let mut msg = String::new();
    if !closed {
        msg.push_str("⚠️ 日期面板未能确认关闭（可能仍可见），后续操作可能被遮挡。\n");
    }
    if date_ok && time_ok {
        msg.push_str(&format!(
            "✅ 已设置时间：期望 `{expect_desc}`，主输入框实际值 `{actual}`{}",
            if closed { "，面板已关闭" } else { "" }
        ));
    } else {
        // 八期：失败时输出面板内部诊断，区分「没填进去」与「被组件回写覆盖」
        let diag_script = super::dom_script::build_picker_diagnose_script();
        let diag = eval_once(session, &diag_script).await.ok();
        let panel_visible = diag
            .as_ref()
            .and_then(|d| d.get("panel_visible").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let panel_date = diag
            .as_ref()
            .and_then(|d| d.get("panel_date_value").and_then(|v| v.as_str()))
            .unwrap_or("");
        let panel_time = diag
            .as_ref()
            .and_then(|d| d.get("panel_time_value").and_then(|v| v.as_str()))
            .unwrap_or("");

        // 十一期：失败诊断落盘（不经对话，避免 token 浪费）
        diag_dump(
            "set_datetime.fail",
            &format!(
                "target={target}\n期望={expect_desc}\n主输入框实际={actual}\n面板可见={panel_visible}\n面板日期框={panel_date}\n面板时间框={panel_time}\n面板原始诊断={}",
                diag.as_ref().map(|d| d.to_string()).unwrap_or_default()
            ),
        );

        msg.push_str(&format!(
            "⚠️ **时间值未被组件正确接受**：期望 `{expect_desc}`，但主输入框实际为 `{actual}`。\n\
             ▸ **面板内部诊断**：面板{}；日期框=`{}`，时间框=`{}`\n",
            if panel_visible { "仍可见" } else { "已关闭" },
            if panel_date.is_empty() { "(未取到)" } else { panel_date },
            if panel_time.is_empty() { "(未取到)" } else { panel_time }
        ));

        // 根据诊断给出针对性判断
        if time_part.is_some() && !panel_time.is_empty() {
            let short_want: String = time_part.as_ref().unwrap().chars().take(5).collect();
            if !panel_time.contains(&short_want) {
                msg.push_str(
                    "▸ 判断：**面板内时间框本身就没接受填入值**，说明该输入框可能是只读/受控，\n\
                     ▸ 键盘输入无效。需改用「点击时间列中的目标时刻」的方式设置。\n",
                );
            } else {
                msg.push_str(
                    "▸ 判断：面板内时间框已接受值，但**主输入框最终值被组件回写**。\n\
                     ▸ 可能是确认动作未真正生效（确认按钮点错/面板已重置）。\n",
                );
            }
        }
        msg.push_str(
            "▸ 建议：① 用 probe_page 查看面板结构；② 若面板仍开着，先 close_picker 收敛状态后再试；\n\
             ▸ ⛔ 若本步已连续失败 2 次，**请停止重试同一种方式**：改用日历面板逐级点选（年→月→日），\n\
             ▸    或改用当前可用的近期日期完成业务验证，并向用户说明「目标日期因控件限制无法精确设置」。\n",
        );
    }

    Ok(StepOk {
        matched_text: Some(msg),
        candidates: None,
        fallback: if date_ok && time_ok && closed {
            None
        } else {
            Some("datetime_mismatch".to_string())
        },
    })
}

/// 执行单个步骤
async fn exec_step(
    session: &BrowserSession,
    op: &str,
    target: Option<&str>,
    value: &str,
    pattern: Option<&str>,
    index: Option<i64>,
    timeout_ms: u64,
) -> Result<StepOk, StepErr> {
    let empty_ok = || StepOk {
        matched_text: None,
        candidates: None,
        fallback: None,
    };

    match op {
        // 真实事件点击；被遮挡时明确失败，绝不再静默降级为合成点击
        "click" => {
            let t = target.ok_or_else(|| err("ELEMENT_NOT_FOUND", "click 缺少 target", None))?;
            match session.real_click_by_selector(t).await {
                // 点击成功且检测到页面可观测变化
                Ok(None) => Ok(empty_ok()),
                // 点击已派发，但未观测到变化：不判失败（可能仅触发 DOM 外副作用），
                // 但必须显式告警，避免 Agent 误判成功。
                Ok(Some(warning)) => Ok(StepOk {
                    matched_text: Some(warning),
                    candidates: None,
                    fallback: Some("no_observable_change".to_string()),
                }),
                Err(e) => {
                    // 关键分流（2026-11-24 定案 / 2026-11-25 收紧）：
                    // 元素被遮挡 / 不可见 / disabled 时，合成点击同样无效，必须直接报错。
                    //
                    // 2026-11-25 变更：**全量移除合成点击降级**（原仅对 CLICK_BLOCKED 类报错，
                    // 其余失败会静默降级为 isTrusted=false 的 el.click()）。
                    // 理由：合成点击在真实风控与表单校验库面前基本无效，降级后即使返回警告，
                    // Agent 仍极易误判成功并继续往下走，导致错误静默累积。
                    // 真实点击失败即失败，让 Agent 显式感知并自行修正策略。
                    let detail = e.trim_start_matches("CLICK_BLOCKED:").trim().to_string();
                    Err(err(
                        if e.starts_with("CLICK_BLOCKED") { "CLICK_BLOCKED" } else { "CLICK_FAILED" },
                        detail,
                        Some(
                            "真实点击未成功，已不再自动降级为合成点击。请：\
                             ① 先关闭可能存在的遮罩/上层弹窗后用 probe_page 复核；\
                             ② 确认元素是否处于 disabled；\
                             ③ 若为 CDP 通道抖动，可重试一次；\
                             ④ 定位不准时改用更精确的选择器（`@eX` ref 或 :has-text('文字')）"
                                .to_string(),
                        ),
                    ))
                }
            }
        }
        // 真实键盘输入；失败回退安全填值脚本
        "fill" | "type" => {
            let t = target.ok_or_else(|| err("ELEMENT_NOT_FOUND", "fill 缺少 target", None))?;
            match session.real_fill_by_selector(t, value).await {
                Ok(()) => Ok(empty_ok()),
                Err(e) if e.starts_with("__VALUE_NOT_APPLIED__") => {
                    // 2026-11-30 十三期（P0-1）：值未生效 —— 这是**降级提醒**，不是硬失败。
                    //
                    // 实测（会话 6e9127f0 seq=29）：fill 报 ✅ 但 value 仍为空，模型误以为填好了，
                    // 后面保存才发现是空值，白白浪费十几轮。现在如实上报。
                    let detail = e.trim_start_matches("__VALUE_NOT_APPLIED__").to_string();
                    Ok(StepOk {
                        matched_text: Some(format!("⚠️ 值未生效：{detail}")),
                        candidates: None,
                        fallback: Some("value_not_applied".to_string()),
                    })
                }
                Err(e) => match session.interact("fill", t, Some(value)).await {
                    Ok(_) => {
                        // 十三期补充：JS 合成填值这条回退路径同样要回读，
                        // 否则「真实键盘失败 → 回退合成 → 合成报成功但值空的」会继续制造假成功。
                        let read_script = super::dom_script::build_read_input_value_script(t);
                        match eval_once(session, &read_script).await {
                            Ok(res) => {
                                let actual = res
                                    .get("value")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let norm = |s: &str| {
                                    s.split_whitespace().collect::<Vec<_>>().join(" ")
                                };
                                let want = norm(value);
                                let got = norm(&actual);
                                if got == want || (!want.is_empty() && got.contains(&want)) {
                                    Ok(StepOk {
                                        matched_text: None,
                                        candidates: None,
                                        fallback: Some("js_synthetic".to_string()),
                                    })
                                } else {
                                    Ok(StepOk {
                                        matched_text: Some(format!(
                                            "⚠️ 值未生效：期望 `{value}`，回读实际为 `{}`。\
                                             该控件可能是受控组件（日期/只读选择框），合成赋值会被框架丢弃。\
                                             请改用 set_datetime 或 pick_*，不要继续用 fill 重试。",
                                            if actual.is_empty() { "空" } else { actual.as_str() }
                                        )),
                                        candidates: None,
                                        fallback: Some("value_not_applied".to_string()),
                                    })
                                }
                            }
                            Err(_) => Ok(StepOk {
                                matched_text: None,
                                candidates: None,
                                fallback: Some("js_synthetic".to_string()),
                            }),
                        }
                    }
                    Err(_) => Err(err("ELEMENT_NOT_VISIBLE", e, None)),
                },
            }
        }
        // 日期时间原子操作（2026-11-30 五期新增）
        //
        // 背景：日期控件需 6 步（click→fill日期→enter→fill时间→enter→点确定），
        // 一次登记两个时间就是 12 步，且中间任何一步面板没关干净就会 CLICK_BLOCKED 连锁。
        // 实测（会话 7106d478）：模型在「直接 fill 主输入框 / 填面板内日期 / 填面板内时间」
        // 三条路径间摇摆，fill 的值还会被组件丢弃（08:00 → 实际 14:08:23 当前时刻）。
        //
        // 本操作把整条链路封装成 1 步，并在结束时回读实际生效值 + 验证面板已关闭。
        "set_datetime" => {
            let t = target.ok_or_else(|| {
                err("ELEMENT_NOT_FOUND", "set_datetime 缺少 target（日期时间输入框）", None)
            })?;
            set_datetime_impl(session, t, value).await
        }
        // 单独关闭日期面板（供已处于面板打开态时手动收敛）
        "close_picker" => {
            let closed = close_picker_panel(session).await?;
            Ok(StepOk {
                matched_text: Some(if closed {
                    "日期面板已关闭（已验证不可见）".to_string()
                } else {
                    "⚠️ 尝试关闭日期面板后仍检测到面板可见，请用 probe_page 复核".to_string()
                }),
                candidates: None,
                fallback: if closed { None } else { Some("picker_still_open".to_string()) },
            })
        }
        // 浮层调试诊断（2026-11-30 九期新增）
        //
        // 用于排查「probe_options 能读到选项、pick_* 却读 0 个」这类解析不一致问题。
        // 直接导出 DOM 真实结构，不靠猜。
        "debug_dropdown" => {
            let t = target.unwrap_or("input");
            let script = super::dom_script::build_debug_dropdown_script(t);
            let res = eval_once(session, &script).await?;
            // 十一期：完整 JS 返回结果落盘（含所有浮层 DOM/选项/两套解析结果）
            // 这是排查「下拉选不中 / 时间控件异常」的核心数据，不再需要用户手动拷贝
            diag_dump(
                "debug_dropdown",
                &format!(
                    "target={t}\n{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                ),
            );
            Ok(StepOk {
                matched_text: Some(render_debug_dropdown(&res)),
                candidates: None,
                fallback: None,
            })
        }
        "press_enter" => {
            let t = target.unwrap_or("");
            session
                .interact("press_enter", t, None)
                .await
                .map(|_| empty_ok())
                .map_err(|e| err("ELEMENT_NOT_FOUND", e, None))
        }
        "press_key" => {
            // 2026-11-30 十三期修复：旧实现无论 key 是什么都走 "press_enter" 的合成路径，
            // 属于假实现（Tab 不移动焦点、Escape 不收起浮层、方向键完全无效）。
            // 实测（会话 6e9127f0 seq=51）模型原话「schema 里只有 press_enter」，
            // 它想用 Tab 触发 blur 都做不到。
            //
            // 现在：先聚焦目标元素，再走 CDP 真实按键派发（isTrusted=true，触发默认行为）。
            let key = if value.trim().is_empty() { "Enter" } else { value.trim() };
            let t = target.unwrap_or("");

            // 先聚焦（若指定了 target），保证按键作用在正确的元素上
            if !t.is_empty() {
                // @eXXXX ref → 转成 data-harness-ref 属性选择器；裸 CSS 原样使用
                let sel = if t.starts_with('@') {
                    format!("[data-harness-ref=\"{t}\"]")
                } else {
                    t.to_string()
                };
                let focus_script = format!(
                    r#"(() => {{
                        {find}
                        const el = findTarget("{sel}");
                        if (!el) return {{ ok: false }};
                        try {{ el.scrollIntoView({{ behavior: 'instant', block: 'center' }}); el.focus(); }} catch (_) {{}}
                        return {{ ok: true }};
                    }})()"#,
                    find = super::dom_script::FIND_TARGET_JS,
                    sel = sel.replace('"', "\\\"")
                );
                let _ = eval_once(session, &focus_script).await;
            }

            if session.dispatch_key(key).await {
                // Enter 仍走原有语义（保持与 press_enter 一致的行为）
                let keyboard_note = if key.eq_ignore_ascii_case("enter") {
                    "真实 Enter 键事件"
                } else {
                    "真实键事件（isTrusted，触发浏览器默认行为）"
                };
                Ok(StepOk {
                    matched_text: Some(format!("已派发 {key}（{keyboard_note}）")),
                    candidates: None,
                    fallback: None,
                })
            } else {
                Err(err(
                    "UNSUPPORTED_KEY",
                    &format!(
                        "不支持的按键: {key}。可用：Tab / Escape / Enter / Backspace / Delete / ArrowUp / ArrowDown / ArrowLeft / ArrowRight / Space"
                    ),
                    Some(
                        "请改用上列键名之一；若需输入文本请用 fill/type，不要用 press_key".to_string(),
                    ),
                ))
            }
        }
        "scroll" => {
            let dist: Option<f64> = if value.is_empty() {
                None
            } else {
                value.parse::<f64>().ok()
            };
            session
                .scroll(Some("down"), dist, target)
                .await
                .map(|_| empty_ok())
                .map_err(|e| err("ASSERT_FAILED", e, None))
        }
        // 真轮询等待
        "wait_for_selector" => {
            let t = target.ok_or_else(|| err("ELEMENT_NOT_FOUND", "wait_for_selector 缺少 target", None))?;
            let script = super::dom_script::build_interact_script("wait_for_selector", t, None);
            let (ok, _, msg) = session
                .poll_until(&script, timeout_ms, POLL_INTERVAL_MS)
                .await
                .map_err(|e| err("CHANNEL_CLOSED", e, None))?;
            if ok {
                Ok(empty_ok())
            } else {
                // 超时后做一次诊断分级，避免 Agent 面对"未找到"三字无从判断
                let diag = diagnose_selector_timeout(session, t).await;
                Err(err("TIMEOUT", format!("{msg}｜{diag}"), Some(format!(
                    "确认选择器是否正确，或加长 timeout_ms（当前 {timeout_ms}）"
                ))))
            }
        }
        "wait_for_url" => {
            let p = pattern
                .or(if value.is_empty() { None } else { Some(value) })
                .ok_or_else(|| err("ASSERT_FAILED", "wait_for_url 缺少 pattern", None))?;
            let script = super::dom_script::build_url_match_script(p);
            let (ok, url, msg) = session
                .poll_until(&script, timeout_ms.max(15_000), POLL_INTERVAL_MS)
                .await
                .map_err(|e| err("CHANNEL_CLOSED", e, None))?;
            if ok {
                Ok(StepOk {
                    matched_text: Some(url),
                    candidates: None,
                    fallback: None,
                })
            } else {
                // 超时时附上当前实际 URL：
                // 实测中 Agent 因为只看到"超时"二字，误以为整个登录流程成功，
                // 实际上还停在机构选择页。给出实际 URL 可直接消除这种误判。
                let current = session
                    .get_debug_state()
                    .await
                    .ok()
                    .map(|d| d.url)
                    .unwrap_or_default();
                Err(err(
                    "TIMEOUT",
                    format!("{msg}｜当前实际 URL: {current}（未匹配 /{p}/）"),
                    Some(format!("期望 URL 匹配 /{p}/，但页面停在 {current}，请检查上一步是否真正生效")),
                ))
            }
        }
        "wait_for_function" => {
            // 2026-11-24 实测缺陷：Agent 把 JS 表达式写在 `target` 里，
            // 而这里只读 `value`，导致生成 `!!()` 语法错误后每次空转 3~10 秒。
            // 修复：value 为空时回退取 target，两者都接受。
            let expr = if !value.trim().is_empty() {
                value
            } else {
                target.unwrap_or("").trim()
            };
            if expr.is_empty() {
                return Err(err(
                    "STEP_UNSUPPORTED",
                    "wait_for_function 缺少 JS 表达式（value 或 target 至少要有一个）",
                    Some("示例：{\"op\":\"wait_for_function\",\"value\":\"location.hash !== '#/login'\"}".to_string()),
                ));
            }

            // 语法预检：非法表达式立即报错，绝不进入轮询空转
            let syntax_check = format!(
                r#"(() => {{
                    try {{ new Function({expr_json}); return {{ ok: true }}; }}
                    catch (e) {{ return {{ ok: false, err: String(e) }}; }}
                }})()"#,
                expr_json = serde_json::to_string(expr).unwrap_or_else(|_| "\"\"".to_string())
            );
            let chk = eval_once(session, &syntax_check).await?;
            if chk.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                return Err(err(
                    "STEP_UNSUPPORTED",
                    format!(
                        "wait_for_function 表达式语法非法：{}",
                        chk.get("err").and_then(|e| e.as_str()).unwrap_or("未知语法错误")
                    ),
                    Some("请检查括号/引号是否配对；表达式应是能返回真值的 JS 片段".to_string()),
                ));
            }

            let script = super::dom_script::build_function_truthy_script(expr);
            let (ok, _, msg) = session
                .poll_until(&script, timeout_ms, POLL_INTERVAL_MS)
                .await
                .map_err(|e| err("CHANNEL_CLOSED", e, None))?;
            if ok {
                Ok(empty_ok())
            } else {
                Err(err("TIMEOUT", format!("{msg}｜表达式: {expr}"), None))
            }
        }
        "wait_for_network_idle" => {
            // 2026-11-24 实测缺陷：旧实现只判 `document.readyState === 'complete'`，
            // 而 SPA 路由切换 / 表单提交期间 readyState 本来就是 complete，
            // 于是 0ms 立即返回 ✅，给出虚假的「已加载完」信号，紧随其后的断言必然失败。
            //
            // 现改为真正的网络静默判定：
            //   1. 基于 CDP Network 域的在途请求计数（requestWillBeSent 插入，
            //      loadingFinished / loadingFailed 移除）；
            //   2. 在途数连续 300ms 保持为 0 才判定静默（避免请求间隙误判）。
            const QUIET_WINDOW_MS: u64 = 300;
            let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut quiet_since: Option<std::time::Instant> = None;

            loop {
                let (total, samples) = session.inflight_requests(5).await;

                {
                    let now = std::time::Instant::now();
                    if advance_quiet_window(&mut quiet_since, total, now, QUIET_WINDOW_MS) {
                        return Ok(empty_ok());
                    }
                }

                if std::time::Instant::now() >= deadline {
                    let sample_txt = if samples.is_empty() {
                        String::new()
                    } else {
                        format!("；在途样本：{}", samples.join(" | "))
                    };
                    return Err(err(
                        "TIMEOUT",
                        format!(
                            "等待网络静默超时（{timeout_ms}ms），仍有 {total} 个请求在途{sample_txt}"
                        ),
                        Some(
                            "若接口本身较慢，可加长 timeout_ms；若为长轮询/SSE 常驻连接，\
                             该页面永远无法静默，请改用 wait_for_selector 等待目标元素出现"
                                .to_string(),
                        ),
                    ));
                }

                tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)).await;
            }
        }
        // 位置/文本语义选择
        "pick_first" => {
            let t = target.unwrap_or("body");
            let script = super::dom_script::build_interact_script("pick_first", t, index.map(|i| i.to_string()).as_deref());
            run_pick(session, &script).await
        }
        "pick_by_index" => {
            let t = target.unwrap_or("body");
            let idx = index.unwrap_or(
                value.parse::<i64>().unwrap_or(1),
            );
            let script = super::dom_script::build_interact_script("pick_by_index", t, Some(&idx.to_string()));
            run_pick(session, &script).await
        }
        "pick_by_text" => {
            let t = target.unwrap_or("body");
            let script = super::dom_script::build_interact_script("pick_by_text", t, Some(value));
            // 2026-11-30 新增：0 候选时重试。
            //
            // 与 probe_options 同源根因——下拉异步渲染，展开后立刻取候选必然为空。
            // 实测 seq=86/88/90 连续三次「未匹配到候选项，共 0 个候选」。
            // 仅在「共 0 个候选」时重试，候选存在但文本不匹配的情况不重试（那是真实的匹配失败）。
            let mut last_err: Option<StepErr> = None;
            for attempt in 0..4 {
                match run_pick(session, &script).await {
                    Ok(step) => {
                        if attempt > 0 {
                            let mut s = step;
                            let msg = s.matched_text.take().unwrap_or_default();
                            s.matched_text = Some(format!("{msg}（等待候选渲染后第 {} 次尝试成功）", attempt + 1));
                            return Ok(s);
                        }
                        return Ok(step);
                    }
                    Err(e) => {
                        let is_zero_candidates = e.message.contains("共 0 个候选");
                        if !is_zero_candidates || attempt == 3 {
                            return Err(e);
                        }
                        last_err = Some(e);
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
            }
            Err(last_err.unwrap_or_else(|| err("PICK_FAILED", "pick_by_text 执行失败", None)))
        }
        // 探测下拉/列表选项数量：区分「未展开 / 空数据 / 有数据」
        //
        // 这是消除「空态盲区」的核心原语。Agent 打开弹窗后，
        // 一次调用即可知道「科室下拉 0 项」，无需截图。
        "probe_options" => {
            let t = target.ok_or_else(|| {
                err("ELEMENT_NOT_FOUND", "probe_options 缺少 target（下拉输入框或容器选择器）", None)
            })?;
            // 2026-11-30 变更：默认不再自动点击展开。
            //
            // 旧实现在「未展开且无选项」时会调 real_click_by_selector 自动点开，
            // 这使「探测」变成了「操作」——既污染了只读语义（曾因此误入只读白名单），
            // 也让 Agent 无法区分「我点开的」与「本来开着的」。
            // 现改为显式开启：step.value 传 "auto_expand"（或 "true"）时才自动展开，默认纯只读。
            let auto_expand = matches!(value.trim(), "auto_expand" | "true" | "1");

            let script = super::dom_script::build_probe_options_script(t);

            // 第一探：当前状态下有多少选项
            let mut res = eval_once(session, &script).await?;
            let first_count = res.get("option_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let popup_open = res.get("popup_open").and_then(|v| v.as_bool()).unwrap_or(false);

            // 十一期：探测结果落盘（排查下拉识别问题的核心数据）
            diag_dump(
                "probe_options.first",
                &format!("target={t}\n{}", res.to_string()),
            );

            // 仅在显式要求时，才点击展开后再探
            if first_count == 0 && !popup_open && auto_expand {
                let _ = session.real_click_by_selector(t).await;
                tokio::time::sleep(Duration::from_millis(600)).await;
                let res2 = eval_once(session, &script).await?;
                return Ok(probe_result_to_step_ok(&res2, true));
            }

            // 2026-11-30 新增：已展开但候选为 0 时轮询重探。
            //
            // 根因（实测定案）：Vue/Element Plus 下拉是异步渲染，展开动画与选项挂载
            // 需要在下一个宏任务甚至接口返回后才完成。旧实现只探一次，
            // 必然得到 0 候选 —— 实测会话 3847f058 的 seq=86/88/90 连续三次「共 0 个候选」，
            // 到 seq=96 同样的操作却能拿到「共 1 个候选」。
            //
            // 仅在「0 候选」且「非加载中」时重探，正常路径零额外开销。
            let mut reprobe = 0u32;
            if first_count == 0 {
                let loading = res.get("loading").and_then(|v| v.as_bool()).unwrap_or(false);
                if !loading {
                    for _ in 0..6 {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let r = eval_once(session, &script).await?;
                        let c = r.get("option_count").and_then(|v| v.as_u64()).unwrap_or(0);
                        reprobe += 1;
                        res = r;
                        if c > 0 {
                            break;
                        }
                    }
                }
            }

            let mut step = probe_result_to_step_ok(&res, false);
            if reprobe > 0 {
                let suffix = if res.get("option_count").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
                    format!("（等待下拉渲染后重探 {reprobe} 次取得）")
                } else {
                    format!("（重探 {reprobe} 次仍为 0，可判定为真实空数据或未展开）")
                };
                step.matched_text = Some(format!(
                    "{}{}",
                    step.matched_text.unwrap_or_default(),
                    suffix
                ));
            }
            Ok(step)
        }
        // 探测当前界面结构：弹窗 / 表单项 / 按钮可点击性 / 提示消息
        //
        // 这是「看清界面有什么」的核心能力，替代反复截图。
        "probe_page" => {
            let script = super::dom_script::build_probe_page_script();
            let res = eval_once(session, &script).await?;

            // ===== P0 双跑旁路（2026-12-01）=====
            //
            // 目的：在不改变任何现有行为的前提下，用 CDP DOM 域采集一次节点树，
            // 与旧 EXTRACT_TREE_SCRIPT 的结果做横向对比，产出可量化差异数据。
            //
            // 严格约束：
            // - 只在 probe_page 时触发（低频，不影响点击/填值性能）
            // - 任何异常静默吞掉，绝不影响 probe_page 正常返回
            // - 结果只写诊断日志，不进对话（零 token 开销）
            if super::perceive::DUAL_RUN_ENABLED {
                if let Ok(snapshot) = tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    super::perceive::dom_tree::collect_via_cdp(
                        session.cdp(),
                        session.target_session_id(),
                    ),
                )
                .await
                {
                    // 旧方案的元素数量：probe_page 的卡片数 + 表单项数 + 按钮数
                    let legacy_count = ["cards", "forms", "buttons"]
                        .iter()
                        .filter_map(|k| res.get(*k).and_then(|v| v.as_array()))
                        .map(|a| a.len())
                        .sum::<usize>();

                    let report = super::perceive::dual_run::compare(legacy_count, &snapshot);
                    diag_dump(
                        "dual_run.compare",
                        &format!(
                            "[{}]\n{}",
                            super::perceive::dual_run::summary_line(&report),
                            report.render()
                        ),
                    );
                }
            }

            Ok(StepOk {
                matched_text: Some(render_probe_page(&res)),
                candidates: res
                    .get("forms")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len().to_string()),
                fallback: None,
            })
        }
        "assert_text" => {
            let t = target.ok_or_else(|| err("ASSERT_FAILED", "assert_text 缺少 target", None))?;
            // 对整页 body/html 断言必然失败（body 含全部导航文本），
            // 自动收窄到提示容器，避免 Agent 白跑一轮。
            let effective_target = if t.eq_ignore_ascii_case("body") || t.eq_ignore_ascii_case("html") {
                let script = format!(
                    r#"(() => {{
                        const cands = ['[class*="message"]','[class*="alert"]','[class*="notify"]',
                                       '[class*="toast"]','[role="alert"]'];
                        for (const c of cands) {{
                            for (const n of document.querySelectorAll(c)) {{
                                try {{
                                    const r = n.getBoundingClientRect();
                                    const st = window.getComputedStyle(n);
                                    if (r.width > 0 && r.height > 0 && st.display !== 'none'
                                        && st.visibility !== 'hidden' && (n.innerText || '').trim()) {{
                                        return {{ found: true }};
                                    }}
                                }} catch (_) {{}}
                            }}
                        }}
                        return {{ found: false }};
                    }})()"#
                );
                let probe = eval_once(session, &script).await?;
                let found = probe.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
                if !found {
                    return Err(err(
                        "ASSERT_FAILED",
                        format!(
                            "对 body 断言时未找到任何提示容器（期望包含「{value}」）。\
                             当前页面没有可见的 message/alert/toast 提示"
                        ),
                        Some("提示可能已自动消失；建议改用 probe_page 查看当前界面状态".to_string()),
                    ));
                }
                // 收窄到提示容器后，用多选择器联合匹配
                "[class*=\"message\"],[class*=\"alert\"],[class*=\"notify\"],[role=\"alert\"]"
            } else {
                t
            };
            let script = super::dom_script::build_interact_script("assert_text", effective_target, Some(value));
            let res = eval_once(session, &script).await?;
            if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(empty_ok())
            } else {
                Err(err(
                    "ASSERT_FAILED",
                    res.get("error").and_then(|e| e.as_str()).unwrap_or("断言失败").to_string(),
                    None,
                ))
            }
        }
        "assert_text_raw" => {
            let t = target.ok_or_else(|| err("ASSERT_FAILED", "assert_text 缺少 target", None))?;
            let script = super::dom_script::build_interact_script("assert_text", t, Some(value));
            let res = eval_once(session, &script).await?;
            if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(empty_ok())
            } else {
                Err(err(
                    "ASSERT_FAILED",
                    res.get("error").and_then(|e| e.as_str()).unwrap_or("断言失败").to_string(),
                    None,
                ))
            }
        }
        "assert_url" => {
            let script = super::dom_script::build_interact_script("assert_url", "", Some(value));
            let res = eval_once(session, &script).await?;
            if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(empty_ok())
            } else {
                Err(err(
                    "ASSERT_FAILED",
                    res.get("error").and_then(|e| e.as_str()).unwrap_or("URL 断言失败").to_string(),
                    None,
                ))
            }
        }
        // 显式人工暂停点（验证码等无法自动化环节）
        "pause" => Err(StepErr {
            code: "INTERVENTION_REQUIRED".to_string(),
            message: if value.is_empty() {
                "需要人工介入".to_string()
            } else {
                value.to_string()
            },
            hint: Some("请在界面上完成该步骤，然后继续后续操作".to_string()),
        }),
        other => Err(err(
            "STEP_UNSUPPORTED",
            format!("不支持的 op: {other}"),
            Some("可用 op 见 browser_batch 工具说明".to_string()),
        )),
    }
}

/// 选择器等待超时后的诊断分级
///
/// 2026-11-24 实测：Agent 猜 `.el-dialog__wrapper`（Element Plus 2.x 已移除）
/// 白等 10 秒后只得到"未找到目标元素"，不得不截图确认弹窗其实已经渲染。
/// 本函数给出可操作的分级结论，让 Agent 当场自我纠正。
async fn diagnose_selector_timeout(session: &BrowserSession, target: &str) -> String {
    // 诊断脚本：区分「存在但不可见」与「完全不存在」，并列出页面实际存在的近似容器
    //
    // 2026-11-24 二次修订：旧版只 querySelector 取第一个实例，遇到「历史残留的隐藏弹窗排在前面、
    // 真正可见的弹窗排在后面」时，给出「可能被折叠/隐藏，需先触发展开或滚动」的错误指引
    // （弹窗根本没有折叠）。现统计全部实例的可见数，分别给出可操作建议。
    let escaped = target.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let script = format!(
        r#"(() => {{
            const raw = "{escaped}";
            const sel = raw.startsWith('@') ? ('[data-harness-ref="' + raw + '"]') : raw;

            const isVisible = (el) => {{
                try {{
                    const r = el.getBoundingClientRect();
                    if (!(r.width > 0 && r.height > 0)) return false;
                    const st = window.getComputedStyle(el);
                    return st.display !== 'none' && st.visibility !== 'hidden'
                        && st.opacity !== '0' && parseFloat(st.opacity) !== 0;
                }} catch (_) {{ return false; }}
            }};

            // 1. 选择器本身是否合法 + 统计全部实例的可见情况
            let exists = false, visible = false, total = 0, visibleCount = 0, err = '';
            try {{
                const all = document.querySelectorAll(sel);
                total = all.length;
                exists = total > 0;
                for (const n of all) {{
                    if (isVisible(n)) visibleCount++;
                }}
                visible = visibleCount > 0;
            }} catch (e) {{ err = String(e); }}

            // 1.5 可见祖先定位（2026-11-30 四期新增）
            //
            // 实测场景（会话 8bc334cd seq=83）：.yh-select-dropdown__item 匹配到 55 个实例
            // 但全部不可见。模型只知道「有 55 个但都看不见」，完全不知道下一步该点哪里。
            // 这里向上回溯找到第一个可见祖先，给出可直接操作的目标。
            let ancestor = null;
            if (exists && !visible) {{
                try {{
                    const first = document.querySelector(sel);
                    let node = first ? first.parentElement : null;
                    for (let d = 0; d < 8 && node; d++) {{
                        const r = node.getBoundingClientRect();
                        const st = window.getComputedStyle(node);
                        if (r.width > 0 && r.height > 0
                            && st.display !== 'none' && st.visibility !== 'hidden') {{
                            const cls = typeof node.className === 'string'
                                ? node.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
                                : '';
                            const sampleText = (node.innerText || node.textContent || '')
                                .trim().replace(/\s+/g, ' ').slice(0, 80);
                            ancestor = {{
                                tag: node.tagName.toLowerCase(),
                                cls: cls,
                                size: Math.round(r.width) + 'x' + Math.round(r.height),
                                sample_text: sampleText,
                                depth: d + 1
                            }};
                            break;
                        }}
                        node = node.parentElement;
                    }}
                }} catch (_) {{}}
            }}

            // 2. 列出页面上真实存在的"疑似目标容器"，帮助 Agent 找到正确选择器
            const nearPatterns = [
                '.el-overlay', '.el-dialog', '.el-drawer', '[role="dialog"]',
                '.el-select-dropdown', '.el-popper', '.el-message-box',
                '.ant-modal', '.ant-drawer', '.vxe-modal'
            ];
            const near = [];
            for (const p of nearPatterns) {{
                for (const n of document.querySelectorAll(p)) {{
                    try {{
                        const r = n.getBoundingClientRect();
                        const st = window.getComputedStyle(n);
                        if (r.width > 0 && r.height > 0 && st.display !== 'none' && st.visibility !== 'hidden') {{
                            const cls = typeof n.className === 'string' ? n.className.split(/\s+/).filter(Boolean).slice(0, 2).join('.') : '';
                            if (cls && !near.includes('div.' + cls)) near.push('div.' + cls);
                        }}
                    }} catch (_) {{}}
                }}
                if (near.length >= 6) break;
            }}

            return {{ exists: exists, visible: visible, total: total,
                      visible_count: visibleCount, error: err, similar: near,
                      ancestor: ancestor }};
        }})()"#
    );

    match eval_once(session, &script).await {
        Ok(res) => {
            let exists = res.get("exists").and_then(|v| v.as_bool()).unwrap_or(false);
            let visible = res.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
            let total = res.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let visible_count = res.get("visible_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let parse_err = res.get("error").and_then(|v| v.as_str()).unwrap_or("");
            let similar: Vec<String> = res
                .get("similar")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(|x| x.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            // 按「实例总数 / 可见数」三分类：
            //   · 全部不可见      → 才是真的需要滚动/展开
            //   · 存在可见实例    → 命中了误区，引导用 probe_page 或可见实例选择器
            //   · 零匹配          → 选择器本身不对，给出近似容器候选
            let visibility_summary = if total > 0 {
                format!("（匹配 {total} 个实例，其中可见 {visible_count} 个）")
            } else {
                String::new()
            };

            let near_hint = if similar.is_empty() {
                String::new()
            } else {
                format!("；页面当前可用的疑似容器：{}", similar.join(", "))
            };

            if !parse_err.is_empty() {
                format!("【诊断：选择器语法错误】{parse_err}")
            } else if exists && !visible {
                // 全部实例都不可见 —— 这才是「被折叠/隐藏」的真实场景
                let label = if total > 1 {
                    format!("【诊断：container_exists_but_hidden】匹配到 {total} 个实例但全部不可见")
                } else {
                    "【诊断：container_exists_but_hidden】元素存在但不可见".to_string()
                };
                // 可见祖先提示（2026-11-30 四期新增）
                let ancestor_hint = res
                    .get("ancestor")
                    .and_then(|a| {
                        if a.is_null() {
                            return None;
                        }
                        let tag = a.get("tag").and_then(|v| v.as_str()).unwrap_or("");
                        let cls = a.get("cls").and_then(|v| v.as_str()).unwrap_or("");
                        let size = a.get("size").and_then(|v| v.as_str()).unwrap_or("");
                        let sample = a.get("sample_text").and_then(|v| v.as_str()).unwrap_or("");
                        if tag.is_empty() {
                            return None;
                        }
                        let sel = if cls.is_empty() {
                            format!("`{tag}`")
                        } else {
                            format!("`{tag}.{cls}`")
                        };
                        Some(format!(
                            "\n▸ **可见祖先定位**：{sel}（size {size}，含文本「{}」）\n\
                             ▸ 这些元素本身不可见（可能用 transform/虚拟滚动渲染），但其父容器可见。\n\
                             ▸ 建议：① 用 `probe_options` 读取该下拉（宽松模式可读到选项文本）；\n\
                             ▸      ② 或直接 `click` 包含目标文本的父容器内元素，不要用宽泛类名选择器",
                            // DOM sample_text 含中文/emoji，必须按字符边界截断，
                            // 禁止 &sample[..60]（2026-12-03 事故：'）' 占 3 字节，切 60 落在字符内部 panic）
                            crate::text::clip_head(sample, 60).0
                        ))
                    })
                    .unwrap_or_default();
                format!(
                    "{label}{visibility_summary}｜建议：确需操作时先触发展开，或滚动到视口后再试；\
                     若判断本应已显示，请用 probe_page 查看当前可见容器{ancestor_hint}"
                )
            } else if exists && visible_count > 0 {
                // 存在可见实例却仍判定超时 —— 说明判定与诊断口径不一致（尺寸/opacity 边界）
                // 也可能是 wait_for_selector 的轮询脚本命中了另一个隐藏实例。
                format!(
                    "【诊断：multiple_instances_some_visible】{visibility_summary}｜\
                     选择器本身能匹配到可见元素，原先的「不可见」判定命中的是隐藏实例。\
                     请改用 probe_page 查看当前可见弹窗与表单，或直接用可见实例的 @ref 定位"
                )
            } else {
                format!("【诊断：selector_no_match】{near_hint}")
            }
        }
        Err(_) => "【诊断：无法执行诊断脚本（CDP 通道异常）】".to_string(),
    }
}

/// 网络静默窗口推进
///
/// 语义：在途请求数为 0 时开始计时；一旦出现新在途请求立即重置窗口；
/// 静默持续 ≥ quiet_ms 则返回 true（可判定「网络已空闲」）。
///
/// 抽成纯函数是为了不依赖真实浏览器即可验证「0ms 虚假成功」不再复现。
fn advance_quiet_window(
    quiet_since: &mut Option<std::time::Instant>,
    inflight: usize,
    now: std::time::Instant,
    quiet_ms: u64,
) -> bool {
    if inflight > 0 {
        *quiet_since = None;
        return false;
    }
    match *quiet_since {
        None => {
            *quiet_since = Some(now);
            false
        }
        Some(start) => now.duration_since(start) >= Duration::from_millis(quiet_ms),
    }
}

/// 渲染 debug_dropdown 的诊断结果（九期新增）
fn render_debug_dropdown(res: &Value) -> String {
    let mut out = String::from("### 🔬 下拉浮层结构诊断\n");

    let target = res.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let found = res.get("target_found").and_then(|v| v.as_bool()).unwrap_or(false);
    out.push_str(&format!("\n**target**: `{target}` → {}\n", if found { "已定位" } else { "未定位" }));

    // target 祖先链（判断它属于哪个 select 容器）
    let chain: Vec<String> = res
        .get("target_chain")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if !chain.is_empty() {
        out.push_str(&format!("**target 祖先链**: {}\n", chain.join(" ← ")));
    }

    // 浮层清单
    let popups = res.get("popups").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if popups.is_empty() {
        out.push_str("\n**浮层**: 未找到任何浮层节点\n");
    } else {
        out.push_str(&format!("\n**浮层清单**（共 {} 个）:\n", popups.len()));
        for (i, p) in popups.iter().enumerate() {
            let cls = p.get("cls").and_then(|v| v.as_str()).unwrap_or("(no-class)");
            let vis = p.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
            let size = p.get("size").and_then(|v| v.as_str()).unwrap_or("?");
            let cnt = p.get("item_count").and_then(|v| v.as_u64()).unwrap_or(0);
            out.push_str(&format!(
                "- **#{}** `{cls}` ({size}) {}，选项节点 {} 个\n",
                i + 1,
                if vis { "✅可见" } else { "❌不可见" },
                cnt
            ));
            // 列出前几项及其可见性（关键：能看出是否因不可见被过滤）
            if let Some(items) = p.get("items").and_then(|v| v.as_array()) {
                for it in items.iter().take(6) {
                    let t = it.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let iv = it.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
                    let isize = it.get("size").and_then(|v| v.as_str()).unwrap_or("?");
                    out.push_str(&format!(
                        "    - 「{t}」 {} ({isize})\n",
                        if iv { "可见" } else { "**不可见**" }
                    ));
                }
            }
        }
    }

    // 两套解析的候选对比
    let probe_c = res
        .get("probe_options_candidates")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>())
        .unwrap_or_default();
    let pick_c = res
        .get("pick_candidates")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>())
        .unwrap_or_default();
    out.push_str(&format!(
        "\n**probe_options 会选中**: {}\n**pick_* 会选中**: {}\n",
        if probe_c.is_empty() { "(无)".to_string() } else { probe_c.join(" / ") },
        if pick_c.is_empty() { "(无)".to_string() } else { pick_c.join(" / ") }
    ));

    if let Some(d) = res.get("diagnosis").and_then(|v| v.as_str()) {
        out.push_str(&format!("\n**诊断**: {d}\n"));
    }

    out.push_str(
        "\n> 💡 若「选项项」显示**不可见**但 size 非零，说明是可见性判定问题；\
         若 item_count 为 0，说明该浮层的选项用了未覆盖的类名。\n",
    );
    out
}

/// 把 probe_page 的返回值渲染为结构化摘要
fn render_probe_page(res: &Value) -> String {
    let mut out = String::new();

    // 弹窗
    let overlays = res.get("overlays").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if overlays.is_empty() {
        out.push_str("**可见弹窗**: 无\n");
    } else {
        out.push_str("**可见弹窗**:\n");
        for o in &overlays {
            let sel = o.get("selector").and_then(|v| v.as_str()).unwrap_or("");
            let size = o.get("size").and_then(|v| v.as_str()).unwrap_or("");
            let title = o.get("title").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "- `{sel}` ({size}){} \n",
                if title.is_empty() { String::new() } else { format!(" 标题「{title}」") }
            ));
        }
    }

    // 表单项（2026-12-01 十八期：按 scope 分组输出）
    //
    // 实测定案（会话 38af3e9e）：弹窗打开时，弹窗外的查询条件（开始日期/结束日期）
    // 与弹窗内的表单字段（请选择开始时间/请选择结束时间）混在同一列表且名称高度相似，
    // 模型按「开始」模糊匹配时极易挑中弹窗外那两个 → 表现为「点到外部时间条件」。
    //
    // 修复：按 scope 分组渲染，弹窗内优先，弹窗外明确标注「不可操作」。
    let forms = res.get("forms").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if forms.is_empty() {
        out.push_str("**表单项**: 无\n");
    } else {
        let scope_of = |f: &serde_json::Value| -> String {
            f.get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("page")
                .to_string()
        };

        // 收集用于「近名冲突」检测的字段名
        let mut dialog_names: Vec<String> = Vec::new();
        let mut outside_names: Vec<String> = Vec::new();
        for f in forms.iter() {
            let name = f
                .get("label")
                .and_then(|v| v.as_str())
                .or_else(|| f.get("placeholder").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            match scope_of(f).as_str() {
                "dialog" => dialog_names.push(name),
                "outside" => outside_names.push(name),
                _ => {}
            }
        }

        let render_form_line = |f: &serde_json::Value| -> String {
            let tag = f.get("tag").and_then(|v| v.as_str()).unwrap_or("");
            let label = f.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let ph = f.get("placeholder").and_then(|v| v.as_str()).unwrap_or("");
            let val = f.get("value").and_then(|v| v.as_str()).unwrap_or("");
            let disabled = f.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let clickable = f.get("clickable").and_then(|v| v.as_bool()).unwrap_or(true);
            let blocked = f.get("blocked_by").and_then(|v| v.as_str()).unwrap_or("");
            let mut line = format!("- `<{tag}>`");
            if !label.is_empty() {
                line.push_str(&format!(" 标签「{label}」"));
            }
            if !ph.is_empty() {
                line.push_str(&format!(" placeholder=\"{ph}\""));
            }
            if !val.is_empty() {
                line.push_str(&format!(" value=\"{val}\""));
            }
            if disabled {
                line.push_str(" [只读/禁用]");
            }
            if !clickable && !blocked.is_empty() {
                line.push_str(&format!(" ⚠️被 {blocked} 遮挡"));
            }
            line
        };

        // 分组：弹窗内 / 浮层内 / 页面级 / 弹窗外
        let groups: [(&str, &str); 4] = [
            ("dialog", "【弹窗内 · 当前可操作】"),
            ("popup", "【浮层内 · 当前可操作】"),
            ("outside", "【弹窗外 · 被弹窗遮挡，当前不可操作】"),
            ("page", ""),
        ];

        out.push_str(&format!("**表单项** ({} 个):\n", forms.len()));
        let has_dialog_scope = forms.iter().any(|f| scope_of(f) == "dialog");
        for (key, header) in groups.iter() {
            let items: Vec<&serde_json::Value> =
                forms.iter().filter(|f| scope_of(f) == *key).collect();
            if items.is_empty() {
                continue;
            }
            if !header.is_empty() {
                out.push_str(&format!("{header}\n"));
            }
            for f in items.iter().take(20) {
                out.push_str(&render_form_line(f));
                out.push('\n');
            }
        }

        // 近名冲突告警（仅在有弹窗内字段时才提示，避免噪音）
        if has_dialog_scope && !outside_names.is_empty() {
            // 核心词归一：去掉「请选择/请输入」前缀与「时间/日期」后缀
            fn core(s: &str) -> String {
                let mut t = s.trim().to_string();
                for p in ["请选择", "请输入", "请填写", "选择", "输入"] {
                    if let Some(rest) = t.strip_prefix(p) {
                        t = rest.to_string();
                        break;
                    }
                }
                for suf in ["时间", "日期", "时间范围", "日期范围"] {
                    if let Some(rest) = t.strip_suffix(suf) {
                        t = rest.to_string();
                        break;
                    }
                }
                t.trim().to_string()
            }

            let mut conflicts: Vec<(String, String)> = Vec::new();
            for d in dialog_names.iter() {
                for o in outside_names.iter() {
                    let cd = core(d);
                    let co = core(o);
                    if !cd.is_empty() && !co.is_empty() && (cd == co || cd.contains(&co) || co.contains(&cd))
                    {
                        conflicts.push((d.clone(), o.clone()));
                    }
                }
            }
            if !conflicts.is_empty() {
                conflicts.dedup();
                out.push_str("\n> ⚠️ **检测到弹窗内外名称相近的字段，请勿点错**：\n");
                for (d, o) in conflicts.iter().take(4) {
                    out.push_str(&format!(
                        ">   · 弹窗内：「{d}」  ← 操作请用这个\n\
                         >   · 弹窗外：「{o}」  ← 这是页面查询条件，弹窗打开期间不可操作\n"
                    ));
                }
                out.push_str("> 💡 弹窗外的输入框被遮罩覆盖，点了也不会生效，还可能打乱页面状态。\n");
            }
        }
    }

    // 卡片 / 可点击容器（2026-11-30 新增）
    //
    // 这是解决「机构选第一个却点到第三个」的关键：让模型直接看到卡片的**列表顺序与文本**，
    // 不再依赖截图视觉猜测。按 DOM 顺序输出，第一个即视觉第一张。
    let cards = res.get("cards").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if !cards.is_empty() {
        out.push_str(&format!("**可点击卡片/容器** ({} 个，按页面顺序，序号从 1 开始):\n", cards.len()));
        for (i, c) in cards.iter().take(15).enumerate() {
            let text = c.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let cls = c.get("cls").and_then(|v| v.as_str()).unwrap_or("");
            let size = c.get("size").and_then(|v| v.as_str()).unwrap_or("");
            let clickable = c.get("clickable").and_then(|v| v.as_bool()).unwrap_or(true);
            let blocked = c.get("blocked_by").and_then(|v| v.as_str()).unwrap_or("");
            let mut line = format!("- **#{}** 「{text}」", i + 1);
            if !cls.is_empty() {
                line.push_str(&format!(" `.{cls}`"));
            }
            if !size.is_empty() {
                line.push_str(&format!(" ({size})"));
            }
            if !clickable && !blocked.is_empty() {
                line.push_str(&format!(" ⚠️被 {blocked} 遮挡"));
            } else {
                line.push_str(" [可点击]");
            }
            out.push_str(&line);
            out.push('\n');
        }
        out.push_str("> 💡 上述 **#N 编号可直接作为 click 的 target 使用**（如 `{\"op\":\"click\",\"target\":\"#1\"}`）。\n");
        out.push_str("> ⚠️ 请选择**具体条目或按钮**（如机构卡片 #5、登录按钮 #6），切勿选择容器类元素；\n");
        out.push_str("> 编号已按页面 DOM 顺序排列，第 1 个即视觉第一张。若页面跳转或重渲染导致编号失效，请重新 probe_page。\n");
    }

    // 机构选择页专用对照表（2026-11-30 十二期新增，P1-5）
    //
    // 实测定案（会话 266a61fe）：用户在登录后要求「选择第一个机构」，
    // 而 probe_page 只给出 12 个无语义卡片（含整页容器），模型需自行推断哪 4 个是真机构。
    // 这里直接输出「机构名 → 推荐 target」对照表，把推断成本降到零。
    if let Some(op) = res.get("org_page").and_then(|v| v.as_object()) {
        let detected = op.get("detected").and_then(|v| v.as_bool()).unwrap_or(false);
        let orgs = op.get("orgs").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        if detected && !orgs.is_empty() {
            out.push_str("\n### 🏢 机构选择页（已自动识别）\n");
            out.push_str("| 序号 | 机构名称 | 推荐 target（点这个进入该机构） |\n| --- | --- | --- |\n");
            for (i, o) in orgs.iter().enumerate() {
                let name = o.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let r = o.get("ref").and_then(|v| v.as_str()).unwrap_or("");
                let cls = o.get("cls").and_then(|v| v.as_str()).unwrap_or("");
                let btn_ref = o.get("login_btn_ref").and_then(|v| v.as_str()).unwrap_or("");
                let btn_sel = o.get("login_btn_sel").and_then(|v| v.as_str()).unwrap_or("");

                // 推荐优先级（十七期修正）：
                //   ① 卡片内登录按钮的 @eX ref —— 最精确，点到就是那个按钮
                //   ② 卡片内登录按钮的 class+文本限定选择器
                //   ③ 卡片自身的 @eX ref
                //   ④ 卡片 class + 机构名限定（**绝不**用裸 :has-text(机构名)）
                //
                // 实测定案（会话 cbd5e6e1）：旧实现在无 ref 时输出裸 `:has-text('机构名')`，
                // 而该文本同时存在于卡片和其父级 `.yh-row`（含 4 张卡片）中，
                // findTarget 最终选中 `.yh-row`，点其中心 (720,423) 落到第三张「保山市」
                // → 表现为「让选第一个机构，结果进了第三个」。
                let target = if !btn_ref.is_empty() {
                    format!("`{btn_ref}`")
                } else if !btn_sel.is_empty() {
                    format!("`{btn_sel}`")
                } else if !r.is_empty() {
                    format!("`{r}`")
                } else if !cls.is_empty() {
                    format!("`.{cls}:has-text('{name}') .login-tips`")
                } else {
                    format!("`.bs-angency-list:has-text('{name}') .login-tips`")
                };
                out.push_str(&format!("| {} | {} | {} |\n", i + 1, name, target));
            }
            let first_name = orgs
                .first()
                .and_then(|o| o.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            out.push_str(&format!(
                "\n> 💡 「选第一个机构」= 点上表**序号 1** 对应的 target（{first_name}）。\n"
            ));
            out.push_str("> 🚫 **禁止使用裸 `:has-text('机构名')`** —— 该文本同时存在于机构卡片和其父级行容器中，\n");
            out.push_str(">    会命中包含全部机构卡片的行容器；点容器中心会落到布局居中的**其它**机构\n");
            out.push_str(">    （实测表现为「让它选第一个，结果进了第三个」）。请一律使用上表给出的 target。\n");
            out.push_str("> ⚠️ 机构卡片通常需要点「登录」按钮才真正进入；上表已优先给出卡片内登录按钮的选择器。\n");
        }
    }

    // 日期/时间控件主动提示（2026-11-30 十三期新增，P0-2）
    //
    // 实测定案（会话 6e9127f0）：模型在日期控件上连续试探 18 轮、耗尽整轮上下文，
    // 而 set_datetime（五期就实现的原子 op）一次都没被调用。
    // 单纯在 schema 长描述里写「请用 set_datetime」无效 —— 长描述会被淹没。
    // 这里在模型真正看页面结构的时刻，把提示直接推到眼前。
    let date_pickers = res
        .get("date_pickers")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if !date_pickers.is_empty() {
        out.push_str(&format!(
            "\n### 📅 检测到日期/时间控件（{} 个）\n",
            date_pickers.len()
        ));
        for (i, d) in date_pickers.iter().enumerate() {
            let ph = d.get("placeholder").and_then(|v| v.as_str()).unwrap_or("");
            let rf = d.get("ref").and_then(|v| v.as_str()).unwrap_or("");
            let val = d.get("value").and_then(|v| v.as_str()).unwrap_or("");
            let ro = d.get("readonly").and_then(|v| v.as_bool()).unwrap_or(false);
            let target_hint = if !rf.is_empty() {
                format!("`{rf}`")
            } else if !ph.is_empty() {
                format!("`input[placeholder=\"{ph}\"]`")
            } else {
                "（用上面的 @eX ref）".to_string()
            };
            out.push_str(&format!(
                "- **#{}** 「{}」 → target {} {}值=`{}`{}\n",
                i + 1,
                ph,
                target_hint,
                if ro { "[只读] " } else { "" },
                if val.is_empty() { "空" } else { val },
                ""
            ));
        }
        out.push_str("> ⚠️ **这些控件必须用 `set_datetime`**（如 `{\"op\":\"set_datetime\",\"target\":\"上述 target\",\"value\":\"2027-06-01 08:00\"}`）。\n");
        out.push_str("> 🚫 **不要用 fill / press_enter** —— 受控组件会丢弃合成赋值，回读值仍为空；\n");
        out.push_str(">    且在日期控件上按 Enter 会被面板当作「确认」，把值重置为当前时间（实测复现）。\n");
        out.push_str("> ✅ 若 set_datetime 报「值未被组件正确接受」，说明该控件只接受日历点选：先 click 打开面板，probe_page 看面板结构后按格点选。\n");
    }

    // 卡片与操作按钮配对（六期新增）
    //
    // 解决「#6 的登录按钮属于哪个机构」这类歧义：按 DOM 顺序把长文本条目与其后
    // 紧邻的短文本按钮配对，直接输出「机构 1：xxx → 登录按钮 #6」。
    let pairings = res.get("pairings").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if !pairings.is_empty() {
        out.push_str(&format!("**条目前后配对** ({} 组):\n", pairings.len()));
        let mut shared_buttons: Vec<u64> = Vec::new();
        for (i, p) in pairings.iter().take(10).enumerate() {
            let item = p.get("item").and_then(|v| v.as_str()).unwrap_or("");
            let action = p.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let idx = p.get("action_index").and_then(|v| v.as_u64()).unwrap_or(0);
            let item_idx = p.get("item_index").and_then(|v| v.as_u64()).unwrap_or(0);
            let shared = p.get("shared_action").and_then(|v| v.as_bool()).unwrap_or(false);
            if shared && !shared_buttons.contains(&idx) {
                shared_buttons.push(idx);
            }
            let item_no = if item_idx > 0 {
                format!("条目 {}（#{}）", i + 1, item_idx)
            } else {
                format!("条目 {}", i + 1)
            };
            out.push_str(&format!(
                "- **{}**：「{}」→ 操作按钮 #{} 「{}」{}\n",
                item_no,
                item,
                idx,
                action,
                if shared { " ⚠️共用按钮" } else { "" }
            ));
        }
        out.push_str("> 💡 「选第 N 个条目」：优先点该条目自身的 #N（卡片），需点按钮时用配对里的『操作按钮 #M』。\n");
        if !shared_buttons.is_empty() {
            out.push_str(&format!(
                "> ⚠️ 检测到多个条目共用同一操作按钮 {}，可能是页面容器被误判为条目。\
                 此时请以**条目自身的 #N** 为准，不要依赖共用按钮。\n",
                shared_buttons
                    .iter()
                    .map(|v| format!("#{v}"))
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
    }

    // 按钮
    let buttons = res.get("buttons").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if !buttons.is_empty() {
        out.push_str(&format!("**按钮** ({} 个):\n", buttons.len()));
        for b in buttons.iter().take(20) {
            let text = b.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let disabled = b.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let clickable = b.get("clickable").and_then(|v| v.as_bool()).unwrap_or(true);
            let blocked = b.get("blocked_by").and_then(|v| v.as_str()).unwrap_or("");
            let mut line = format!("- 「{text}」");
            if disabled {
                line.push_str(" [disabled，点不动]");
            } else if !clickable {
                line.push_str(&format!(" ⚠️被 {blocked} 遮挡，真实点击会失败"));
            } else {
                line.push_str(" [可点击]");
            }
            out.push_str(&line);
            out.push('\n');
        }
    }

    // 提示
    let notices = res.get("notices").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if !notices.is_empty() {
        out.push_str("**提示消息**:\n");
        for n in notices.iter().take(10) {
            if let Some(s) = n.as_str() {
                out.push_str(&format!("- {s}\n"));
            }
        }
    }

    out.trim_end().to_string()
}

/// 把 probe_options 的 JS 返回值转换成 StepOk，并生成人类可读的 matched_text
///
/// 关键：无论有数据还是空，都返回 Ok（不是失败）。
/// 「空」是业务事实，不是错误——把它表达成明确事实，Agent 才不会去截图求证。
fn probe_result_to_step_ok(res: &Value, expanded_attempted: bool) -> StepOk {
    let count = res.get("option_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let popup_open = res.get("popup_open").and_then(|v| v.as_bool()).unwrap_or(false);
    let loading = res.get("loading").and_then(|v| v.as_bool()).unwrap_or(false);
    let empty_hint = res.get("empty_hint").and_then(|v| v.as_str()).unwrap_or("");
    let source = res.get("source").and_then(|v| v.as_str()).unwrap_or("none");
    let samples: Vec<String> = res
        .get("samples")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.as_str().map(|x| x.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let summary = if loading {
        format!("⏳ 下拉加载中（暂未拿到选项，请稍后重试）；弹出层={popup_open}")
    } else if count > 0 {
        // 关键：把每一项的真实文本列出来，让 Agent 直接照着文本选，
        // 不再靠猜（实测：旧实现只给数量与 10 项样本，Agent 反复盲试 pick_by_text）
        format!(
            "选项 {} 项（来源={source}，弹出层={}）：\n  {}",
            count,
            popup_open,
            samples.join("\n  ")
        )
    } else if !popup_open {
        format!(
            "尚未展开或无可选项（已{}，来源={source}）。提示：可先 click 触发下拉，再 probe_options",
            if expanded_attempted { "尝试点击展开" } else { "检测" }
        )
    } else if !empty_hint.is_empty() {
        format!("下拉已展开但无选项，页面提示「{empty_hint}」→ 属业务空数据，不是选择器问题")
    } else {
        // 2026-11-30 四期：区分「真·空数据」与「选项存在于 DOM 但不可见」
        //
        // 实测（会话 8bc334cd seq=41/49）：下拉明确已展开（截图可见「默认科室」），
        // 但 probe_options 报「选项数为 0 → 属业务空数据」——这个结论是错的，
        // 会把 Agent 引向「以为没数据」的错误方向，进而反复重试。
        if source == "popup_loose" {
            "下拉已展开，选项通过宽松模式读取（部分选项采用虚拟滚动/transform 渲染，\n\
             常规可见性判定会漏掉它们）。若上方文本列表为空，请改用 click 直接点父容器内含目标文字的元素"
                .to_string()
        } else {
            "下拉已展开但常规采集为 0 项。注意：这不一定是空数据——\n\
             本系统选项可能用虚拟滚动渲染导致尺寸为 0。\n\
             建议：① 先 click 触发下拉后再 probe_options；\n\
             ② 若仍为 0，直接 click 含目标文字的元素（如 li:has-text('事假')）"
                .to_string()
        }
    };

    // 浮层 class 提示（六期新增）：采集为 0 时告知模型浮层的真实结构
    let popup_class = res.get("popup_class").and_then(|v| v.as_str()).unwrap_or("");
    let is_select_like = res.get("popup_is_select_like").and_then(|v| v.as_bool()).unwrap_or(false);

    // 七期：区分「找到的浮层不是下拉」与「下拉确实是空的」
    //
    // 实测（会话 94aba16d seq=24）：误把 error-tip 气泡识别成浮层后，
    // 文案说「该浮层可能是空数据」，把模型引向「下拉是空的」这一错误判断。
    // 实际情况是「根本没找到下拉」，需要重新点击触发。
    let summary = if count == 0 && !popup_class.is_empty() && !is_select_like {
        format!(
            "⚠️ **找到的浮层不是下拉列表**（容器 `{popup_class}` 内无可选项节点）。\n\
             ▸ 它可能是校验提示/气泡/tooltip，而非选择框。\n\
             ▸ 真正原因很可能是**下拉尚未展开**。建议：\n\
             \u{20}\u{20}① 先 click 该输入框（如 input[placeholder='请选择科室']）触发展开；\n\
             \u{20}\u{20}② 再 probe_options 重新探测；\n\
             \u{20}\u{20}③ 若 click 后仍无浮层，用 probe_page 看当前页面结构。"
        )
    } else if count == 0 && !popup_class.is_empty() {
        format!(
            "{summary}\n▸ 已识别的浮层容器：`{popup_class}`（内无选项节点）。\n\
             ▸ 该浮层可能是空数据，或选项用了特殊结构。可用 probe_page 查看详情。"
        )
    } else {
        summary
    };

    StepOk {
        matched_text: Some(summary),
        candidates: Some(count.to_string()),
        fallback: None,
    }
}

/// 执行一次 eval 并返回 value
async fn eval_once(session: &BrowserSession, script: &str) -> Result<Value, StepErr> {
    let res = session
        .cdp()
        .send(
            "Runtime.evaluate",
            Some(json!({
                "expression": script,
                "returnByValue": true,
                "awaitPromise": true
            })),
            Some(session.target_session_id()),
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| err("CHANNEL_CLOSED", e, None))?;
    Ok(res
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(json!({})))
}

/// pick_* 系列：执行并解析 matched_text / candidates
async fn run_pick(session: &BrowserSession, script: &str) -> Result<StepOk, StepErr> {
    let res = eval_once(session, script).await?;
    if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
        Ok(StepOk {
            matched_text: res.get("matched_text").and_then(|v| v.as_str()).map(|s| s.to_string()),
            candidates: res
                .get("candidates")
                .and_then(|v| v.as_u64())
                .map(|n| n.to_string()),
            fallback: None,
        })
    } else {
        Err(err(
            "ELEMENT_NOT_FOUND",
            res.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("未匹配到候选项")
                .to_string(),
            Some("弹窗可能未出现；若该账号只有单一机构，可给此步加 optional:true 跳过".to_string()),
        ))
    }
}

/// 把批次结果渲染为 Markdown
pub fn render_outcome(outcome: &BatchOutcome) -> String {
    let mut md = String::new();

    if outcome.ok && outcome.skipped > 0 {
        // 部分完成：所有未跳过的步骤成功，但有步骤被跳过。
        // 实测教训：Agent 看到「✅ 批量操作完成」就认为全流程成功，
        // 而实际结尾的 wait_for_url 断言已被跳过（页面还停在机构选择页）。
        // 这里必须显式降级提示，并列出被跳过的关键步骤。
        md.push_str(&format!(
            "### ⚠️ 批量操作部分完成（{} 步被跳过，结论不可全信）\n\
             - 总步骤: {} | 成功执行: {} | 跳过: {} | 耗时: {}ms\n\n",
            outcome.skipped, outcome.total, outcome.executed, outcome.skipped, outcome.action_ms
        ));
        md.push_str("> ⚠️ **注意**：以下步骤被跳过，其对应的验证目标**未得到确认**，请勿据此判定流程成功：\n");
        for s in outcome.steps.iter().filter(|s| s.skipped) {
            let mut line = format!("> - [{}] `{}`", s.i, s.op);
            if let Some(t) = &s.target {
                line.push_str(&format!(" target=`{t}`"));
            }
            if let Some(d) = &s.desc {
                line.push_str(&format!(" （{d}）"));
            }
            if let Some(e) = &s.error {
                line.push_str(&format!(" — {e}"));
            }
            md.push_str(&line);
            md.push('\n');
        }
        md.push_str("> 建议：用 `browser_get_debug_state` 或 `assert_url` 单独确认当前真实状态后再继续。\n\n");
    } else if outcome.ok {
        md.push_str(&format!(
            "### ✅ 批量操作完成\n- 总步骤: {} | 成功执行: {} | 跳过: {} | 耗时: {}ms\n\n",
            outcome.total, outcome.executed, outcome.skipped, outcome.action_ms
        ));
    } else {
        md.push_str(&format!(
            "### ❌ 批量操作中断（第 {} 步失败）\n- 错误码: `{}`\n- 原因: {}\n",
            outcome.failed_at.unwrap_or(0),
            outcome.code.as_deref().unwrap_or("UNKNOWN"),
            outcome.message.as_deref().unwrap_or("")
        ));
        if let Some(hint) = &outcome.hint {
            md.push_str(&format!("- 建议: {hint}\n"));
        }
        md.push_str(&format!(
            "- 总步骤: {} | 已执行: {} | 跳过: {} | 耗时: {}ms\n\n",
            outcome.total, outcome.executed, outcome.skipped, outcome.action_ms
        ));
    }

    md.push_str("#### 步骤明细\n");
    for s in &outcome.steps {
        let mark = if s.skipped {
            "⏭️"
        } else if s.ok {
            "✅"
        } else {
            "❌"
        };
        let mut line = format!("- {mark} [{}] `{}`", s.i, s.op);
        if let Some(t) = &s.target {
            line.push_str(&format!(" target=`{t}`"));
        }
        if let Some(d) = &s.desc {
            line.push_str(&format!(" （{d}）"));
        }
        if let Some(e) = &s.echo {
            line.push_str(&format!(" value=`{e}`"));
        }
        if let Some(m) = &s.matched_text {
            line.push_str(&format!(" → `{m}`"));
        }
        if let Some(f) = &s.fallback {
            if f == "js_synthetic_warned" {
                line.push_str(" ⚠️[合成点击-可能未生效]");
            } else {
                line.push_str(&format!(" [回退:{f}]"));
            }
        }
        line.push_str(&format!(" {}ms", s.ms));
        if let Some(err) = &s.error {
            line.push_str(&format!(" — {err}"));
        }
        md.push_str(&line);
        md.push('\n');
    }
    md.push('\n');

    if let Some(page) = &outcome.page {
        md.push_str(page);
        md.push('\n');
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_secret_success() {
        let lookup = |k: &str| -> Option<String> {
            if k == "login_pwd" {
                Some("S3cret!".to_string())
            } else {
                None
            }
        };
        let (val, sensitive) = resolve_secret_placeholder("pass=${secret:login_pwd}", &lookup);
        assert_eq!(val, "pass=S3cret!");
        assert!(sensitive);
    }

    #[test]
    fn test_resolve_secret_no_placeholder() {
        let lookup = |_: &str| -> Option<String> { None };
        let (val, sensitive) = resolve_secret_placeholder("admin", &lookup);
        assert_eq!(val, "admin");
        assert!(!sensitive);
    }

    #[test]
    fn test_resolve_secret_missing_keeps_placeholder() {
        let lookup = |_: &str| -> Option<String> { None };
        let (val, sensitive) = resolve_secret_placeholder("${secret:nope}", &lookup);
        assert_eq!(val, "${secret:nope}");
        assert!(!sensitive);
        assert_eq!(has_unresolved_secret(&val), Some("nope".to_string()));
    }

    #[test]
    fn test_resolve_multiple_placeholders() {
        let lookup = |k: &str| -> Option<String> {
            match k {
                "u" => Some("admin".to_string()),
                "p" => Some("pw".to_string()),
                _ => None,
            }
        };
        let (val, sensitive) = resolve_secret_placeholder("${secret:u}:${secret:p}", &lookup);
        assert_eq!(val, "admin:pw");
        assert!(sensitive);
    }

    #[test]
    fn test_has_unresolved_secret_none() {
        assert_eq!(has_unresolved_secret("plain text"), None);
        assert_eq!(has_unresolved_secret("${secret:abc}"), Some("abc".to_string()));
    }

    #[test]
    fn test_batch_looks_like_login_detects_password_fill() {
        let args = json!({"steps": [
            {"op":"fill","target":"input[type=password]","value":"x"}
        ]});
        assert!(batch_looks_like_login(&args));
    }

    #[test]
    fn test_batch_looks_like_login_detects_secret_placeholder() {
        let args = json!({"steps": [
            {"op":"fill","target":"#pwd","value":"${secret:login_pwd}"}
        ]});
        assert!(batch_looks_like_login(&args));
    }

    #[test]
    fn test_batch_looks_like_login_false_for_plain_click() {
        let args = json!({"steps": [{"op":"click","target":"#submit"}]});
        assert!(!batch_looks_like_login(&args));
    }

    #[test]
    fn test_probe_result_reports_empty_as_fact_not_error() {
        // 空下拉：必须明确表达"空数据"，而不是让 Agent 以为出错去截图
        let res = json!({
            "option_count": 0, "popup_open": true, "loading": false,
            "empty_hint": "暂无数据", "source": "popup", "samples": []
        });
        let ok = probe_result_to_step_ok(&res, false);
        let text = ok.matched_text.unwrap();
        assert!(text.contains("空数据"), "应明确标注为空数据: {text}");
        assert!(text.contains("暂无数据"), "应带回页面提示文案: {text}");
    }

    #[test]
    fn test_probe_result_reports_loading_separately() {
        // 加载中不能被误报成空数据
        let res = json!({
            "option_count": 0, "popup_open": true, "loading": true,
            "empty_hint": "", "source": "popup", "samples": []
        });
        let text = probe_result_to_step_ok(&res, false).matched_text.unwrap();
        assert!(text.contains("加载中"), "应区分加载中与空数据: {text}");
    }

    #[test]
    fn test_probe_result_lists_options_when_present() {
        let res = json!({
            "option_count": 2, "popup_open": true, "loading": false,
            "empty_hint": "", "source": "popup", "samples": ["内科", "外科"]
        });
        let ok = probe_result_to_step_ok(&res, false);
        let text = ok.matched_text.unwrap();
        assert!(text.contains("2"), "应给出选项数: {text}");
        assert!(text.contains("内科"), "应带回样本: {text}");
        assert_eq!(ok.candidates.as_deref(), Some("2"));
    }

    #[test]
    fn test_render_outcome_marks_partial_when_steps_skipped() {
        // 复现实测缺陷：ok=true 但结尾断言被跳过，绝不能显示「✅ 完成」
        let outcome = BatchOutcome {
            ok: true,
            total: 3,
            executed: 1,
            skipped: 2,
            action_ms: 100,
            steps: vec![],
            failed_at: None,
            code: None,
            message: None,
            hint: None,
            page: None,
        };
        let md = render_outcome(&outcome);
        assert!(md.contains("部分完成"), "跳步时必须降级提示: {md}");
        assert!(md.contains("不可全信"), "应明确警示结论不可全信: {md}");
        assert!(!md.contains("✅ 批量操作完成"), "不得显示完全成功: {md}");
    }

    #[test]
    fn test_probe_page_script_uses_generic_class_matching() {
        // 关键：探针不能绑定具体 UI 库前缀，否则换 yh-/el-/ant- 就失效
        let s = super::super::dom_script::build_probe_page_script();
        assert!(s.contains("[class*=\"dialog\"]"), "弹窗应通用匹配");
        assert!(s.contains("[class*=\"form-item\"]"), "表单项应通用匹配");
        assert!(s.contains("elementFromPoint"), "按钮需做遮挡检测");
        assert!(s.contains("blocked_by"), "应报告遮挡者");
        assert!(s.contains("notices"), "应收集提示消息");
    }

    #[test]
    fn test_render_probe_page_reports_blocked_button() {
        // 复现实测：保存按钮点不到，探针必须直接指出"被谁挡住"
        let res = json!({
            "url": "http://x/#/a",
            "overlays": [{"selector": "div.yh-dialog", "size": "800x600", "title": "新增"}],
            "forms": [{"tag":"input","label":"事件性质","placeholder":"请选择","value":null,
                       "disabled":false,"clickable":true,"blocked_by":null}],
            "buttons": [
                {"text":"保存","disabled":false,"clickable":false,"blocked_by":"div.loading-mask"},
                {"text":"取消","disabled":false,"clickable":true,"blocked_by":null}
            ],
            "notices": ["[空数据] 暂无数据"]
        });
        let md = render_probe_page(&res);
        assert!(md.contains("div.yh-dialog"), "应列出可见弹窗: {md}");
        assert!(md.contains("事件性质"), "应推断出表单项标签: {md}");
        assert!(md.contains("被 div.loading-mask 遮挡"), "应指出遮挡者: {md}");
        assert!(md.contains("[可点击]"), "应标注可点击按钮: {md}");
        assert!(md.contains("暂无数据"), "应带出提示消息: {md}");
    }

    #[test]
    fn test_render_probe_page_marks_disabled_button() {
        let res = json!({
            "overlays": [], "forms": [], "notices": [],
            "buttons": [{"text":"保存","disabled":true,"clickable":true,"blocked_by":null}]
        });
        let md = render_probe_page(&res);
        assert!(md.contains("disabled"), "应明确标注按钮不可用: {md}");
        assert!(md.contains("点不动"), "应用人类可读措辞: {md}");
    }

    /// 复现「0ms 虚假成功」缺陷：在途请求未归零时，静默窗口必须持续重置，
    /// 不允许一上来就判定 idle。
    #[test]
    fn test_quiet_window_never_idle_while_inflight() {
        let t0 = std::time::Instant::now();
        let mut since = None;
        // 连续 10 次采样都有在途请求，即使跨越静默窗口时长也不能判定 idle
        for i in 0..10u64 {
            let now = t0 + Duration::from_millis(i * 100);
            assert!(
                !advance_quiet_window(&mut since, 2, now, 300),
                "有在途请求时绝不可判定网络空闲（第 {i} 次）"
            );
            assert!(since.is_none(), "在途请求应重置静默窗口");
        }
    }

    #[test]
    fn test_quiet_window_requires_continuous_silence() {
        let t0 = std::time::Instant::now();
        let mut since = None;
        // 第一次空闲：仅记录起点，不判定
        assert!(!advance_quiet_window(&mut since, 0, t0, 300));
        // 100ms 后仍空闲：未满 300ms，不判定
        assert!(!advance_quiet_window(&mut since, 0, t0 + Duration::from_millis(100), 300));
        // 此时插入一个新请求 → 窗口重置
        assert!(!advance_quiet_window(&mut since, 1, t0 + Duration::from_millis(200), 300));
        // 再来空闲：必须重新计时，200ms 后仍不判定
        assert!(!advance_quiet_window(&mut since, 0, t0 + Duration::from_millis(300), 300));
        assert!(!advance_quiet_window(&mut since, 0, t0 + Duration::from_millis(500), 300));
        // 累计静默 ≥ 300ms 才判定 idle
        assert!(advance_quiet_window(&mut since, 0, t0 + Duration::from_millis(600), 300));
    }

    #[test]
    fn test_wait_for_selector_script_prefers_visible_instance() {
        // 复现实测：`.yh-dialog` 有历史隐藏实例排在前面，旧实现直接判「元素不可见」
        let s = super::super::dom_script::build_interact_script("wait_for_selector", "div.yh-dialog", None);
        assert!(s.contains("findBestVisible"), "应走多实例择优: {s}");
        assert!(s.contains("visible_count"), "应回传可见实例数供诊断: {s}");
        assert!(s.contains("个匹配实例均不可见"), "全部不可见时须明示实例数: {s}");
        assert!(
            !s.contains("const el = findTarget(\"div.yh-dialog\")"),
            "不得再只取第一个匹配实例"
        );
    }

    #[test]
    fn test_find_target_js_prefers_visible_among_duplicates() {
        use super::super::dom_script::FIND_TARGET_JS;
        assert!(FIND_TARGET_JS.contains("isVisibleEl"), "定位器应具备可见性判定能力");
        assert!(
            FIND_TARGET_JS.contains("优先返回第一个可见实例"),
            "多实例时应优先可见者而非 DOM 首个"
        );
    }

    #[test]
    fn test_render_outcome_flags_synthetic_click_warning() {
        // 合成点击兜底必须醒目，不能被埋没
        let outcome = BatchOutcome {
            ok: true,
            total: 1,
            executed: 1,
            skipped: 0,
            action_ms: 10,
            steps: vec![StepResult {
                i: 1,
                op: "click".to_string(),
                target: Some("#save".to_string()),
                desc: None,
                ok: true,
                ms: 10,
                echo: None,
                error: None,
                fallback: Some("js_synthetic_warned".to_string()),
                matched_text: None,
                candidates: None,
                skipped: false,
            }],
            failed_at: None,
            code: None,
            message: None,
            hint: None,
            page: None,
        };
        let md = render_outcome(&outcome);
        assert!(md.contains("合成点击-可能未生效"), "应醒目警告: {md}");
    }
}
