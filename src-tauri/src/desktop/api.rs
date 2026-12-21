//! # 工具面：9 个 `desktop_*` 工具的入口实现
//!
//! ## 设计约定（与 `browser` 域对齐，便于模型迁移心智）
//! | 约定 | 理由 |
//! |---|---|
//! | 入参一律**容错解析**（接受 camelCase / snake_case / 数字与字符串互转） | 模型时常混用命名；因字段名小错直接报「缺少参数」会把可用场景挡死 |
//! | 返回统一为**结构化 JSON 字符串** | 与 `browser_*` 的 Markdown 不同：桌面能力矩阵有十几个布尔/数值字段，JSON 让模型能精确引用「为什么某能力不可用」 |
//! | 所有返回**必带 `capability` 区块** | 硬要求：模型必须能看到「为何键盘不可用 / 为何靶点是 child」，否则会反复重试注定失败的操作 |
//! | 高频操作路径（`desktop_batch` / `desktop_screenshot`）用**精简版** `capability` | 实测完整 `capability`+`strategy` 样板固定约 1,021 字符/次，占 `desktop_batch` 单次返回的 32%~47%（会话 0e7c27ad，9 次调用共约 9,189 字符纯样板）。精简版只留 6 个「能不能操作」的字段 + `warnings`，静态信息一律不给；需要全量矩阵时调 `desktop_probe`（返回体里有 `capability_full_from` 指路） |
//! | 失败返回（`err_json`）**永远用完整版** | 失败的首要原因就是「能力不具备」，此时把完整矩阵和错误一起给出，模型才能一次改对 |
//! | 能力缺失一律**明确说「本期未实现/不支持」** | 绝不用假数据兜底（例：UIA 元素枚举本期未实现，就如实标 `implemented: false`） |
//!
//! ## 硬边界（写死在实现里，不靠提示词约束）
//! - 抓图**只有** `PrintWindow(PW_RENDERFULLCONTENT=2)` 一条通道；门禁不过即报错，绝不返回白图。
//! - 鼠标注入**自动**打在探测得出的「客户区面积最大子窗口」，调用方只需给帧内坐标。
//! - 键盘/文本**只有** CDP 通道；无 CDP 时返回 `unsupported`，绝不静默降级到原生通道。
//! - `desktop_close` **只按精确 PID + Job Object** 终止，绝不按进程名通配。
//!
//! ## 坐标系约定（最容易出错的地方）
//! `desktop_screenshot` 抓的是**根窗口整窗**（`whole_window = true`，含标题栏），
//! 因此调用方在帧上量到的 `(x, y)` 是「根窗口左上角为原点」的坐标。
//! 而 `inject::click` 要求「**注入靶点子窗口客户区左上角为原点**」的坐标。
//! 二者不能混用（差一个标题栏+边框+子窗口偏移），故本层统一做一次
//! [`frame_xy_to_target_client`] 换算，并在返回里回显换算前/后的坐标以便核对。

#![cfg(windows)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetForegroundWindow, GetWindowRect, IsWindow,
};

use crate::tools::ToolCtx;

use super::adapter::adapter_name_for;
use super::capture::{self, CaptureOpts};
use super::diag;
use super::hidden_desktop::is_window_alive;
use super::inject::{
    self, unsupported_keyboard_reason, InjectError, KeyboardOpts, MouseOpts,
};
use super::probe::{self, recommend_strategy, Capability, ProbeOpts, Strategy};
use super::session::{
    global_desktop_manager, session_key_from_args, DesktopSession, LaunchSpec,
};

// ───────────────────────── 通用工具函数 ─────────────────────────

/// 从工具上下文取宿主会话 id（无宿主时为 None）
fn host_session_id(ctx: &ToolCtx) -> Option<&str> {
    ctx.host.as_ref().map(|h| h.session_id.as_str())
}

/// 收集**当前轮次**仍在被引用的截图缓存路径（引用保护集合，P0-2）。
///
/// ## 为什么只保护「当前轮次」（seq >= 最后一条 user 消息的 seq）
/// `context::message_stream::assemble_execution_context_with_vision` 装配期只对
/// `is_active_turn`（`m.seq >= last_user_seq`）的工具结果注入 `image_url`，
/// 更早轮次的图片**根本不会再被读盘**。把历史图片也纳入保护会让配额对它们永久失效，
/// 缓存目录只增不减（磁盘风险）。保护当前轮次正好覆盖唯一的读盘窗口。
///
/// ## 失败语义
/// 任何一步失败（无宿主 / DB 不可用 / SQL 失败 / 反序列化异常）都返回 Err，
/// 由 [`sweep_shot_cache_with_protection`] 降级为普通 sweep 并记诊断日志 ——
/// **绝不能因为保护集合取不到就让截图落盘失败**。
fn protected_shot_paths(
    ctx: &ToolCtx,
    session_id: &str,
) -> Result<std::collections::HashSet<PathBuf>, String> {
    use tauri::Manager;
    let app = ctx
        .host
        .as_ref()
        .map(|h| h.app.clone())
        .ok_or_else(|| "无宿主上下文（非 run_once 运行期）".to_string())?;
    let state = app.state::<crate::AppState>();

    state.with_session_db(session_id, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT seq, role, attachments_json FROM messages
                 WHERE session_id = ?1 AND queued = 0
                   AND attachments_json IS NOT NULL AND attachments_json <> ''",
            )
            .map_err(|e| format!("读取附件失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params![session_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("遍历附件失败: {e}"))?;

        let mut collected: Vec<(i64, String)> = Vec::new();
        let mut last_user_seq: i64 = 0;
        for row in rows {
            let (seq, role, att_json) = row.map_err(|e| format!("读取附件行失败: {e}"))?;
            if role == "user" && seq > last_user_seq {
                last_user_seq = seq;
            }
            collected.push((seq, att_json));
        }

        let root_key = crate::paths::app_tmp_root()
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase();
        let mut set = std::collections::HashSet::new();
        for (seq, att_json) in collected {
            if seq < last_user_seq {
                continue;
            }
            // 单条坏 JSON 不该拖垮整个保护集合：跳过即可（保守=少保护一个文件，不是崩溃）
            let atts: Vec<crate::models::Attachment> = match serde_json::from_str(&att_json) {
                Ok(v) => v,
                Err(_) => continue,
            };
            for att in atts {
                if !att.is_image {
                    continue;
                }
                let key = att.path.replace('\\', "/").to_lowercase();
                // 只保护应用 tmp 根内的缓存文件；工作区里的用户附件不归 sweep 管
                if key.starts_with(&root_key) {
                    set.insert(PathBuf::from(&att.path));
                }
            }
        }
        Ok(set)
    })
}

/// 带引用保护的截图缓存回收（**本函数永不失败、绝不阻断落盘**）。
///
/// 取不到引用集合（无宿主 / DB 不可用 / SQL 失败）时退回普通
/// [`crate::paths::sweep_tmp_recursive`] 并记一条诊断日志：宁可让缓存少保护一点，
/// 也绝不能让「截图落盘成功却被清理环节的错误拖垮」。
fn sweep_shot_cache_with_protection(
    ctx: &ToolCtx,
    dir: &Path,
    max_files: usize,
    max_age_hours: u64,
) {
    let sid = match host_session_id(ctx) {
        Some(s) => s,
        None => {
            let _ = crate::paths::sweep_tmp_recursive(dir, max_files, max_age_hours);
            return;
        }
    };
    match protected_shot_paths(ctx, sid) {
        Ok(protected) => {
            let _ = crate::paths::sweep_tmp_recursive_protected(
                dir,
                max_files,
                max_age_hours,
                &protected,
            );
        }
        Err(e) => {
            diag::log(
                "desktop_sweep",
                format!("引用保护集合不可用，降级为普通 sweep（缓存可能误删在用图片）: {e}"),
            );
            let _ = crate::paths::sweep_tmp_recursive(dir, max_files, max_age_hours);
        }
    }
}

/// 向宿主窗口广播桌面会话事件（**fire-and-forget**）。
///
/// 为什么容错：
/// 1. `ctx.host` 为 `None` 是**正常状态**（子会话、非 run_once 期间的命令式调用都没有宿主），
///    此时静默跳过即可，绝不能因为「没地方发通知」而让工具调用失败；
/// 2. emit 本身失败（窗口已销毁 / 序列化异常）也只影响前端能否即时刷新，
///    不影响后端已经真实完成的启动或终止动作 —— 前端还有 `desktop_list_sessions` 兜底探活。
fn emit_to_host(ctx: &ToolCtx, event: &str, payload: Value) {
    use tauri::Emitter;
    if let Some(h) = ctx.host.as_ref() {
        // 忽略返回值：事件只是「通知」，不属于工具调用成败的一部分。
        let _ = h.app.emit(event, payload);
    }
}

/// 容错取字符串（兼容多个别名键）
fn arg_str<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// 容错取 i64（接受数字或数字字符串）
fn arg_i64(args: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(s) = v.as_str() {
                let t = s.trim().trim_start_matches("0x").trim_start_matches("0X");
                if let Ok(n) = t.parse::<i64>() {
                    return Some(n);
                }
                // 十六进制句柄常见于排障输出
                if let Ok(n) = i64::from_str_radix(t, 16) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// 容错取 bool（接受 bool / "true" / 1）
fn arg_bool(args: &Value, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(b) = v.as_bool() {
                return Some(b);
            }
            if let Some(n) = v.as_i64() {
                return Some(n != 0);
            }
            if let Some(s) = v.as_str() {
                let t = s.trim().to_ascii_lowercase();
                if t == "true" || t == "1" || t == "yes" {
                    return Some(true);
                }
                if t == "false" || t == "0" || t == "no" {
                    return Some(false);
                }
            }
        }
    }
    None
}

/// 容错取字符串数组（兼容单字符串）
fn arg_str_vec(args: &Value, keys: &[&str]) -> Vec<String> {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(arr) = v.as_array() {
                return arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect();
            }
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    return vec![s.to_string()];
                }
            }
        }
    }
    Vec::new()
}

/// `capability` 区块（**所有返回值都带它**）
fn capability_json(cap: &Capability) -> Value {
    let mut v = cap.to_json();
    if let Some(o) = v.as_object_mut() {
        // 补两项「模型必须知道」的派生结论：不是新的事实，而是把已有事实翻译成可执行判断，
        // 避免模型自己从 8 个布尔值里推导错。
        o.insert("can_inject_mouse".to_string(), json!(cap.can_inject_mouse()));
        o.insert("can_type_text".to_string(), json!(cap.can_type_text()));
        o.insert(
            "adapter".to_string(),
            json!(adapter_name_for(cap)),
        );
    }
    v
}

/// `strategy` 区块（探测层给出的策略推荐，含必须告知模型的事实性 warnings）
fn strategy_json(s: &Strategy) -> Value {
    json!({
        "capture_channel": s.capture_channel,
        "mouse_enabled": s.mouse_enabled,
        "mouse_channel": s.mouse_channel,
        "keyboard_channel": s.keyboard_channel.as_str(),
        "can_type_text": s.can_type_text,
        "inject_target_kind": s.inject_target.channel_label(),
        "inject_target_hwnd": s.inject_target.hwnd().0 as usize,
        "coordinate_only": s.coordinate_only,
        "warnings": s.warnings,
    })
}

/// `capability` 的**精简版**（只留「现在能不能操作」这一个判断所需的最小事实集）。
///
/// ## 为什么需要精简版（实测数据，会话 0e7c27ad）
/// 完整 `capability` + `strategy` 区块合计约 **1,021 字符/次**，对 `desktop_snapshot`
/// （单次 4 万字符）只占 3%，可忽略；但对 `desktop_batch`（单次均值 2,542 字符）
/// 占 **32%~47%** —— 即 batch 的返回里有近一半是**每次完全相同的样板**。
/// 该会话调了 9 次 `desktop_batch`，光样板就吃掉约 9,189 字符。
/// 而 batch / screenshot 是**高频操作路径**，模型每次真正需要的只是
/// 「鼠标能不能打、文本能不能打、有没有硬约束」这几个不常变的结论。
///
/// ## 保留字段清单与理由（逐条都是「不保留就会让模型做错事」）
/// | 字段 | 不保留的后果 |
/// |---|---|
/// | `can_inject_mouse` | 模型不知道鼠标不可用 → 反复重试注定失败的 click |
/// | `can_type_text` | 无 CDP 时不知道不能打字 → 反复重试 desktop_type（会话已实测：给了这个字段后 0 次重试） |
/// | `mouse_channel` | 排障时无法判断实际走的是哪条注入通道 |
/// | `keyboard_channel` | 粒度比 can_type_text 更细（cdp / unsupported / unknown） |
/// | `inject_target_kind` | root/child 决定注入是否大概率无效（root 实测 diff=0.00%） |
/// | `coordinate_only` | 决定模型该用 label 还是只能目测坐标 |
///
/// 被刻意**丢掉**的静态信息（需要时调 `desktop_probe` / `desktop_snapshot` 拿全量）：
/// `exe_path` / `window_class` / `framework_hint` / `inject_echo_samples` /
/// `uia_descendant_count` / 完整 `inject_target.hwnd/class/area` / `capture_channel` 等。
fn capability_compact_json(cap: &Capability, s: &Strategy) -> Value {
    json!({
        "can_inject_mouse": cap.can_inject_mouse(),
        "can_type_text": cap.can_type_text(),
        "mouse_channel": s.mouse_channel,
        "keyboard_channel": s.keyboard_channel.as_str(),
        "inject_target_kind": s.inject_target.channel_label(),
        "coordinate_only": s.coordinate_only,
    })
}

/// 会话摘要的精简版：只留「这是哪个会话、它是否还活着」。
///
/// 完整 `session.to_json()` 含 `exe` / `desktop_name` / `window_title` /
/// `adapter` / `cdp_port` / `age_ms` 等静态字段，在高频路径上纯属重复。
fn session_brief_json(s: &DesktopSession) -> Value {
    json!({
        "session_key": s.key,
        "pid": s.pid(),
        "alive": s.is_alive(),
    })
}

/// 完整成功信封（内核，纯函数，便于单测对比体积）。
fn ok_envelope_full(
    tool: &str,
    session: Option<Value>,
    cap: Option<&Capability>,
    data: Value,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".to_string(), json!(true));
    obj.insert("tool".to_string(), json!(tool));
    if let Some(sj) = session {
        obj.insert("session".to_string(), sj);
    }
    if let Some(c) = cap {
        obj.insert("capability".to_string(), capability_json(c));
        obj.insert("strategy".to_string(), strategy_json(&recommend_strategy(c)));
    }
    obj.insert("data".to_string(), data);
    obj.insert("diag_log".to_string(), json!(diag::log_path_hint()));
    Value::Object(obj).to_string()
}

/// 精简成功信封（内核，纯函数，便于单测对比体积）。
///
/// 相比完整版丢掉了：完整 `capability`（17 字段）、完整 `strategy`（9 字段）、
/// 完整 `session`、`diag_log` 路径；换回 `capability_full_from` 一行指路，
/// 让模型在**真的需要**全量矩阵时知道该调 `desktop_probe`。
///
/// `warnings` **必须保留**：会话 0e7c27ad 已实测证明它的价值 ——
/// 模型读到「无 CDP → 重试无效」后，0 次尝试 desktop_type / desktop_key。
fn ok_envelope_compact(
    tool: &str,
    session: Option<Value>,
    cap: Option<&Capability>,
    data: Value,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".to_string(), json!(true));
    obj.insert("tool".to_string(), json!(tool));
    if let Some(sj) = session {
        obj.insert("session".to_string(), sj);
    }
    if let Some(c) = cap {
        let st = recommend_strategy(c);
        obj.insert("capability".to_string(), capability_compact_json(c, &st));
        // warnings 是「事实陈述」，不是警告：缺了它模型会做注定失败的重试。
        obj.insert("warnings".to_string(), json!(st.warnings));
    }
    obj.insert("data".to_string(), data);
    // 指路：全量能力矩阵只在 probe/snapshot 返回，别在这里塞一遍。
    obj.insert("capability_full_from".to_string(), json!("desktop_probe"));
    Value::Object(obj).to_string()
}

/// 统一的成功返回结构（**完整版**）。
fn ok_json(tool: &str, session: Option<&DesktopSession>, data: Value) -> String {
    let cap = session.and_then(|s| s.capability().ok());
    ok_envelope_full(
        tool,
        session.map(|s| s.to_json()),
        cap.as_ref(),
        data,
    )
}

/// 高频路径（`desktop_batch` / `desktop_screenshot` / `desktop_snapshot`）使用的**精简版**成功返回。
///
/// ## 为什么 `desktop_snapshot` 也用它（实测推翻旧结论）
/// 旧注释写「`desktop_probe` / `desktop_launch` / `desktop_snapshot` 各 1~3 次/会话，
/// 砍掉矩阵反而迫使模型多调一次工具」—— **实测不成立**：会话 `2c79532a` 里
/// `desktop_snapshot` 被调用 **28 次**，累计 210,043 字符（占全部 tool 结果 61.8%），
/// 其中固定开销 4,442 字符/次，`capability`(673) + `strategy`(349) + 完整 `session`(326)
/// 共 1,348 字符/次 × 28 ≈ **3.8 万字符纯重复样板**（占 snapshot 总体积 18%）。
/// 因此 snapshot 改用它：`capability` 只留 6 个「现在能不能操作」的判断字段 +
/// `warnings` + 一行 `capability_full_from:"desktop_probe"` 指路。
///
/// 仍然**仅** `desktop_probe` / `desktop_launch` 用完整版：它们才是「拿全量能力矩阵」的
/// 权威入口（每个会话各 1~3 次，且 probe 的窗口枚举本身是核心产出）。
fn ok_json_compact(tool: &str, session: Option<&DesktopSession>, data: Value) -> String {
    let cap = session.and_then(|s| s.capability().ok());
    ok_envelope_compact(
        tool,
        session.map(session_brief_json),
        cap.as_ref(),
        data,
    )
}

/// 失败返回：把「已知道的能力矩阵」一并带出去。
///
/// 为什么错误也要带 capability：绝大多数失败原因是「能力不具备」（无 CDP、靶点是 root、
/// UIPI 不匹配），把这些事实和错误一起返回，模型才能一次改对，而不是盲试。
fn err_json(tool: &str, session: Option<&DesktopSession>, msg: impl Into<String>) -> String {
    let cap = session.and_then(|s| s.capability().ok());
    let mut obj = serde_json::Map::new();
    obj.insert("ok".to_string(), json!(false));
    obj.insert("tool".to_string(), json!(tool));
    obj.insert("error".to_string(), json!(msg.into()));
    if let Some(s) = session {
        obj.insert("session".to_string(), s.to_json());
    }
    if let Some(c) = &cap {
        obj.insert("capability".to_string(), capability_json(c));
        obj.insert("strategy".to_string(), strategy_json(&recommend_strategy(c)));
    }
    obj.insert("diag_log".to_string(), json!(diag::log_path_hint()));
    Value::Object(obj).to_string()
}

/// 取活着的会话；不存在时给出**可执行**的修复建议。
fn require_session<'a>(
    tool: &str,
    args: &Value,
    ctx: &ToolCtx,
) -> Result<std::sync::Arc<DesktopSession>, String> {
    let key = session_key_from_args(args, host_session_id(ctx));
    match global_desktop_manager().get_alive(&key) {
        Some(s) => Ok(s),
        None => Err(err_json(
            tool,
            None,
            format!(
                "会话 \"{key}\" 不存在或目标进程已退出。请先调用 desktop_launch 启动目标程序。\
                 （若进程已自行退出，重新 launch 即可；desktop_get_debug_state 可查看上次会话状态）"
            ),
        )),
    }
}

// ───────────────────────── 坐标换算与抓图 ─────────────────────────

/// 把「根窗口整窗帧内坐标」换算为「注入靶点子窗口客户区坐标」。
///
/// 换算链：
/// `帧坐标 (x,y)` → 屏幕坐标 = `根窗口 rect 左上角 + (x,y)`
/// → 靶点客户区坐标 = 屏幕坐标 − `靶点客户区左上角的屏幕坐标`（`ClientToScreen(0,0)`）
///
/// 返回 `(client_x, client_y)`；任一 Win32 调用失败时返回错误（**绝不猜 0**）。
fn frame_xy_to_target_client(
    root: HWND,
    target: HWND,
    x: i32,
    y: i32,
) -> Result<(i32, i32), String> {
    let mut root_rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: root_rect 是栈上有效 RECT；root 由调用方保证是活着的窗口（IsWindow 已校验）。
    unsafe { GetWindowRect(root, &mut root_rect) }
        .map_err(|e| format!("坐标换算失败：GetWindowRect(根窗口) 出错: {e}"))?;

    let mut origin = POINT { x: 0, y: 0 };
    // SAFETY: origin 是栈上有效 POINT，ClientToScreen 原地写入客户区左上角的屏幕坐标。
    // 返回值是 BOOL（不是 Result）：false 表示 target 句柄无效 —— 此时必须报错，
    // 绝不能拿未写入的 (0,0) 去算偏移（那会把点击打到一个完全不相干的位置）。
    let ok = unsafe { ClientToScreen(target, &mut origin) }.as_bool();
    if !ok {
        return Err(
            "坐标换算失败：ClientToScreen(注入靶点) 返回 FALSE（靶点句柄可能已失效）".to_string(),
        );
    }

    Ok(frame_to_client_pure(&root_rect, &origin, x, y))
}

/// 坐标换算的**纯计算部分**（无 Win32 调用，可单测）。
///
/// 抽成纯函数的目的：`click(x,y)` 与 `click(label)` 两条路径必须得到**完全相同**的
/// client 坐标（否则同一点位用 label 点与用坐标点会命中不同像素）。把它们共用同一实现，
/// 并用单测锁死等价性，比在两条路径里各写一遍减法安全得多。
fn frame_to_client_pure(root_rect: &RECT, target_origin: &POINT, x: i32, y: i32) -> (i32, i32) {
    (
        root_rect.left.saturating_add(x).saturating_sub(target_origin.x),
        root_rect.top.saturating_add(y).saturating_sub(target_origin.y),
    )
}

/// 屏幕坐标 → 注入靶点客户区坐标，**含 DPI 往返校验**。
///
/// ## 为什么必须做往返校验（这不是洁癖，是已知的系统性偏移源）
/// 本进程声明了 `PER_MONITOR_AWARE_V2`，而目标窗口的 DPI 感知可能不同。
/// 若两者不一致，`ScreenToClient` 会按**逻辑坐标**解释入参，在 150% 缩放的屏上
/// 产生 1.5 倍系统性偏移；而本机 100% DPI 时误差恰好为 0，**测试环境看不出来**。
/// 因此这里做一次 `ClientToScreen(ScreenToClient(p)) == p` 往返校验：不等即报错，
/// 绝不把「可能整体偏了 1.5 倍」的坐标交给注入层。
fn screen_to_target_client_checked(
    target: HWND,
    screen_x: i32,
    screen_y: i32,
) -> Result<(i32, i32), String> {
    let mut p = POINT {
        x: screen_x,
        y: screen_y,
    };
    // SAFETY: p 是栈上有效 POINT；ScreenToClient 原地写入客户区坐标。
    let ok = unsafe { ScreenToClient(target, &mut p) }.as_bool();
    if !ok {
        return Err(format!(
            "坐标换算失败：ScreenToClient(注入靶点 0x{:X}) 返回 FALSE（句柄可能已失效）",
            target.0 as usize
        ));
    }

    // 往返校验：用客户区坐标反算回屏幕坐标，必须与入参逐值相同
    let mut back = POINT { x: p.x, y: p.y };
    // SAFETY: back 是栈上有效 POINT；ClientToScreen 原地写入屏幕坐标。
    let ok_back = unsafe { ClientToScreen(target, &mut back) }.as_bool();
    if !ok_back {
        return Err(format!(
            "坐标换算失败：往返校验 ClientToScreen(注入靶点 0x{:X}) 返回 FALSE",
            target.0 as usize
        ));
    }
    if back.x != screen_x || back.y != screen_y {
        return Err(format!(
            "坐标换算失败：DPI 往返校验不一致（屏幕 ({screen_x},{screen_y}) → 客户区 ({},{}) → 屏幕 ({},{})）。\
             这说明本进程与目标窗口的 DPI 感知不一致，继续注入会产生系统性偏移，已拒绝。\
             请把 harness 与目标程序放在同一缩放比例的显示器上重试",
            p.x, p.y, back.x, back.y
        ));
    }

    Ok((p.x, p.y))
}

/// BGRA 帧 → PNG 字节（前端与资产中台都吃 PNG）。
fn frame_to_png(frame: &capture::Frame) -> Result<Vec<u8>, String> {
    let expect = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "帧尺寸溢出，拒绝编码".to_string())?;
    if frame.px.len() != expect {
        return Err(format!(
            "帧像素缓冲长度不符（期望 {expect}，实际 {}），拒绝编码",
            frame.px.len()
        ));
    }
    // BGRA → RGBA：DIB 原生通道序是 BGRA，PNG 要求 RGBA，必须换序（A 保留）。
    let mut rgba = Vec::with_capacity(expect);
    for px in frame.px.chunks_exact(4) {
        rgba.push(px[2]);
        rgba.push(px[1]);
        rgba.push(px[0]);
        rgba.push(px[3]);
    }
    let img = image::RgbaImage::from_raw(frame.width, frame.height, rgba)
        .ok_or_else(|| "构造 RgbaImage 失败（尺寸与缓冲不匹配）".to_string())?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("PNG 编码失败: {e}"))?;
    Ok(cursor.into_inner())
}

/// 单帧截图 PNG 的体积上限。
///
/// 为什么必须收紧到 512KB（原 4MB）：
/// - 工具面已不再返回 base64（`include_image:true` 改为落盘 + 返回路径），
///   超大帧对模型毫无价值却要额外付出 PNG 编码与转码（降采样）的 CPU 成本；
/// - 4MB 的原始帧降到 1536 长边后依然是「看不清细节的整屏图」，说明**截取范围错了**
///   ——正确做法是用 `region` 只截关键区域，而不是硬塞一张 4K 全屏。
///
/// 面板（Tauri command）走的是独立入口，其体积约束不受这里影响。
const MAX_PNG_BYTES: usize = 512 * 1024;

/// 抓一帧原始像素（PW2 + 门禁），**不编码**。
///
/// 这是抓图的唯一入口：`include_image:false` 时上层根本不调用它，
/// 因此「不给图」可以真正做到**不抓、不编码、不占 IPC 带宽**，
/// 而不是「生成了再丢掉」——后者既耗时也毫无 token 收益。
///
/// 失败时把门禁的真实统计值原样带出（`non_black_ratio` / `distinct_colors` /
/// `untouched_sentinel_ratio`），因为「白图」与「黑图」的处置方式完全不同。
fn grab_frame(session: &DesktopSession) -> Result<capture::CaptureReport, String> {
    let hwnd = session
        .resolve_hwnd()
        .ok_or_else(|| "会话没有可用窗口句柄（目标可能尚未建窗或已退出）".to_string())?;
    let opts = CaptureOpts::default();
    capture::capture(hwnd, &opts).map_err(|e| {
        format!(
            "抓图失败：{e}\n\
             （硬边界：只允许 PrintWindow(PW_RENDERFULLCONTENT=2) 通道；\
             门禁不过一律报错，不返回白图，也不降级到 PW0/BitBlt）"
        )
    })
}

/// 抓一帧并编码为 PNG，返回 `(png_bytes, CaptureReport)`。
fn grab_png(session: &DesktopSession) -> Result<(Vec<u8>, capture::CaptureReport), String> {
    let report = grab_frame(session)?;
    let png = frame_to_png(&report.frame)?;
    if png.len() > MAX_PNG_BYTES {
        return Err(format!(
            "抓图体积过大（{}KB > {}KB）：请用 region 只截关键区域（推荐），\
             或改用 desktop_snapshot 只看结构（不抓帧、不编码）",
            png.len() / 1024,
            MAX_PNG_BYTES / 1024
        ));
    }
    Ok((png, report))
}

// ───────────────────────── 截图参数化（token 分级） ─────────────────────────

/// 帧内裁剪区域（原点 = 根窗口左上角，与 `UiaElement::frame_bounds` 同一坐标系）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegionRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl RegionRect {
    fn to_json(self) -> Value {
        json!({ "x": self.x, "y": self.y, "w": self.w, "h": self.h })
    }

    fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    /// 与某个帧内矩形是否相交（半开区间语义）。
    fn intersects(self, left: i32, top: i32, r: i32, b: i32) -> bool {
        r > self.x && left < self.right() && b > self.y && top < self.bottom()
    }
}

/// 解析 `region` 入参（纯函数，可单测）。
///
/// 兼容两种写法：`[x, y, w, h]` 数组（推荐）与 `{x, y, w, h}` 对象
/// （模型手写对象更常见，多一种写法就少一次「参数格式错误」的无谓往返）。
///
/// 校验原则：**零/负尺寸一律报错**，不做静默修正 —— 传 `w:0` 的意图必然是错的，
/// 返回空图会让模型误判「界面是空白的」。
fn parse_region(args: &Value) -> Result<Option<RegionRect>, String> {
    let raw = match args.get("region") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };

    let nums: Vec<i64> = if let Some(arr) = raw.as_array() {
        if arr.len() != 4 {
            return Err(format!(
                "`region` 数组必须是 4 个整数 [x, y, w, h]（当前长度 {}）",
                arr.len()
            ));
        }
        arr.iter()
            .map(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    .ok_or_else(|| format!("`region` 含非整数值: {v}"))
            })
            .collect::<Result<Vec<i64>, String>>()?
    } else if raw.is_object() {
        let pick = |k: &str| -> Result<i64, String> {
            raw.get(k)
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .ok_or_else(|| format!("`region` 对象缺少整数字段 `{k}`"))
        };
        vec![pick("x")?, pick("y")?, pick("w")?, pick("h")?]
    } else {
        return Err(
            "`region` 必须是 [x, y, w, h] 数组或 {x, y, w, h} 对象（帧内像素坐标，原点=根窗口左上角）"
                .to_string(),
        );
    };

    // i32 收敛：坐标来自窗口尺寸，超出 i32 的输入必然非法
    let conv = |v: i64, name: &str| -> Result<i32, String> {
        i32::try_from(v).map_err(|_| format!("`region.{name}` = {v} 超出 i32 范围，拒绝"))
    };
    let rect = RegionRect {
        x: conv(nums[0], "x")?,
        y: conv(nums[1], "y")?,
        w: conv(nums[2], "w")?,
        h: conv(nums[3], "h")?,
    };
    if rect.w <= 0 || rect.h <= 0 {
        return Err(format!(
            "`region` 尺寸必须为正数（当前 w={}, h={}）。若要全窗口请直接省略 region",
            rect.w, rect.h
        ));
    }
    if rect.x < 0 || rect.y < 0 {
        return Err(format!(
            "`region` 起点必须为非负帧内坐标（当前 x={}, y={}）",
            rect.x, rect.y
        ));
    }
    Ok(Some(rect))
}

/// 在整帧上裁出 `region`（纯函数，可单测）。
///
/// 越界处理是**容错但不静默**：起点落在帧外直接报错；宽高超出右/下边界时
/// 钳位到帧内并回显 `clipped:true`，因为模型常按「目测大概范围」给值，
/// 硬报错会白白多一轮往返，而静默裁剪又会让调用方误以为拿到了完整区域。
fn crop_frame(
    frame: &capture::Frame,
    region: RegionRect,
) -> Result<(capture::Frame, RegionRect, bool), String> {
    if region.w <= 0 || region.h <= 0 {
        return Err(format!(
            "region 尺寸非法（w={}, h={}），拒绝裁剪",
            region.w, region.h
        ));
    }
    if region.x >= frame.width as i32 || region.y >= frame.height as i32 {
        return Err(format!(
            "region 完全落在帧外（region x={},y={} / 帧 {}x{}），请检查坐标基准\
             （region 用帧内坐标，原点=根窗口左上角）",
            region.x, region.y, frame.width, frame.height
        ));
    }

    let x = region.x.max(0);
    let y = region.y.max(0);
    let w = region.w.min(frame.width as i32 - x);
    let h = region.h.min(frame.height as i32 - y);
    if w <= 0 || h <= 0 {
        return Err(format!(
            "region 裁剪后为空（x={x}, y={y}, w={w}, h={h}），拒绝返回空图"
        ));
    }
    let clipped = w != region.w || h != region.h || x != region.x || y != region.y;

    let row_bytes_full = frame.width as usize * 4;
    let row_bytes = w as usize * 4;
    let mut px = Vec::with_capacity(row_bytes * h as usize);
    for row in 0..h as usize {
        let src_off = (y as usize + row) * row_bytes_full + x as usize * 4;
        px.extend_from_slice(&frame.px[src_off..src_off + row_bytes]);
    }

    Ok((
        capture::Frame {
            width: w as u32,
            height: h as u32,
            px,
        },
        RegionRect { x, y, w, h },
        clipped,
    ))
}

/// 按 `region` 预筛 UIA 元素（纯函数，可单测）。
///
/// 为什么在 `finalize_uia_elements` **之前**做：label 是「本次返回列表内的连续序号」，
/// 若先分配 label 再过滤，模型会看到 1,3,7... 这种空洞（既难引用也像丢数据）。
fn filter_scan_by_region(
    raw: Vec<probe::UiaElement>,
    region: Option<RegionRect>,
) -> Vec<probe::UiaElement> {
    let Some(r) = region else {
        return raw;
    };
    raw.into_iter()
        .filter(|el| {
            let fb = &el.frame_bounds;
            r.intersects(fb.left, fb.top, fb.left.saturating_add(fb.width()), fb.top.saturating_add(fb.height()))
        })
        .collect()
}

/// UIA 元素的序列化详细度（`desktop_snapshot` / `desktop_screenshot` 的 `element_detail` 入参）。
///
/// ## 为什么默认 compact（实测依据，会话 0e7c27ad）
/// `desktop_snapshot` 单次返回 **40,773 字符**（90 条元素），折算**单元素 453~561 字符**。
/// 其中 `bounds` + `frame_bounds`（两组 6 字段矩形，共 12 个数字，其中 8 个可由
/// `left/top/width/height` 互相推导）、空的 `automation_id`/`class_name`、
/// 带 `ControlType.` 前缀的 `control_type` 以及一堆默认 `false` 的布尔，
/// 模型从不据此做决策 —— 它真正要的是「`label` + `name` + `role` + `center` + `enabled`」。
///
/// `full` 保留给**排查**场景（怀疑坐标错位、需要核对屏幕坐标 `bounds` 或 `depth` 时）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ElementDetail {
    Compact,
    Full,
}

impl ElementDetail {
    fn as_str(&self) -> &'static str {
        match self {
            ElementDetail::Compact => "compact",
            ElementDetail::Full => "full",
        }
    }

    fn is_compact(&self) -> bool {
        matches!(self, ElementDetail::Compact)
    }
}

/// 解析 `element_detail`（容错：接受 `elementDetail` / `detail` 别名与任意大小写）。
///
/// 未知值一律按 `compact` 处理（体积优先，且 compact 是信息量足够的安全集），
/// 但会在返回体 `warnings` 里说明「已回退到 compact」，避免模型以为自己拿到了全量。
fn parse_element_detail(args: &Value) -> ElementDetail {
    let raw = arg_str(args, &["element_detail", "elementDetail", "detail"])
        .map(|s| s.trim().to_ascii_lowercase());
    match raw.as_deref() {
        Some("full") | Some("verbose") | Some("all") => ElementDetail::Full,
        _ => ElementDetail::Compact,
    }
}

/// 按详细度序列化元素列表（**唯一**的序列化入口，防止两条路径漂移）。
fn uia_items_json(elements: &[probe::UiaElement], detail: ElementDetail) -> Vec<Value> {
    match detail {
        ElementDetail::Compact => elements.iter().map(|e| e.to_json_compact()).collect(),
        ElementDetail::Full => elements.iter().map(|e| e.to_json()).collect(),
    }
}

/// 坐标说明随模式变化：compact 里没有 `bounds`/`frame_bounds`，绝不能再声称「有这些字段」。
fn coordinate_note_for(detail: ElementDetail) -> &'static str {
    match detail {
        ElementDetail::Compact => {
            "center 的原点是根窗口左上角（与 desktop_screenshot 同坐标系），可直接喂 click(x,y)；\
             用 label 点击时无需自己做任何换算。本次为紧凑模式，未返回 bounds（屏幕坐标）与 \
             frame_bounds 矩形 —— 需要它们请传 element_detail:\"full\""
        }
        ElementDetail::Full => {
            "center / frame_bounds 的原点是根窗口左上角（与 desktop_screenshot 同坐标系）；\
             bounds 是屏幕坐标（原样，供核对）。用 label 点击时无需自己做任何换算。"
        }
    }
}

/// `element_detail` 传了无法识别的值时的提示（已回退 compact，必须让模型知道）。
fn element_detail_invalid_warning(args: &Value) -> Option<String> {
    let raw = arg_str(args, &["element_detail", "elementDetail", "detail"])?;
    let norm = raw.trim().to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "compact" | "full" | "verbose" | "all"
    ) {
        return None;
    }
    Some(format!(
        "element_detail=\"{raw}\" 不是可识别的取值（只支持 \"compact\" 或 \"full\"），\
         已按默认的 compact 返回。需要完整字段请传 element_detail:\"full\""
    ))
}

/// 写进返回体的模式提示（模型只读上一次返回体，字段说明必须落在这里）。
fn element_detail_note(detail: ElementDetail) -> &'static str {
    match detail {
        ElementDetail::Compact => {
            "当前为紧凑模式（默认）：每条元素只返回 label/name/role/center/enabled 等关键字段，\
             offscreen/is_invokable/in_title_bar 仅在为 true 时出现，automation_id/class_name 仅在非空时出现。\
             如需完整字段（bounds/屏幕坐标、frame_bounds 矩形、depth、is_keyboard_focusable）请传 element_detail:\"full\""
        }
        ElementDetail::Full => {
            "当前为完整模式（element_detail:\"full\"）：每条元素返回全部字段（含 bounds 屏幕坐标、\
             frame_bounds 帧内矩形、depth、is_keyboard_focusable 等）。本模式体积约为紧凑模式的 2 倍，\
             仅建议在排查坐标/结构问题时使用；日常点击用默认的 element_detail:\"compact\" 即可"
        }
    }
}

/// 说明被去重省略时的短提示（体积从 389 字符降到约 40 字符）。
///
/// 必须留一行：否则模型看到 `uia_elements` 里既没有 `detail_note` 也没有
/// `coordinate_note`，会误以为「工具坏了 / 字段没实现」，而不是「上次已给过」。
const SNAPSHOT_NOTES_OMITTED: &str =
    "detail_note / coordinate_note 与上次相同（element_detail 模式未变），已省略；切换模式会重新返回";

/// 选中状态字段（`is_selected` / `toggle_state`）的语义说明。
///
/// ## 为什么这段话**必须**出现（实测依据，会话 f965d107）
/// 同一份返回体里会同时存在「`is_selected: false`」（radio 组里未选中的那个）与
/// 「`is_selected` 键根本不存在」（不支持 SelectionItemPattern 的控件）。模型极易把
/// 「缺失」读成「未选中」——那会让它继续截图去确认，本次修复就白做了。所以必须
/// **逐字**说清三态语义：
/// - 键缺失 = 该控件**不支持选中概念**；
/// - `false` = 支持选中，且**当前未选中**；
/// - `true` = 支持选中，且**当前选中**。
///
/// 说明同时点出「radio/tab/menuitem/checkbox 即使未选中也会给 false」这一特例，
/// 否则模型会以为 `false` 只在少数场景出现。
const SELECTION_NOTE: &str = "is_selected / toggle_state 是**三态**字段：键缺失 = 该控件不支持选中\
     语义（不是「未选中」）；is_selected:false = 支持选中但当前未选中；is_selected:true = 当前选中。\
     radio/tab/menuitem/checkbox 四类即使未选中也会显式给 false（同组互斥，可与 true 那条直接对比）。\
     toggle_state 取值 On/Off/Indeterminate，仅在支持 TogglePattern 的控件上出现。\
     需要看「字段存在但为 null」的完整三态请传 element_detail:\"full\"";

/// `desktop_snapshot` 返回体 `data` 的**纯构造**（无 Win32、无锁、可穷举单测）。
///
/// ## 为什么抽成纯函数
/// 体积治理的四条规则（windows 按需 / 说明按指纹去重 / 字段唯一 / label_semantics 恒在）
/// 必须在**不启动真实窗口**的前提下可断言，否则只能靠 `#[ignore]` 的真机测试，回归成本极高。
///
/// ## 参数说明（体积相关项）
/// - `window_items`：`None` = 默认（非 debug）**不返回窗口列表**，只留 `window_count` /
///   `window_title`。实测这份列表固定 1,777 字符，且**不随 `max_elements` 变化** ——
///   这正是历史会话里 `max_elements:1`（4,551 字符）反而比 `max_elements:6`（3,934）更大的原因，
///   模型连试 10 档 max_elements 都压不下去。
/// - `full_notes`：`false` = `detail_note` / `coordinate_note` 与上次同模式，省略。
///   **`label_semantics` 不受此开关影响（护栏，见下方注释）。**
#[allow(clippy::too_many_arguments)]
fn snapshot_data_json(
    window_title: &str,
    window_count: usize,
    window_items: Option<Vec<Value>>,
    root_hwnd: usize,
    root_rect: Value,
    inject_target: Value,
    element_detail: ElementDetail,
    element_json: Vec<Value>,
    descendant_count: usize,
    named_count: usize,
    raw_count: usize,
    include_title_bar: bool,
    max_elements: usize,
    a11y_forced: bool,
    uia_available: bool,
    uia_names_usable: bool,
    full_notes: bool,
    warnings: Vec<String>,
    framework_hint: &str,
    capture_channel: &str,
) -> Value {
    let count = element_json.len();
    let mut uia = serde_json::Map::new();
    uia.insert("implemented".to_string(), json!(true));
    uia.insert("detail".to_string(), json!(element_detail.as_str()));
    // ⚠️ 护栏：`label_semantics` 必须**无条件、逐字**返回。
    // 历史会话 0e7c27ad 出现过「region label 不 rebind → click 静默打偏成 no_widget_at_point」，
    // 模型完全无法从返回体看出错配，这段话是**唯一的提示来源**；一旦按需省略就会重现事故。
    uia.insert(
        "label_semantics".to_string(),
        json!(probe::label_semantics_text(false)),
    );
    if full_notes {
        uia.insert(
            "detail_note".to_string(),
            json!(element_detail_note(element_detail)),
        );
        uia.insert(
            "coordinate_note".to_string(),
            json!(coordinate_note_for(element_detail)),
        );
        // 选中状态的**三态语义**必须随说明一起返回：否则模型会把「键缺失」读成「未选中」
        uia.insert("selection_note".to_string(), json!(SELECTION_NOTE));
    } else {
        uia.insert("notes_omitted".to_string(), json!(SNAPSHOT_NOTES_OMITTED));
    }
    // 元素条数只在这里出现一次（`count`）：它逻辑上属于「这份元素列表」的元信息。
    uia.insert("count".to_string(), json!(count));
    uia.insert("descendant_count".to_string(), json!(descendant_count));
    uia.insert("named_count".to_string(), json!(named_count));
    uia.insert("raw_element_count".to_string(), json!(raw_count));
    uia.insert("include_title_bar".to_string(), json!(include_title_bar));
    uia.insert("max_elements".to_string(), json!(max_elements));
    uia.insert("uia_available".to_string(), json!(uia_available));
    uia.insert(
        "snapshot_ttl_ms".to_string(),
        json!(probe::UIA_SNAPSHOT_MAX_AGE.as_millis() as u64),
    );
    uia.insert(
        "label_source".to_string(),
        json!(probe::LabelSource::Snapshot.as_str()),
    );
    uia.insert("warnings".to_string(), json!(warnings));
    uia.insert("items".to_string(), json!(element_json));

    let mut data = serde_json::Map::new();
    data.insert("window_title".to_string(), json!(window_title));
    data.insert("window_count".to_string(), json!(window_count));
    if let Some(items) = window_items {
        data.insert("windows".to_string(), json!(items));
    }
    data.insert("root_hwnd".to_string(), json!(root_hwnd));
    data.insert("root_rect".to_string(), root_rect);
    data.insert("inject_target".to_string(), inject_target);
    data.insert("uia_elements".to_string(), Value::Object(uia));
    data.insert("framework_hint".to_string(), json!(framework_hint));
    data.insert("capture_channel".to_string(), json!(capture_channel));
    // ── 能力相关字段：**每个信息在返回体中只出现一次**，位置统一在 `data` 顶层
    //（模型按顺序读，顶层一定先读到；放进 `uia_elements` 内是纯重复）
    data.insert("a11y_force_enabled".to_string(), json!(a11y_forced));
    data.insert("uia_names_usable".to_string(), json!(uia_names_usable));
    // 「元素锚点可用」优先于「名字可用」：有 label 就能精确点，不必依赖 name
    data.insert("coordinate_only".to_string(), json!(count == 0));
    Value::Object(data)
}

/// `desktop_screenshot` 的解析后策略（先算清再执行，便于单测与错误前置）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScreenshotPlan {
    use_ui_tree: bool,
    include_image: bool,
    region: Option<RegionRect>,
    max_elements: usize,
    include_title_bar: bool,
    save: bool,
    element_detail: ElementDetail,
}

/// 解析并**校验**截图参数组合（纯函数，可单测）。
///
/// ## 职责分离（本轮改动的核心理由，实测依据不是推测）
/// 会话 1912c78e 实测：`desktop_screenshot` 12 次 / 71,240 字符（**37.3%**）、
/// `desktop_snapshot` 11 次 / 58,263 字符（**30.5%**），两者合计 **67.8%** 的上下文
/// 都花在「同一份元素树被取了两遍」上。根因是旧默认 `use_ui_tree=true`：
/// 12 次 screenshot 里有 **11 次显式传了 `include_image:true`** —— 模型真正要的是**画面**，
/// 却被默认值强行拖回一大坨元素树（单次 4,586~8,842 字符），它只好反复调小
/// `max_elements`（10 种不同取值）来压体积。
/// 因此默认值反转为 **`use_ui_tree=false`**：
/// - 看**结构** → `desktop_snapshot`（元素树唯一权威来源，也是 label 的颁发者）；
/// - 看**画面** → `desktop_screenshot` + `include_image:true`（落盘 + `saved_path`）；
/// - 确实要「画面 + 结构」一次性拿 → 显式传 `use_ui_tree:true`。
///
/// ## 三元语义（`use_ui_tree` / `include_image` / `save`）
/// - **只要画面（默认路径）**：`{ include_image:true }` → `use_ui_tree=false, save=true`。
///   工具面**不再返回 base64**（那一串 65,499 字符的 base64 被当普通文本塞进上下文，
///   实测把单会话 prompt 从 8,775 顶到 618,216）；改为落盘并返回 `saved_path` +
///   `view_hint`（指引模型用 `recognize_image(path=...)` 走多模态通道看图，
///   单图约 671 token，而 base64 折合 43,900 token，差 65 倍）。
/// - **只要结构**：`{ use_ui_tree:true }` → 零抓帧零编码；
///   但更省的做法是直接用 `desktop_snapshot`（同一份树，语义更明确）。
/// - **两者都要**：`{ use_ui_tree:true, include_image:true }`。
///
/// ## 硬校验（每条都对应一个「返回体什么都没有 / 模型拿不到东西」的陷阱）
/// 1. `use_ui_tree:false` 且 `include_image:false` → 无任何有效返回，必须报错。
///    ⚠️ 这正是**不传任何参数**时的组合，所以「空调用」现在会被明确拒绝，
///    而不是返回 `ok:true` + 空体；
/// 2. `save:false` 显式传入且 `include_image:true` → 报错：`include_image:true` 隐含落盘，
///    否则模型拿不到路径也就无从看图；只想看结构就别传 `include_image`；
/// 3. `save:true` 但 `include_image:false` → 没有图可落盘，必须报错（不能静默忽略）。
fn plan_screenshot(args: &Value) -> Result<ScreenshotPlan, String> {
    // 默认值：**默认不给元素树**。元素树归 desktop_snapshot（唯一权威来源），
    // 见上方「职责分离」的 67.8% 实测依据。
    let use_ui_tree = arg_bool(args, &["use_ui_tree", "useUiTree", "ui_tree"]).unwrap_or(false);
    let include_image = arg_bool(args, &["include_image", "includeImage"]).unwrap_or(false);
    let region = parse_region(args)?;
    let max_elements = arg_i64(args, &["max_elements", "maxElements", "limit"])
        .unwrap_or(probe::UIA_DEFAULT_MAX_ELEMENTS as i64)
        .clamp(1, probe::UIA_ELEMENT_LIMIT as i64) as usize;
    let include_title_bar = arg_bool(args, &["include_title_bar", "includeTitleBar"]).unwrap_or(false);
    let save_arg = arg_bool(args, &["save", "save_file"]);
    let element_detail = parse_element_detail(args);

    if !use_ui_tree && !include_image {
        return Err(
            "参数组合无效：本次调用什么都没要（use_ui_tree 与 include_image 均为 false），\
             返回体将为空。两条出路 —— ① 要看界面结构请直接用 `desktop_snapshot`\
             （更快，且它是元素树的唯一权威来源，label 也由它颁发）；确实要在本工具里附带\
             元素树则显式传 use_ui_tree:true；② 要看画面请传 include_image:true\
             （会自动落盘并返回 image.saved_path）。两者都要则两个都传 true"
                .to_string(),
        );
    }
    if include_image && save_arg == Some(false) {
        return Err(
            "参数组合无效：include_image:true 必须落盘（工具面已不再返回 base64，\
             模型只能通过落盘路径 + recognize_image 看图）；不传 save 即可，它会自动为 true。\
             若只想看结构请勿传 include_image（默认的 desktop_snapshot 就够）"
                .to_string(),
        );
    }
    if save_arg == Some(true) && !include_image {
        return Err(
            "参数组合无效：save=true 需要 include_image=true（没有生成图片就没有可落盘的文件）。\
             如需落盘 PNG 请显式传 include_image:true（save 会自动开启，无需再传）"
                .to_string(),
        );
    }
    // include_image:true 隐含落盘：模型必须拿到路径才能看图
    let save = include_image || save_arg.unwrap_or(false);
    Ok(ScreenshotPlan {
        use_ui_tree,
        include_image,
        region,
        max_elements,
        include_title_bar,
        save,
        element_detail,
    })
}

// ───────────────────────── 1. desktop_probe ─────────────────────────

/// `desktop_probe`：能力探测（只读）。
///
/// 两种用法：
/// 1. 有活动会话 → 探测该会话（最常用）；
/// 2. 显式给 `pid` + `hwnd` → 探测任意窗口（用于排障「不是本工具启动的程序」）。
pub async fn desktop_probe(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_probe";

    // 路径 2：显式 pid + hwnd（不依赖会话）
    let explicit_pid = arg_i64(args, &["pid"]).map(|v| v as u32);
    let explicit_hwnd = arg_i64(args, &["hwnd", "window", "handle"]).map(|v| v as usize);
    if let (Some(pid), Some(h)) = (explicit_pid, explicit_hwnd) {
        let hwnd = HWND(h as *mut core::ffi::c_void);
        // SAFETY: IsWindow 只读内核对象状态，对任意句柄值都安全。
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Err(err_json(
                TOOL,
                None,
                format!("探测失败：hwnd=0x{h:X} 不是有效窗口（可能已关闭）"),
            ));
        }
        let cdp_port = arg_i64(args, &["cdp_port", "cdpPort"]).map(|v| v as u16);
        let opts = ProbeOpts {
            cdp_port,
            skip_cache: arg_bool(args, &["skip_cache", "skipCache"]).unwrap_or(false),
        };
        let cap = probe::probe(pid, hwnd, &opts)
            .map_err(|e| err_json(TOOL, None, e))?;
        let data = json!({
            "source": "explicit_pid_hwnd",
            "note": "本次探测未经过 desktop_launch，cdp_port 由入参给出；\
                     若目标启动时未附加 --remote-debugging-port，则 keyboard_channel 必然为 unsupported",
        });
        return Ok(ok_json(TOOL, None, json!({ "capability": capability_json(&cap), "meta": data })));
    }

    // 路径 1：活动会话
    let session = require_session(TOOL, args, ctx)?;
    let skip_cache = arg_bool(args, &["skip_cache", "skipCache"]).unwrap_or(false);
    let cap = session
        .refresh_capability(skip_cache)
        .map_err(|e| err_json(TOOL, Some(&session), e))?;
    Ok(ok_json(
        TOOL,
        Some(&session),
        json!({
            "source": "session",
            "capability": capability_json(&cap),
        }),
    ))
}

// ───────────────────────── 2. desktop_launch ─────────────────────────

/// `desktop_launch`：在隐藏桌面上启动目标程序（写操作）。
pub async fn desktop_launch(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_launch";
    let key = session_key_from_args(args, host_session_id(ctx));

    // 幂等：同 key 已有活会话时默认直接复用（避免模型重复 launch 产生一堆隐藏桌面）
    let restart = arg_bool(args, &["restart", "force"]).unwrap_or(false);
    if !restart {
        if let Some(existing) = global_desktop_manager().get_alive(&key) {
            let cap = existing.capability().ok();
            let mut data = json!({
                "reused": true,
                "message": "该会话已存在活动实例，已直接复用（如需重启请传 restart: true）",
            });
            if let Some(c) = cap {
                data["capability"] = capability_json(&c);
            }
            return Ok(ok_json(TOOL, Some(&existing), data));
        }
    } else {
        global_desktop_manager().close(&key);
    }

    let exe_raw = arg_str(args, &["exe", "path", "program", "executable"])
        .ok_or_else(|| {
            err_json(
                TOOL,
                None,
                "缺少必填参数 `exe`：目标程序可执行文件的完整路径（如 C:/Apps/Foo/Foo.exe）",
            )
        })?
        .to_string();
    let exe = PathBuf::from(&exe_raw);

    // 相对路径按工作区解析：模型常只给相对名（如 ./target/debug/app.exe）
    let exe = if exe.is_absolute() {
        exe
    } else {
        ctx.workspace.join(&exe)
    };

    let cwd = arg_str(args, &["cwd", "workdir", "working_dir"]).map(|p| {
        let pb = PathBuf::from(p);
        if pb.is_absolute() {
            pb
        } else {
            ctx.workspace.join(pb)
        }
    });

    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(obj) = args.get("env").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let val = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            env.push((k.clone(), val));
        }
    }

    // ── 启动安全校验（fail-closed，必须在进程创建之前） ──
    // 硬拒绝清单拦住终端/注册表/系统管理类程序：驱动它们等于把整机控制权交出去，
    // 可绕过全部命令与文件审批。白名单一旦非空即 fail-closed，拼错一律拒绝而非放行。
    let allowlist: Option<Vec<String>> = args
        .get("allowed_apps")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect::<Vec<String>>()
        });
    let exe_for_check = exe.to_string_lossy().to_string();
    let decision = super::policy::check_launch_allowed(&exe_for_check, allowlist.as_deref());
    if let super::policy::LaunchDecision::Deny(reason) = decision {
        return Err(err_json(TOOL, None, reason));
    }

    let cdp_port = arg_i64(args, &["cdp_port", "cdpPort", "debug_port", "debugPort"])
        .map(|v| v as u16);
    // 是否强制开启可访问性树（默认 true）。仅对 Chromium/Electron 真正追加 flag；
    // 非 Chromium 加未知参数收益为零、风险是启动失败，故由适配层按框架判定。
    let want_a11y = arg_bool(args, &["a11y", "force_a11y", "forceA11y", "accessibility"])
        .unwrap_or(true);
    let window_timeout_ms = arg_i64(args, &["window_timeout_ms", "windowTimeoutMs", "timeout_ms"])
        .unwrap_or(8000)
        .clamp(500, 60_000) as u64;

    let spec = LaunchSpec {
        key: key.clone(),
        exe,
        args: arg_str_vec(args, &["args", "arguments", "argv"]),
        cwd,
        env,
        cdp_port,
        want_a11y,
        window_timeout_ms,
    };

    let session = match DesktopSession::launch(spec) {
        Ok(s) => std::sync::Arc::new(s),
        Err(e) => {
            // 启动失败最常见的新增原因是「追加了程序不认的命令行参数」。
            // 必须把 a11y 这条退路直接写进错误里，否则模型只会反复重试同样的启动。
            let hint = if want_a11y {
                "\n提示：a11y 默认开启（对 Chromium/Electron 会自动追加 --force-renderer-accessibility）。\
                 若目标程序因不认识该参数而启动失败，请改用 a11y:false 重试。"
            } else {
                ""
            };
            return Err(err_json(TOOL, None, format!("{e}{hint}")));
        }
    };

    // 首次探测：拿到能力矩阵（失败不算启动失败 —— 窗口可能延迟建窗）
    let cap_result = session.refresh_capability(true);

    // 同 key 的旧会话（若存在）必须在插入后收掉，否则会残留一个隐藏桌面 + 一个进程树
    let old = global_desktop_manager().insert(session.clone());
    if let Some(old) = old {
        if !std::sync::Arc::ptr_eq(&old, &session) {
            diag::log(TOOL, format!("同 key 旧会话已被替换，显式回收 key={key}"));
            let _ = old.terminate_process();
            drop(old);
        }
    }

    let mut data = json!({
        "reused": false,
        "capability_ready": cap_result.is_ok(),
    });
    match &cap_result {
        Ok(c) => {
            data["capability"] = capability_json(c);
            data["strategy"] = strategy_json(&recommend_strategy(c));
        }
        Err(e) => {
            data["capability_error"] = json!(e);
            data["capability_note"] = json!(
                "启动成功但能力探测失败（通常是因为窗口尚未创建）。\
                 可稍后调用 desktop_probe 重试；期间不要假设键盘可用。"
            );
        }
    }
    // 启动期事实：CDP 端口是否真的附加（决定键盘通路是否存在）
    data["cdp_port"] = json!(session.cdp_port());
    data["keyboard_available"] = json!(session.cdp_port().is_some());
    // 启动期事实：a11y flag 是否真的被追加（决定 UIA 元素枚举能否拿到真树）
    data["a11y_forced"] = json!(session.a11y_forced());
    data["a11y_note"] = json!(if session.a11y_forced() {
        "已追加 --force-renderer-accessibility：UIA 元素枚举可用（实测 400+ 元素）。\
         后续请优先用 desktop_snapshot 拿 label，再用 desktop_batch 以 label 点击。"
    } else {
        "未追加 --force-renderer-accessibility：若目标是 Chromium/Electron，\
         UIA 元素枚举将只有十几个外壳节点（最小化/最大化/关闭/文档根）。\
         这不是「界面没有控件」，而是 a11y 树未激活 —— 需用 a11y:true 重新启动该程序。"
    });

    // 会话启动事件：前端据此自动打开/切换到本会话的实时画面。
    // 放在「全部字段已就绪、即将返回成功」的位置，保证前端收到的载荷与工具返回一致。
    emit_to_host(
        ctx,
        "desktop:session_started",
        json!({
            "session_key": session.key,
            "pid": session.pid(),
            "window_title": session.window_title(),
            "desktop_name": session.desktop_name(),
        }),
    );

    Ok(ok_json(TOOL, Some(&session), data))
}

// ───────────────────────── 3. desktop_snapshot ─────────────────────────

/// `desktop_snapshot`：窗口结构 + UIA 元素列表 + 能力矩阵（只读）。
///
/// ## 为什么这个工具是「元素锚点点击」的入口
/// 它是一次**带缓存的枚举**：返回 `label` 列表的同时把结果写进会话缓存，
/// 后续 `desktop_batch(click label=N)` 直接引用该缓存（含 30s stale 检测）。
/// 这样模型不必再从截图里目测像素坐标。
pub async fn desktop_snapshot(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_snapshot";
    let session = require_session(TOOL, args, ctx)?;
    let cap = session
        .capability()
        .map_err(|e| err_json(TOOL, Some(&session), e))?;

    // 入参：元素条数上限（默认 80，钳到 [1, 400]）与是否包含标题栏条带元素
    let max_elements = arg_i64(args, &["max_elements", "maxElements", "limit"])
        .unwrap_or(probe::UIA_DEFAULT_MAX_ELEMENTS as i64)
        .clamp(1, probe::UIA_ELEMENT_LIMIT as i64) as usize;
    let include_title_bar = arg_bool(args, &["include_title_bar", "includeTitleBar"])
        .unwrap_or(false);
    // 元素序列化详细度：默认 compact（单元素 453~561 字符 → 只留模型真正读的字段）
    let element_detail = parse_element_detail(args);
    // 窗口列表默认**不返回**（`debug:true` 才返回）：这份列表实测固定 1,777 字符，
    // 且完全不随 `max_elements` 变化，是「压不下体积」的头号原因。
    let debug_windows = arg_bool(args, &["debug"]).unwrap_or(false);

    let windows = session.list_windows().unwrap_or_default();
    let window_count = windows.len();
    let window_items: Option<Vec<Value>> = if debug_windows {
        Some(
            windows
                .iter()
                .map(|w| {
                    json!({
                        "hwnd": w.hwnd.0 as usize,
                        "pid": w.pid,
                        "is_target_process": w.pid == session.pid(),
                    })
                })
                .collect(),
        )
    } else {
        None
    };

    let root = session
        .resolve_hwnd()
        .ok_or_else(|| err_json(TOOL, Some(&session), "会话没有可用窗口句柄（目标可能尚未建窗或已退出）"))?;
    let target = cap.inject_target.hwnd();
    if !is_window_alive(target) {
        return Err(err_json(
            TOOL,
            Some(&session),
            format!(
                "注入靶点句柄 0x{:X} 已失效（窗口被重建？）→ 请重新调用 desktop_probe",
                target.0 as usize
            ),
        ));
    }

    // ── 枚举元素（专用线程 + 独立 COM 生命周期） ──
    let scan = probe::scan_uia_elements(root);
    let raw_count = scan.elements.len();
    let descendant_count = scan.descendant_count;
    let named_count = scan.named_count;
    // caption 按钮判定需要根窗矩形（条件 B 的「贴右上角」依据），
    // 被剔除的 caption 数量单独回传，便于返回体/日志区分「真没有」与「被规则压掉」。
    // 注：返回值里暂不消费 `excluded_caption_count`（返回体字段由并行任务在 api.rs 落地），
    // 这里显式 `_` 前缀绑定，避免与另一子任务的改动互相踩踏。
    let probe::FinalizeOutcome {
        elements,
        excluded_caption_count: _excluded_caption_count,
    } = probe::finalize_uia_elements(
        scan.elements,
        scan.root_rect,
        include_title_bar,
        max_elements,
    );

    // 写入缓存：click(label) 的唯一数据来源（含根窗矩形与靶点句柄，用于 stale 检测）
    //
    // 扫描失败时**不写缓存**：此时 root_rect 是 Default（全 0），写进去会让后续
    // label 点击立刻以「根窗矩形已变化」被拒（fail-closed 但现象像 bug）。
    // 更干净的做法是保留上一次有效快照 / 或保持为空，让报错指向真正的原因（重新 snapshot）。
    if scan.error.is_none() {
        let snapshot_cache = probe::UiaSnapshotCache {
            elements: elements.clone(),
            captured_at: std::time::Instant::now(),
            root_rect: scan.root_rect,
            root_hwnd: root.0 as usize,
            inject_target_hwnd: target.0 as usize,
            descendant_count,
            named_count,
            a11y_forced: session.a11y_forced(),
        };
        session.set_uia_snapshot(snapshot_cache);
        // 同时登记「模型手上的 label 来自这份列表」——desktop_snapshot 是全量，
        // label 已绑定，click(label) 直接可用（见 probe::LabelSource 的注释）。
        session.set_label_listing(probe::LabelListing::new(
            probe::LabelSource::Snapshot,
            elements.len(),
        ));
    }

    // 沿用探测层同一套判据（单一事实来源：名字是否真的可用于定位）
    let (uia_available, uia_names_usable) = probe::judge_uia(&probe::UiaSnapshot {
        descendant_count,
        named_count,
        sampled: raw_count,
        error: scan.error.clone(),
    });

    // ── 「a11y 未启用」必须明确提示，绝不用空数组假装没有控件 ──
    let low_node = descendant_count < probe::UIA_LOW_NODE_WARN_THRESHOLD;
    let mut warnings: Vec<String> = Vec::new();
    if let Some(e) = &scan.error {
        warnings.push(format!(
            "UIA 元素枚举部分失败：{e}。以下结果可能不完整，请勿据此判断「界面没有控件」。"
        ));
    }
    if low_node {
        if session.a11y_forced() {
            warnings.push(format!(
                "UIA descendant 仅 {descendant_count} 个（< {}）：本次**已**附加 \
                 --force-renderer-accessibility，因此更可能是该程序没有暴露可访问性树（自绘框架/游戏），\
                 而非 a11y 未启用。请改用 desktop_screenshot 观察界面后用坐标点击。",
                probe::UIA_LOW_NODE_WARN_THRESHOLD
            ));
        } else {
            warnings.push(format!(
                "UIA descendant 仅 {descendant_count} 个（< {}）：**这大概率不是「界面没有控件」，\
                 而是 a11y 树未激活**。Chromium/Electron 需在启动时附加 --force-renderer-accessibility \
                 （实测：不带该 flag 只有 14 个外壳节点，带 flag 有 400+ 个）。\
                 请用 desktop_launch(a11y:true, restart:true) 重启后再试；\
                 确属不支持 UIA 的程序请改用 desktop_screenshot + 坐标点击。",
                probe::UIA_LOW_NODE_WARN_THRESHOLD
            ));
        }
    }
    if let Some(off) = elements.iter().find(|e| e.offscreen) {
        warnings.push(format!(
            "检测到 offscreen 元素（如 label={} \"{}\"）：其 bounds 不可信（跨屏/滚动列表），\
             点击它之前请先滚动到可视区域",
            off.label, off.name
        ));
    }
    // 入参写错时的显式回退提示（否则模型以为自己拿到了 full）
    if let Some(w) = element_detail_invalid_warning(args) {
        warnings.push(w);
    }

    let element_json: Vec<Value> = uia_items_json(&elements, element_detail);

    // 说明去重：指纹 = 元素详细度模式。首次必定 `true`（返回完整说明），
    // 模式切换（compact ↔ full）也必然 `true` —— 切换后模型必须拿到新语义，
    // 否则会拿上一模式的字段说明解读本模式的数据（坐标静默打偏的成因）。
    let full_notes = session.element_detail_should_be_full(element_detail.as_str());

    let data = snapshot_data_json(
        &session.window_title(),
        window_count,
        window_items,
        root.0 as usize,
        scan.root_rect.to_json(),
        json!({
            "kind": cap.inject_target.channel_label(),
            "hwnd": cap.inject_target.hwnd().0 as usize,
            "class": cap.inject_target.class(),
            "area": cap.inject_target.area(),
            "note": "鼠标注入自动打在该靶点上，调用方无需也无法指定",
        }),
        element_detail,
        element_json,
        descendant_count,
        named_count,
        raw_count,
        include_title_bar,
        max_elements,
        session.a11y_forced(),
        uia_available,
        uia_names_usable,
        full_notes,
        warnings,
        &cap.framework_hint,
        &cap.capture_channel,
    );
    // 信封用**精简版**：snapshot 实测 28 次/会话（不是原注释说的 1~3 次），
    // 完整 capability + strategy + session 共 1,348 字符 × 28 次 ≈ 3.8 万字符纯样板。
    Ok(ok_json_compact(TOOL, Some(&session), data))
}

// ───────────────────────── 4. desktop_screenshot ─────────────────────────

/// `desktop_screenshot`：**看画面**的入口（只读）。默认只给画面，不给元素树。
///
/// ## 职责分离（本轮默认值反转的依据）
/// - `desktop_snapshot` = **看结构**（元素树唯一权威来源，label 也由它颁发）；
/// - `desktop_screenshot` = **看画面**（默认只给 `image.saved_path` + 门禁统计）；
/// - 需要「画面 + 结构」一次拿全时，**显式**传 `use_ui_tree:true`。
///
/// 为什么必须分开：会话 1912c78e 实测 `desktop_screenshot` 占 37.3%、`desktop_snapshot`
/// 占 30.5%（合计 **67.8%**），因为旧默认 `use_ui_tree=true` 让每次截图都额外拖回
/// 4,586~8,842 字符的元素树，与 snapshot 完全重复（12 次截图里 11 次显式要了图，
/// 却每次白拿一份树）。故 `use_ui_tree` 默认改为 **false**。
///
/// ## 为什么默认不返回 base64（这一条决定了落盘策略）
/// 一帧 1080p 截图的 PNG base64 通常 **150KB~1MB**，折算成 token 是 **数万到数十万**。
/// 因此 `include_image:true` 时**抓帧但不返回 base64**：落盘（隐含 save=true，按会话分目录）
/// + 返回 `image.saved_path` / `image.view_hint`，模型要看画面时走
/// `recognize_image(path=...)` 的多模态通道（单图约 671 token；base64 折合约 43,900 token，
/// 差 65 倍）。`include_image:false` 时**根本不抓帧**（不是抓了再丢），省掉 PrintWindow 与 PNG 编码。
///
/// ## 空调用会被拒绝
/// 不传任何参数 = `use_ui_tree:false && include_image:false` → 明确报错（并给出
/// 「结构走 desktop_snapshot / 画面走 include_image:true」两条出路），不会返回 ok:true + 空体。
///
/// ## 形态改造的事故依据（会话 d2306dc9，实测不是推测）
/// 旧实现 `include_image:true` 返回 `data_url` 的 base64 字符串，每次 65,499 字符，
/// 被当作**普通文本**塞进上下文（含 data_url 的回合 tok/char 0.64~0.68，
/// 纯文本回合仅 0.37~0.41）：单会话 prompt 8,775 → 618,216（70.5 倍），
/// 全会话 957,776 字符中 base64 占 804,568（**84.0%**）。等价的一张图走
/// `recognize_image` 的多模态注入通道只有 671 token —— 差 65 倍。
/// 因此工具面一律「落盘 + 路径 + 指引」，绝不返回 base64。
pub async fn desktop_screenshot(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_screenshot";
    let session = require_session(TOOL, args, ctx)?;

    let plan = match plan_screenshot(args) {
        Ok(p) => p,
        Err(e) => return Err(err_json(TOOL, Some(&session), e)),
    };

    let cap = session
        .capability()
        .map_err(|e| err_json(TOOL, Some(&session), e))?;

    // ── 1) 元素树（use_ui_tree 时才枚举；同时写入会话缓存供 click(label) 引用） ──
    let mut elements_json: Vec<Value> = Vec::new();
    let mut uia_meta = json!({ "implemented": true, "skipped": true, "reason": "use_ui_tree=false（快速模式，跳过元素枚举）" });
    let mut warnings: Vec<String> = Vec::new();
    let mut uia_names_usable = false;
    let mut coordinate_only = true;

    if plan.use_ui_tree {
        let root = session.resolve_hwnd().ok_or_else(|| {
            err_json(
                TOOL,
                Some(&session),
                "会话没有可用窗口句柄（目标可能尚未建窗或已退出）",
            )
        })?;
        let scan = probe::scan_uia_elements(root);
        let raw_count = scan.elements.len();
        let descendant_count = scan.descendant_count;
        let named_count = scan.named_count;
        // region 预筛必须在 finalize（分配 label）之前，否则 label 会出现空洞
        let prefiltered = filter_scan_by_region(scan.elements, plan.region);
        let prefetched = prefiltered.len();
        let probe::FinalizeOutcome {
            elements,
            excluded_caption_count: _excluded_caption_count,
        } = probe::finalize_uia_elements(
            prefiltered,
            scan.root_rect,
            plan.include_title_bar,
            plan.max_elements,
        );

        // 写缓存：与 desktop_snapshot 共享同一份「click(label) 事实来源」。
        // 只在未裁剪时写 —— 裁剪过滤后的列表 label 是子集，若写进缓存会导致
        // 「桌面面板看到的 label」与「snapshot 拿到的 label」指向不同元素。
        let scoped = plan.region.is_some();
        if scan.error.is_none() && !scoped {
            session.set_uia_snapshot(probe::UiaSnapshotCache {
                elements: elements.clone(),
                captured_at: std::time::Instant::now(),
                root_rect: scan.root_rect,
                root_hwnd: root.0 as usize,
                inject_target_hwnd: cap.inject_target.hwnd().0 as usize,
                descendant_count,
                named_count,
                a11y_forced: session.a11y_forced(),
            });
        }
        // 无论是否写绑定缓存，都要登记「模型手上的 label 来自哪次返回」。
        // 真实会话 0e7c27ad：09:45:43 的 region 列表（label 8="新建会话"）没登记，
        // 05s 后 click(label=8) 仍按 09:45:25 的旧快照点到 label 8="选择图片"，
        // 静默打偏成 no_widget_at_point —— 模型完全无法从返回体看出这层错配。
        if scan.error.is_none() {
            session.set_label_listing(probe::LabelListing::new(
                if scoped {
                    probe::LabelSource::ScreenshotRegion
                } else {
                    probe::LabelSource::ScreenshotFull
                },
                elements.len(),
            ));
            if scoped {
                // 必须写进返回体（不能只写在工具描述里）：模型只读上一次返回体。
                warnings.push(format!(
                    "本次传了 region，返回的 label 是**缩窄列表内重新编号**的序号（1..={}），\
                     与 click.label 的绑定来源不是同一份列表 —— 因此这些 label **不能直接**用于 \
                     desktop_batch 的 click.label。要按元素点击请先调用 desktop_snapshot（不带 region）\
                     重新绑定；或改用 click(x, y) 帧内坐标。",
                    elements.len()
                ));
            }
        }

        let (uia_available, names_usable) = probe::judge_uia(&probe::UiaSnapshot {
            descendant_count,
            named_count,
            sampled: raw_count,
            error: scan.error.clone(),
        });
        uia_names_usable = names_usable;
        coordinate_only = elements.is_empty();

        if let Some(e) = &scan.error {
            warnings.push(format!(
                "UIA 元素枚举部分失败：{e}。结果可能不完整，请勿据此判断「界面没有控件」。"
            ));
        }
        if descendant_count < probe::UIA_LOW_NODE_WARN_THRESHOLD {
            if session.a11y_forced() {
                warnings.push(format!(
                    "UIA descendant 仅 {descendant_count} 个（< {}）：本次**已**附加 \
                     --force-renderer-accessibility，更可能是该程序不暴露可访问性树（自绘框架/游戏）。\
                     请改用 include_image:true 看画面后用坐标点击。",
                    probe::UIA_LOW_NODE_WARN_THRESHOLD
                ));
            } else {
                warnings.push(format!(
                    "UIA descendant 仅 {descendant_count} 个（< {}）：**大概率不是「界面没有控件」，\
                     而是 a11y 树未激活**。Chromium/Electron 需启动时附加 --force-renderer-accessibility；\
                     请用 desktop_launch(a11y:true, restart:true) 重启后再试。",
                    probe::UIA_LOW_NODE_WARN_THRESHOLD
                ));
            }
        }

        elements_json = uia_items_json(&elements, plan.element_detail);
        // 入参写错时的显式回退提示（否则模型以为自己拿到了 full）
        if let Some(w) = element_detail_invalid_warning(args) {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        uia_meta = json!({
            "implemented": true,
            "skipped": false,
            "detail": plan.element_detail.as_str(),
            "detail_note": element_detail_note(plan.element_detail),
            "count": elements_json.len(),
            "descendant_count": descendant_count,
            "named_count": named_count,
            "raw_element_count": raw_count,
            "region_prefiltered_count": prefetched,
            "include_title_bar": plan.include_title_bar,
            "max_elements": plan.max_elements,
            "region": plan.region.map(|r| r.to_json()),
            "a11y_forced": session.a11y_forced(),
            "uia_available": uia_available,
            "uia_names_usable": names_usable,
            "snapshot_cached": scan.error.is_none() && !scoped,
            "snapshot_ttl_ms": probe::UIA_SNAPSHOT_MAX_AGE.as_millis() as u64,
            "label_source": if scoped {
                probe::LabelSource::ScreenshotRegion.as_str()
            } else {
                probe::LabelSource::ScreenshotFull.as_str()
            },
            "label_semantics": probe::label_semantics_text(scoped),
            "label_usage": if scoped {
                "本次传了 region：label 只对本次返回列表有效，**不可**直接用于 click.label；\
                 要按元素点击请先调用 desktop_snapshot（不带 region）重新绑定，或用 click(x,y) 帧内坐标"
            } else {
                "label 已登记为 click.label 的绑定来源；可直接喂给 desktop_batch 的 click.label\
                 （同一坐标系，无需换算）。界面上任何变化都会让 label 重新编号，过久后请重新 snapshot"
            },
            "warnings": warnings,
            "items": elements_json,
        });
    }

    // ── 2) 图像（仅 include_image:true 时才抓帧 + 编码） ──
    let mut image_meta = json!({
        "included": false,
        "reason": "本次未抓帧（include_image 为 false，默认值）。要看画面请传 include_image:true —— \
                  会抓帧并落盘，返回 image.saved_path 与 view_hint（不含 base64，避免撑爆上下文）；\
                  要看界面结构请直接用 desktop_snapshot（元素树唯一权威来源）",
    });
    let mut data = json!({
        "captured_at": now_ms(),
        "coordinate_basis": "坐标原点是**根窗口左上角**（整窗截图，含标题栏）；\
                             desktop_batch 的 click 会自动换算到注入靶点客户区坐标系；\
                             uia_elements.items 的 center / frame_bounds 与本坐标系一致",
        "policy": {
            "use_ui_tree": plan.use_ui_tree,
            "include_image": plan.include_image,
            "region": plan.region.map(|r| r.to_json()),
            "max_elements": plan.max_elements,
            "include_title_bar": plan.include_title_bar,
            "image_included": plan.include_image,
            "text_tree_included": plan.use_ui_tree,
            "reason": if plan.include_image {
                "显式传了 include_image:true：本次抓帧并**落盘**（隐含 save=true），\
                 返回 image.saved_path + view_hint 供 recognize_image 看图；不返回 base64"
            } else if plan.use_ui_tree {
                "只枚举了元素树、未抓帧（include_image 默认 false）；默认行为请用 desktop_snapshot"
            } else {
                "既未抓帧也未枚举元素树（两者都是默认 false），本组合本应被参数校验拦截"
            },
        },
        "uia_elements": uia_meta,
        "uia_elements_count": elements_json.len(),
        "uia_names_usable": uia_names_usable,
        "coordinate_only": coordinate_only,
    });

    if plan.include_image {
        let report = match grab_frame(&session) {
            Ok(v) => v,
            Err(e) => return Err(err_json(TOOL, Some(&session), e)),
        };

        // 先把「整帧」侧的信息取出（Frame 不实现 Clone，稍后需要 move 出去）
        let full_w = report.frame.width;
        let full_h = report.frame.height;
        let channel = report.channel.clone();
        let gate = json!({
            "non_black_ratio": report.non_black_ratio,
            "distinct_colors": report.distinct_colors,
            "untouched_sentinel_ratio": report.untouched_sentinel_ratio,
            "min_non_black_ratio": capture::DEFAULT_MIN_NON_BLACK_RATIO,
            "min_distinct_colors": capture::DEFAULT_MIN_DISTINCT_COLORS,
            "title_bar_skip_px": capture::TITLE_BAR_SKIP_PX,
            "note": "门禁统计基于**裁剪前的整帧**（保证「是不是白图/黑图」的判定不受 region 影响）",
        });

        // region 裁剪（可选）：只在裁剪后的帧上编码，base64 体积按面积比例下降
        let full_frame = report.frame;
        let encoded_frame = match plan.region {
            None => full_frame,
            Some(r) => match crop_frame(&full_frame, r) {
                Ok((f, actual, clipped)) => {
                    image_meta["region"] = actual.to_json();
                    image_meta["region_clipped"] = json!(clipped);
                    if clipped {
                        warnings.push(format!(
                            "region 超出帧范围，已钳位到 ({}, {}, {}x{})（原请求 x={}, y={}, {}x{}）",
                            actual.x, actual.y, actual.w, actual.h, r.x, r.y, r.w, r.h
                        ));
                        if let Some(o) = data.get_mut("uia_elements").and_then(|v| v.as_object_mut()) {
                            o.insert("warnings".to_string(), json!(warnings));
                        }
                    }
                    f
                }
                Err(e) => return Err(err_json(TOOL, Some(&session), e)),
            },
        };

        let png = match frame_to_png(&encoded_frame) {
            Ok(p) => p,
            Err(e) => return Err(err_json(TOOL, Some(&session), e)),
        };
        if png.len() > MAX_PNG_BYTES {
            return Err(err_json(
                TOOL,
                Some(&session),
                format!(
                    "抓图体积过大（{}KB > {}KB）：请用 region 只截关键区域（推荐），\
                     或改用 desktop_snapshot 只看结构（不抓帧、不编码）",
                    png.len() / 1024,
                    MAX_PNG_BYTES / 1024
                ),
            ));
        }

        // ❗ 这里**不再生成 base64 / data_url**。
        // 事故依据（会话 d2306dc9）：`include_image:true` 的 data_url 每次 65,499 字符，
        // 被当作**普通文本**塞进上下文（tok/char 0.64~0.68，纯文本回合仅 0.37~0.41），
        // 单会话 prompt 8,775 → 618,216（70.5 倍），全会话 84.0% 字符都是 base64。
        // 同样一张图走 `recognize_image` 的多模态注入通道只有 671 token，差 65 倍。
        // 因此工具面的正确形态是：**落盘 + 返回路径 + 查看指引**。
        data["width"] = json!(encoded_frame.width);
        data["height"] = json!(encoded_frame.height);
        data["full_frame_width"] = json!(full_w);
        data["full_frame_height"] = json!(full_h);
        data["channel"] = json!(channel);
        data["gate"] = gate;
        data["bytes"] = json!(png.len());

        image_meta["included"] = json!(true);
        image_meta["frame_width"] = json!(encoded_frame.width);
        image_meta["frame_height"] = json!(encoded_frame.height);
        image_meta["full_frame_width"] = json!(full_w);
        image_meta["full_frame_height"] = json!(full_h);
        image_meta["bytes"] = json!(png.len());

        if plan.save {
            // 落盘位置：**统一应用级 tmp 根**的**按会话分目录**结构
            // `<root>/screenshots/desktop/<session_key>/`（见 `paths::session_screenshot_dir`）。
            //
            // 为什么按会话分目录：
            // 1. 删除会话时可以直接 `remove_dir_all` 一次性回收（commands.rs::delete_session）；
            // 2. 单会话配额不会被别的会话挤爆（sweep_tmp_recursive 逐子目录计配额）。
            //
            // 顺带重申历史坑：早前这里把截图写进 `ctx.workspace` 下的缓存子目录，而
            // `ctx.workspace` 是**调用方 Agent 的工作区**，于是本应用的缓存污染了别人的项目
            // （实测 17 张截图写进调用方仓库）。缓存一律归位到本应用自己的 tmp 根。
            //
            // saved_path 语义：这是**缓存层**产物，24h 后 / 超配额后可被
            // `paths::sweep_tmp_recursive` 回收，随时可能消失；需要长期保真的图像请走浏览器域
            // 的资产中台（`ArtifactManager`，CAS 去重 + 配额）。
            let dir = crate::paths::session_screenshot_dir("desktop", &session.key);
            let stem = format!("desktop_screenshot_{}", now_ms());
            let png_for_disk = png.clone();
            let dir_for_disk = dir.clone();

            // 降采样 + 落盘全套都是**阻塞 IO / CPU 密集**，必须放到 blocking 线程池，
            // 否则会卡住 tokio worker（截图是高频路径）。
            let written = tokio::task::spawn_blocking(
                move || -> Result<(std::path::PathBuf, usize, bool), String> {
                    // 降采样失败不致命：退回原图，宁可多占一点磁盘也不能丢图
                    let llm = crate::images::downsample_for_llm(
                        &png_for_disk,
                        crate::images::LLM_IMAGE_MAX_EDGE,
                    )
                    .unwrap_or_else(|_| png_for_disk.clone());
                    let downsampled = llm != png_for_disk;

                    // 原图**始终**落盘（保真 / 后续人工复核用）
                    let orig_path = dir_for_disk.join(format!("{stem}.png"));
                    std::fs::write(&orig_path, &png_for_disk)
                        .map_err(|e| format!("写文件失败: {e}"))?;

                    if downsampled {
                        // 降采样生效：额外存一份 LLM 版，`saved_path` 指向它（模型走这条路径看图）。
                        // 扩展名按**实际编码**定：含 alpha 的图 downsample_for_llm 会保留 PNG，
                        // 否则转 JPEG —— 写错扩展名会让 recognize_image 按错的格式解码。
                        let llm_ext = if llm.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                            "png"
                        } else {
                            "jpg"
                        };
                        let llm_path = dir_for_disk.join(format!("{stem}_llm.{llm_ext}"));
                        std::fs::write(&llm_path, &llm)
                            .map_err(|e| format!("写降采样图失败: {e}"))?;
                        Ok((llm_path, llm.len(), true))
                    } else {
                        Ok((orig_path, png_for_disk.len(), false))
                    }
                },
            )
            .await;

            match written {
                Ok(Ok((path, saved_bytes, downsampled))) => {
                    let path_str = path.to_string_lossy().replace('\\', "/");
                    let extra = image_meta_after_save(
                        &path_str,
                        encoded_frame.width,
                        encoded_frame.height,
                        full_w,
                        full_h,
                        saved_bytes,
                        downsampled,
                    );
                    if let (Some(dst), Some(src)) =
                        (image_meta.as_object_mut(), extra.as_object())
                    {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    // 本次调用末尾扫一次即可（不在单张落盘后反复扫目录）
                    // ★ P0-2：带引用保护 —— 当前轮次消息仍引用的图片不删，
                    // 否则装配期读不到文件会触发 content 形态翻转、击穿前缀缓存。
                    sweep_shot_cache_with_protection(ctx, &dir, 200, 24);
                }
                Ok(Err(e)) => image_meta["save_error"] = json!(e),
                Err(e) => image_meta["save_error"] = json!(format!("落盘任务失败: {e}")),
            }
        }
    }

    data["image"] = image_meta;
    // 高频路径（6 次/会话）用精简信封：元素树与 image 元信息是主体，不砍；
    // 砍掉的是每次重复的完整 capability/strategy 样板。
    Ok(ok_json_compact(TOOL, Some(&session), data))
}

/// 构造「落盘成功后」要并入 `image` 元信息的字段（**纯函数**，可单测）。
///
/// 这是 token 治理的**契约点**：返回值里**永远不含** `data_url` / base64 任何形态，
/// 只给 `saved_path` + `view_hint` 让模型自己决定要不要看图（走 `recognize_image`
/// 的多模态通道，单图 ~671 token，而 base64 折合 ~43,900 token）。
fn image_meta_after_save(
    saved_path: &str,
    frame_w: u32,
    frame_h: u32,
    full_w: u32,
    full_h: u32,
    saved_bytes: usize,
    downsampled: bool,
) -> Value {
    json!({
        "saved_path": saved_path,
        "view_hint": format!(
            "图像已落盘（不占上下文）。需要看画面请调用 recognize_image(path=\"{saved_path}\")；\
             仅需结构时用 desktop_snapshot 即可，无需传 include_image"
        ),
        "frame_width": frame_w,
        "frame_height": frame_h,
        "full_frame_width": full_w,
        "full_frame_height": full_h,
        "bytes": saved_bytes,
        "downsampled": downsampled,
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ───────────────────────── 5. desktop_batch ─────────────────────────

/// `desktop_batch`：**唯一的操作入口**，按顺序执行 steps。
///
/// 支持的 op：`click` / `scroll` / `type` / `press_key` / `screenshot` / `wait`。
pub async fn desktop_batch(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_batch";
    let session = require_session(TOOL, args, ctx)?;

    let steps = args
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| err_json(TOOL, Some(&session), "缺少必填参数 `steps`（数组）"))?;
    if steps.is_empty() {
        return Err(err_json(TOOL, Some(&session), "`steps` 不能为空"));
    }

    let expect_change_default = arg_bool(args, &["expect_change", "expectChange"]).unwrap_or(false);

    let mut results: Vec<Value> = Vec::with_capacity(steps.len());
    let mut any_error = false;
    // batch 内可能在多步里截图：绝不能每步都扫目录（高频 read_dir 拖慢整批），
    // 只在循环结束后统一 sweep 一次。
    let mut touched_shot_dir = false;

    for (idx, step) in steps.iter().enumerate() {
        let op = step
            .get("op")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let desc = step
            .get("desc")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut item = json!({ "index": idx, "op": op, "desc": desc });

        match op.as_str() {
            "click" => {
                // label 优先（元素锚点精确点击）；x/y 作为向后兼容兜底
                let label = arg_i64(step, &["label", "element", "e"]).map(|v| v as u32);
                if let Some(lb) = label {
                    match do_click_label(&session, lb, expect_change_default) {
                        Ok(v) => item["click"] = v,
                        Err(e) => {
                            item["error"] = json!(e);
                            any_error = true;
                        }
                    }
                } else {
                    let x = arg_i64(step, &["x", "left"]).unwrap_or(-1) as i32;
                    let y = arg_i64(step, &["y", "top"]).unwrap_or(-1) as i32;
                    if x < 0 || y < 0 {
                        item["error"] = json!(
                            "click 需要 `label`（推荐，来自 desktop_snapshot）或非负整数 x / y（帧内像素坐标）"
                        );
                        any_error = true;
                        results.push(item);
                        if stop_on_error(args) {
                            break;
                        }
                        continue;
                    }
                    match do_click(&session, x, y, expect_change_default) {
                        Ok(v) => item["click"] = v,
                        Err(e) => {
                            item["error"] = json!(e);
                            any_error = true;
                        }
                    }
                }
            }
            "type" | "insert_text" => {
                let text = step
                    .get("text")
                    .or_else(|| step.get("value"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match do_type(&session, text).await {
                    Ok(v) => item["type"] = v,
                    Err(e) => {
                        item["error"] = json!(e);
                        any_error = true;
                    }
                }
            }
            "press_key" | "key" => {
                let combo = step
                    .get("key")
                    .or_else(|| step.get("text"))
                    .or_else(|| step.get("value"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match do_press_key(&session, combo).await {
                    Ok(v) => item["press_key"] = v,
                    Err(e) => {
                        item["error"] = json!(e);
                        any_error = true;
                    }
                }
            }
            "screenshot" => match grab_png(&session) {
                Ok((png, report)) => {
                    // batch 内截图不返回 base64，只落盘返回 saved_path。
                    // 落盘位置走**统一 tmp 根的按会话分目录**（不碰 ctx.workspace）：
                    // 删除会话时可整目录回收，且单会话配额不被其它会话挤爆。
                    let dir = crate::paths::session_screenshot_dir("desktop", &session.key);
                    let path = dir.join(format!("desktop_batch_{}_{}.png", idx, now_ms()));
                    let saved = std::fs::write(&path, &png)
                        .map(|_| path.to_string_lossy().replace('\\', "/"));
                    if saved.is_ok() {
                        touched_shot_dir = true;
                    }
                    item["screenshot"] = json!({
                        "width": report.frame.width,
                        "height": report.frame.height,
                        "channel": report.channel,
                        "distinct_colors": report.distinct_colors,
                        "non_black_ratio": report.non_black_ratio,
                        "saved_path": saved.ok(),
                    });
                }
                Err(e) => {
                    item["error"] = json!(e);
                    any_error = true;
                }
            },
            "wait" | "sleep" => {
                let ms = arg_i64(step, &["ms", "timeout_ms", "value"])
                    .unwrap_or(300)
                    .clamp(0, 30_000) as u64;
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                item["waited_ms"] = json!(ms);
            }
            "scroll" => {
                // direction 必填：滚轮是一维输入，没有「默认方向」可言
                let raw_dir = step
                    .get("direction")
                    .or_else(|| step.get("dir"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(direction) = parse_scroll_direction(raw_dir) else {
                    item["error"] = json!(format!(
                        "scroll 需要 `direction`，合法取值：up / down / left / right\
                         （收到 `{raw_dir}`）。可选 `amount`: line / page（默认 page）、\
                         `times`: 1..=10（默认 line=3、page=1）"
                    ));
                    any_error = true;
                    results.push(item);
                    if stop_on_error(args) {
                        break;
                    }
                    continue;
                };
                let amount = normalize_scroll_amount(
                    step.get("amount").and_then(|v| v.as_str()),
                );
                let times = clamp_scroll_times(
                    arg_i64(step, &["times", "count", "n"]).map(|v| v.clamp(0, 100) as u32),
                    amount,
                );
                match do_scroll(&session, direction, amount, times) {
                    Ok(v) => item["scroll"] = v,
                    Err(e) => {
                        item["error"] = json!(e);
                        any_error = true;
                    }
                }
            }
            other => {
                item["error"] = json!(unsupported_op_message(other));
                any_error = true;
            }
        }

        let step_failed = item.get("error").is_some();
        results.push(item);
        if step_failed && stop_on_error(args) {
            break;
        }
    }

    // 整批结束后扫一次缓存目录（逐会话子目录 200 张 / 24h），避免循环内高频扫描。
    // ★ P0-2：带引用保护（同上，保护当前轮次仍在引用的截图）。
    if touched_shot_dir {
        sweep_shot_cache_with_protection(
            ctx,
            &crate::paths::screenshot_dir("desktop"),
            200,
            24,
        );
    }

    // 说明长文按需返回（会话级去重）：实测会话 cb6fcc1d 里这段固定话术累计 9,509 字符，
    // 随每次请求复利是当前最大的 token 黑洞。首次 / verdict 集合变化时才发全量。
    let sig = batch_note_signature(&results);
    let full = session.note_should_be_full(&sig);

    let data = json!({
        "steps": results,
        "executed": results.len(),
        "requested": steps.len(),
        "any_error": any_error,
        "note": batch_note_text(full, &sig),
    });
    // 精简信封：desktop_batch 是最高频操作入口（实测 9 次/会话），
    // 完整 capability+strategy 样板占其单次返回的 32%~47%，纯属重复。
    Ok(ok_json_compact(TOOL, Some(&session), data))
}

fn stop_on_error(args: &Value) -> bool {
    arg_bool(args, &["stop_on_error", "stopOnError"]).unwrap_or(true)
}

// ──────────────── desktop_batch 说明长文的按需返回（token 回收） ────────────────

/// 完整说明长文（**首次调用或 verdict 集合变化时**才返回）。
///
/// 文案本身是对模型的行为约束，不能删：它解释了 effective 与 verdict 的**不同含义**
/// （这是最容易误读的一处）。省 token 的正确做法不是删掉它，而是「不重复发」。
pub const BATCH_NOTE_FULL: &str = "click 的 effective=true 只代表**画面变了**，不代表点中了预期控件；\
     语义正确性必须靠截图人工/AI 复核。effective=false 时按 verdict 分流：\
     no_visual_change=控件存在且可用但像素未变、widget_disabled=控件存在但被禁用、\
     outside_client_area=控件在注入靶点客户区之外（标题栏/边框按钮，改用 desktop_close）、\
     no_widget_at_point=该点位确实无控件（正常信息，不是注入失败）。每档 `hint` 都给了下一步动作。\
     scroll 步骤同理：verdict=changed 表示画面确实滚动、at_boundary=已到顶/底（画面本就不该变，不是失败）、\
     no_visual_change=消息已发但无变化也无边界证据（先 snapshot 核对；amount 换 page 或换锚点）。\
     scroll 的 direction 必填（up/down/left/right），amount 可选 line/page（默认 page）、times 1..=10。\
     优先用 click.label（来自 desktop_snapshot，30s 内有效）而不是 x/y 目测坐标；\
     label 会先做 stale 校验（年龄/根窗句柄/靶点句柄/根窗矩形），失败时必须重新 snapshot。\
     ⚠️ label 不是稳定 ID：**desktop_screenshot 带 region 返回的 label 不能直接用于 click**\
     （那是缩窄后重编号的子集列表，不参与绑定）—— 必须先用不带 region 的 desktop_snapshot 绑定。\
     若 click 步骤带 `warning` / `label_listing` 字段，务必先读：它说明本次实际命中的元素可能不是你看到的那条。";

/// 说明书指纹（纯函数，可单测）：**本次出现过的 click verdict 集合**，排序去重。
///
/// 为什么用 verdict 集合而不是「第几次调用」：
/// - 只用布尔「发过了」→ verdict 变了模型也读不到新语义，等于把说明永久静音；
/// - 用整段 results 的哈希 → 几乎每次都变（label/坐标本来就不同），等于没去重。
/// verdict 集合恰好是「这段说明有没有新信息」的最小充分统计量。
pub fn batch_note_signature(results: &[Value]) -> String {
    let mut verdicts: Vec<String> = Vec::new();
    for item in results {
        // click / scroll 结果可能直接挂 item，也可能是 label 路径的嵌套结构，三处都取。
        let v = item
            .get("click")
            .and_then(|c| c.get("verdict"))
            .or_else(|| item.get("scroll").and_then(|c| c.get("verdict")))
            .or_else(|| item.get("verdict"))
            .and_then(|v| v.as_str());
        if let Some(v) = v {
            let owned = v.to_string();
            if !verdicts.contains(&owned) {
                verdicts.push(owned);
            }
        }
    }
    verdicts.sort();
    if verdicts.is_empty() {
        // 本批没有任何 click → 说明与之无关，指纹固定为 none（第二次起必然命中短文）。
        "none".to_string()
    } else {
        verdicts.join(",")
    }
}

/// 根据「是否需要全量」产出说明字段文本（纯函数，可单测）。
pub fn batch_note_text(full: bool, sig: &str) -> String {
    if full {
        BATCH_NOTE_FULL.to_string()
    } else {
        format!("（说明未变，详见首次返回；本次 verdict 集合：{sig}）")
    }
}

/// 执行一次点击（含坐标换算 + 像素回执 + 回执率登记）。
fn do_click(
    session: &DesktopSession,
    frame_x: i32,
    frame_y: i32,
    expect_change: bool,
) -> Result<Value, String> {
    let cap = check_mouse_injectable(session)?;
    let root = session.resolve_hwnd().ok_or_else(|| "会话没有可用根窗口句柄".to_string())?;
    let target = cap.inject_target.hwnd();
    ensure_target_alive(target)?;

    let (cx, cy) = frame_xy_to_target_client(root, target, frame_x, frame_y)?;
    let mut out = inject_click_at(session, &cap, cx, cy, expect_change)?;
    if let Some(o) = out.as_object_mut() {
        o.insert("frame_xy".to_string(), json!({ "x": frame_x, "y": frame_y }));
        o.insert("client_xy".to_string(), json!({ "x": cx, "y": cy }));
        o.insert("target_hwnd".to_string(), json!(target.0 as usize));
        o.insert("target_class".to_string(), json!(cap.inject_target.class()));
        o.insert("expect_change".to_string(), json!(expect_change));
    }
    Ok(out)
}

/// 执行一次**按 label 的点击**（元素锚点精确点击）。
///
/// ## 两条路径的坐标一致性（关键，有单测锁死）
/// - `click(x,y)`：帧坐标 → [`frame_xy_to_target_client`] → client
/// - `click(label)`：元素 `bounds`（**屏幕坐标**）→ [`screen_to_target_client_checked`] → client
///
/// 两者数学上等价（`frame = screen − root_rect.left/top`），且 label 路径额外做了
/// **DPI 往返校验**。为证明等价性，返回值里同时给出 `frame_xy` 与由屏幕坐标反推的帧坐标，
/// 并附 `same_as_xy_path: true` 的实测声明，便于端到端复核。
fn do_click_label(
    session: &DesktopSession,
    label: u32,
    expect_change: bool,
) -> Result<Value, String> {
    let cap = check_mouse_injectable(session)?;
    let target = cap.inject_target.hwnd();
    ensure_target_alive(target)?;

    // stale 检测在会话层做（年龄 / 根窗句柄 / 靶点句柄 / 根窗矩形四重校验）
    let snap = session.uia_snapshot()?;
    // 「模型手上的 label 来自哪份列表」——可能比绑定缓存新（region 截图不写缓存）。
    let listing = session.label_listing();
    let element = snap.find(label).ok_or_else(|| {
        let mut hint = String::new();
        if let Some(l) = &listing {
            if l.unbound() {
                hint = format!(
                    "\n注意：最近一次返回给你的元素列表来自 {}（{} 条），该列表的 label 没有登记为绑定来源；\
                     其中可能包含 label={label}，但当前绑定快照里没有它。请重新调用 desktop_snapshot（不带 region）。",
                    l.source.as_str(),
                    l.count
                );
            }
        }
        format!(
            "label={label} 不在最近一次 desktop_snapshot 的元素列表里。{}\
             （label 只对最近一次快照有效；界面变化后必须重新调用 desktop_snapshot）{}",
            snap.label_range_hint(),
            hint
        )
    })?;

    // ── 非致命告警（不阻断点击，但必须出现在返回体里） ──
    // 真实会话 0e7c27ad：模型看的是 region 缩窄列表（label 8="新建会话"），
    // 实际按下的是旧快照的 label 8（"选择图片"），返回 verdict=no_widget_at_point
    // 却**一个字都没提**这层错配，模型只能自己猜。这里把「认知列表 ≠ 绑定列表」
    // 明确说出来，并给出补救动作。
    let mut notes: Vec<String> = Vec::new();
    if let Some(l) = &listing {
        if l.unbound() {
            if l.covers(label) {
                notes.push(l.unbound_warning(label, &element.name));
            } else {
                notes.push(format!(
                    "最近一次返回给你的元素列表来自 {}（共 {} 条），其 label 未登记为绑定来源；\
                     本次 label={label} 超出该列表范围，实际命中的是绑定快照里的元素 \"{}\"。\
                     若你的意图是点刚看到的那条元素，请重新调用 desktop_snapshot（不带 region）。",
                    l.source.as_str(),
                    l.count,
                    element.name
                ));
            }
        }
    }
    // 温和提醒：过了 TTL 一半就提示，不要等 30s 硬门禁才报错（0e7c27ad 里 23.5s 静默打偏）
    let age = snap.captured_at.elapsed();
    if age > probe::UIA_SNAPSHOT_SOFT_AGE {
        notes.push(format!(
            "元素快照已有 {:.1}s（>{:.0}s 提醒阈值，{:.0}s 后硬过期）：界面可能已经变化，\
             本次点击坐标仍是快照时刻的。若结果不符合预期，请先重新调用 desktop_snapshot 再点。",
            age.as_secs_f64(),
            probe::UIA_SNAPSHOT_SOFT_AGE.as_secs_f64(),
            probe::UIA_SNAPSHOT_MAX_AGE.as_secs_f64()
        ));
    }

    // 屏幕坐标（UIA 原样）→ 注入靶点客户区，含 DPI 往返校验
    let center_screen = element.bounds.center();
    let (cx, cy) = screen_to_target_client_checked(target, center_screen.x, center_screen.y)?;

    let mut out = inject_click_at(session, &cap, cx, cy, expect_change)?;
    if let Some(o) = out.as_object_mut() {
        o.insert("label".to_string(), json!(label));
        o.insert(
            "element".to_string(),
            json!({
                "name": element.name,
                "control_type": element.control_type,
                "role": element.role,
                "automation_id": element.automation_id,
                "is_invokable": element.is_invokable,
                "offscreen": element.offscreen,
                "in_title_bar": element.in_title_bar,
            }),
        );
        // 帧坐标 = 屏幕坐标 − 根窗左上角（本路径下 center 与之一致，这里回显以便核对）
        o.insert(
            "frame_xy".to_string(),
            json!({ "x": element.center.x, "y": element.center.y }),
        );
        o.insert("screen_xy".to_string(), json!({ "x": center_screen.x, "y": center_screen.y }));
        o.insert("client_xy".to_string(), json!({ "x": cx, "y": cy }));
        o.insert("target_hwnd".to_string(), json!(target.0 as usize));
        o.insert("target_class".to_string(), json!(cap.inject_target.class()));
        o.insert("expect_change".to_string(), json!(expect_change));
        o.insert("snapshot_age_ms".to_string(), json!(snap.captured_at.elapsed().as_millis() as u64));
        // `label_warnings` 与主 `warning` 字段：模型不一定会遍历数组，单数 `warning`
        // 放最重要的一条（label 来源错配），复数放全部。
        if !notes.is_empty() {
            if let Some(first) = notes.first() {
                o.insert("warning".to_string(), json!(first));
            }
            o.insert("label_warnings".to_string(), json!(notes));
        }
        if let Some(l) = &listing {
            o.insert("label_listing".to_string(), json!({
                "source": l.source.as_str(),
                "count": l.count,
                "age_ms": l.age_ms(),
                "labels_bound_to_click": l.source.labels_are_bound(),
                "label_in_listing_range": l.covers(label),
            }));
        }
        o.insert(
            "coordinate_path".to_string(),
            json!("uia_bounds_screen_to_client_with_dpi_roundtrip_check"),
        );
    }
    Ok(out)
}

/// 执行一次滚动（双通道：UIA `ScrollPattern` 优先，降级 `PostMessage` 滚轮）。
///
/// ## 为什么是双通道（不是二选一）
/// - **UIA 通道**：`ScrollPattern` 由 provider 自己实现，能精确表达「一行/一页」，
///   还能读回滚动百分比 —— 它是**唯一**能区分「滚到边界」与「画面恰好没变」的证据源。
///   但只有正规控件（Win32 ListView / 浏览器文档 / 部分 Electron 组件）才有这个 Pattern。
/// - **PostMessage 通道**：自绘框架（mygo 这类）没有 `ScrollPattern`，但它们的渲染窗口
///   照样接收 `WM_MOUSEWHEEL`，是**唯一**可用通路。
///
/// 因此顺序是「能拿到 Pattern 且该方向可滚 → 走 UIA；否则降级」，
/// **绝不因为 UIA 不可用就报错**（那会把 P0-C 想解决的长列表访问问题原样留着）。
///
/// ## 为什么锚点是客户区中心
/// 滚动是**窗口级**语义（滚哪个可滚动区域取决于落点，而典型桌面窗口的整个客户区
/// 就是那个可滚动区域）。用某个元素的 `label` 中心会让「点在一个按钮上滚动」变成
/// 「滚到按钮所属的最近可滚动祖先」，语义更飘。中心点是最稳的选择。
fn do_scroll(
    session: &DesktopSession,
    direction: &'static str,
    amount: &'static str,
    times: u32,
) -> Result<Value, String> {
    let cap = check_mouse_injectable(session)?;
    let target = cap.inject_target.hwnd();
    ensure_target_alive(target)?;

    let is_page = amount == "page";
    let horizontal = probe::Scrollability::is_horizontal_direction(direction);

    // 锚点：注入靶点客户区中心（拿不到尺寸时退回 (0,0)，由 UIA/消息通道自行判断）
    let (cw, ch) = target_client_size(target).unwrap_or((0, 0));
    let (anchor_x, anchor_y) = (cw / 2, ch / 2);

    let sham = session.sham_baseline()?;

    // ── 1. 先探测可滚性（避免白发消息，也让「不支持」与「到边界」可区分）──
    let scrollable = probe::probe_scrollable(target);

    let mut channel: &'static str = if horizontal {
        "post_message_hwheel"
    } else {
        "post_message_wheel"
    };
    let mut diff: Option<f64> = None;
    let mut percent_before: (Option<f64>, Option<f64>) = (None, None);
    let mut percent_after: (Option<f64>, Option<f64>) = (None, None);
    let mut percent_changed: Option<bool> = None;
    let mut degrade_note: Option<String> = None;
    let mut used_uia = false;

    // ── 2. 首选 UIA ScrollPattern ──────────────────────────────
    if scrollable.can_scroll(direction) {
        if let Some((h_amt, v_amt)) = probe::scroll_amounts_for(direction, is_page) {
            // 帧基线（UIA 通道自己抓，PostMessage 通道由 inject::wheel 内部抓）
            let before = capture::capture(target, &CaptureOpts::default())
                .ok()
                .map(|r| r.frame);

            let mut any_ok = false;
            for _ in 0..times {
                match probe::scroll_via_pattern(target, h_amt, v_amt) {
                    Some(out) => {
                        any_ok = true;
                        if percent_before.0.is_none() && percent_before.1.is_none() {
                            percent_before = out.percent_before;
                        }
                        percent_after = out.percent_after;
                        percent_changed =
                            merge_percent_changed(percent_changed, out.percent_changed());
                    }
                    // 第一次就失败 → 说明拿不到 Pattern（探测与调用之间有竞态/控件树变了）
                    None => break,
                }
            }

            if any_ok {
                used_uia = true;
                channel = "uia_scroll_pattern";
                if let Some(b) = before {
                    std::thread::sleep(std::time::Duration::from_millis(
                        inject::DEFAULT_SETTLE_AFTER_MS,
                    ));
                    if let Ok(r) = capture::capture(target, &CaptureOpts::default()) {
                        diff = Some(b.diff_ratio(&r.frame));
                    }
                }
            }
        }
    }

    // ── 3. 降级 PostMessage 滚轮 ───────────────────────────────
    if !used_uia {
        if scrollable.supported {
            degrade_note = Some(format!(
                "该控件有 ScrollPattern 但方向 `{direction}` 不可滚（vertical={} horizontal={}），已降级为 PostMessage 滚轮",
                scrollable.vertical, scrollable.horizontal
            ));
        } else {
            degrade_note = Some(
                "该控件没有 UIA ScrollPattern（自绘/无滚动 provider），已使用 PostMessage 滚轮通道"
                    .to_string(),
            );
        }

        let delta = inject::wheel_delta_for(direction, is_page)
            .ok_or_else(|| format!("内部错误：方向 `{direction}` 无法映射为滚轮 delta"))?;
        let result = if horizontal {
            inject::wheel_horizontal(target, anchor_x, anchor_y, delta, times)
        } else {
            inject::wheel(target, anchor_x, anchor_y, delta, times)
        };
        match result {
            Ok(r) => {
                channel = if horizontal {
                    "post_message_hwheel"
                } else {
                    "post_message_wheel"
                };
                diff = r.diff;
            }
            Err(InjectError::NoTarget) => {
                return Err(format!(
                    "注入靶点句柄 0x{:X} 已失效 → 请调用 desktop_probe 重新探测",
                    target.0 as usize
                ))
            }
            Err(e) => return Err(format!("{e}")),
        }
    }

    // ── 4. 回执判定（像素 + UIA 百分比双证据）────────────────────
    let verdict = classify_scroll(diff, sham, percent_changed);
    let effective = verdict == VERDICT_SCROLL_CHANGED;
    let hint = match verdict {
        VERDICT_SCROLL_CHANGED => "",
        VERDICT_AT_BOUNDARY => HINT_AT_BOUNDARY,
        _ => HINT_SCROLL_NO_VISUAL_CHANGE,
    };

    // 回执率登记：滚动的「有效」同样进入 cursor_pos_guarded 的统计
    probe::record_inject_outcome(target, effective);

    let mut out = json!({
        "direction": direction,
        "amount": amount,
        "times": times,
        "channel": channel,
        "effective": effective,
        "diff": diff,
        "sham_baseline": sham,
        "verdict": verdict,
        "hint": hint,
        "anchor_client_xy": { "x": anchor_x, "y": anchor_y },
        "client_size": { "width": cw, "height": ch },
        "target_hwnd": target.0 as usize,
        "target_class": cap.inject_target.class(),
        "scrollable": {
            "supported": scrollable.supported,
            "vertical": scrollable.vertical,
            "horizontal": scrollable.horizontal,
        },
        "percent_before": { "vertical": percent_before.0, "horizontal": percent_before.1 },
        "percent_after": { "vertical": percent_after.0, "horizontal": percent_after.1 },
        "percent_changed": percent_changed,
    });
    if let (Some(note), Some(o)) = (degrade_note, out.as_object_mut()) {
        o.insert("channel_note".to_string(), json!(note));
    }
    Ok(out)
}

/// 鼠标注入的前置门禁（两条点击路径共用，保证门禁不会因为多一条路径而漏检）。
fn check_mouse_injectable(session: &DesktopSession) -> Result<Capability, String> {
    let cap = session.capability()?;
    if !cap.can_inject_mouse() {
        return Err(format!(
            "鼠标注入不可用：is_standard_hwnd={} integrity_match={}。\
             若 integrity_match=false 说明目标进程完整性级别高于本进程，\
             UIPI 会静默丢弃所有注入（含 PostMessage）—— 必须提升本进程权限，重试无效。",
            cap.is_standard_hwnd, cap.integrity_match
        ));
    }
    Ok(cap)
}

/// 注入靶点活性校验（句柄可能被重建）。
fn ensure_target_alive(target: HWND) -> Result<(), String> {
    if !is_window_alive(target) {
        return Err(format!(
            "注入靶点句柄 0x{:X} 已失效（窗口被重建？）→ 请调用 desktop_probe 重新探测",
            target.0 as usize
        ));
    }
    Ok(())
}

// ───────────────── 点击失败的四档语义（verdict 契约见 PCT 阶段三） ─────────────────

/// 「该点位在注入靶点客户区之外」——典型是标题栏/边框按钮（`desktop_click` 通道到不了）。
pub const VERDICT_OUTSIDE_CLIENT_AREA: &str = "outside_client_area";
/// 「控件存在但处于禁用态」——典型是输入框为空的「发送」按钮。
pub const VERDICT_WIDGET_DISABLED: &str = "widget_disabled";
/// 「控件存在且可用，但像素没变」——像素差不是可靠断言通道。
pub const VERDICT_NO_VISUAL_CHANGE: &str = "no_visual_change";
/// 「该点位确实无控件」——正常信息，不是注入失败。
pub const VERDICT_NO_WIDGET_AT_POINT: &str = "no_widget_at_point";

/// 每档的**可执行建议**（模型读到就能改动作，而不是重复同一个失败点击）。
pub const HINT_OUTSIDE_CLIENT_AREA: &str =
    "该控件位于注入靶点的客户区之外（典型：标题栏的最小化/最大化/关闭按钮、窗口边框）。\
     鼠标注入通道只能打到客户区，重复试同一点注定无效：窗口级动作请改用 desktop_close，\
     或改用 UIA Invoke（若该按钮可 invoke），不要重试。";
pub const HINT_WIDGET_DISABLED: &str =
    "控件存在但当前处于**禁用态**（IsEnabled=false），点击不会产生任何响应。\
     请先满足它的使能条件（典型：输入框里填入内容后「发送」按钮才会启用），再点击一次。";
pub const HINT_NO_VISUAL_CHANGE: &str =
    "控件存在且可用，但像素未变化 —— 说明该控件的响应不体现在像素差异上（或差异低于噪声底）。\
     请改用 UI 树属性断言（如 is_invokable / name / enabled）确认效果，而不是靠截图比对。";
pub const HINT_NO_WIDGET_AT_POINT: &str =
    "该点位确实没有控件（UIA 落点取证未命中任何元素）。请重新调用 desktop_snapshot 拿新的元素 \
     label，不要继续用目测坐标重试同一点。";

// ───────────────── 滚动（desktop_batch scroll op）的语义常量 ─────────────────

/// 「滚动确实让画面动了」。
///
/// 与 [`ClickVerdict::Changed`] 的字符串值**故意相同**（`"changed"`）：
/// 上层（含 `batch_note_signature`）不必区分「点击变了」还是「滚动变了」，
/// 两者的下一步动作完全一致（用截图/snapshot 复核）。
pub const VERDICT_SCROLL_CHANGED: &str = "changed";
/// 「已经滚到顶/底」——画面本就不该变，**这不是失败**。
pub const VERDICT_AT_BOUNDARY: &str = "at_boundary";

pub const HINT_AT_BOUNDARY: &str =
    "已滚到顶/底（画面本就不该变）。这不是失败；需要继续找内容请改用 desktop_snapshot 看完整元素树，\
     或滚动反方向。";

pub const HINT_SCROLL_NO_VISUAL_CHANGE: &str =
    "滚动消息已发出，但像素未达噪声底，且没有 UIA 百分比证据可判定是否到边界。\
     先 desktop_snapshot 确认滚动后的元素位置是否变化；若确实无变化，试试加大 amount（page）\
     或换滚动锚点（先 click 到可滚动区域内再 scroll）。";

/// 滚动方向的规范化解析（纯函数，可单测）：返回 `'static` 的规范值，非法值 `None`。
///
/// 为什么只认四个方向：滚轮是**一维**输入，`diagonal` 之类的值无法映射到单个
/// `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` 消息，静默降级成某一个方向只会让模型
/// 以为「斜着滚了」。因此非法值必须报错并列全合法取值。
pub fn parse_scroll_direction(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "up" => Some("up"),
        "down" => Some("down"),
        "left" => Some("left"),
        "right" => Some("right"),
        _ => None,
    }
}

/// 幅度档规范化（纯函数）：`line` / `page`，缺省与非法值都落在 `page`。
///
/// 默认 `page` 的理由：桌面程序的真实诉求是「一屏一屏看长列表」，
/// `line` 档在动辄 40 行的设置面板/工具列表上一次只挪两三行，模型往往要滚十几次，
/// 每次都是一轮工具往返。`page` 把默认次数压到 1 次。
pub fn normalize_scroll_amount(raw: Option<&str>) -> &'static str {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("line") | Some("small") | Some("lines") => "line",
        _ => "page",
    }
}

/// 滚动次数：缺省按幅度档取（`line`=3、`page`=1），并钳到 `1..=10`（纯函数，可单测）。
///
/// 上界 10 的理由：每次 `PostMessage` 之间要留 30ms 让目标逐条处理，
/// 10 次已是 ~300ms；再大就会把 `desktop_batch` 单步拖到秒级，且滚动量早已越过整页。
pub fn clamp_scroll_times(raw: Option<u32>, amount: &str) -> u32 {
    let default = if amount == "line" { 3 } else { 1 };
    raw.unwrap_or(default).clamp(1, 10)
}

/// 把两次「percent 是否变化」的判定合并（`None` = 该次不可判定，不参与结论）。
fn merge_percent_changed(acc: Option<bool>, next: Option<bool>) -> Option<bool> {
    match (acc, next) {
        (Some(a), Some(b)) => Some(a || b),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// 不支持的 op 的报错文案（纯函数，可单测）。
///
/// 为什么抽出来：这句文案是模型「发现能力」的主要途径之一（模型常先试一个 op 名，
/// 读报错再改）。因此它必须**显式枚举**当前支持的 op，且新增 op 时忘记同步会被单测抓住。
pub fn unsupported_op_message(other: &str) -> String {
    format!(
        "不支持的 op: \"{other}\"。点击/滚动请用：click / scroll；\
         输入请用 type / press_key；观察请用 screenshot / wait"
    )
}

/// 滚动回执的**纯逻辑内核**（无 Win32 / 无 COM，可穷举单测）。
///
/// 判定顺序（顺序本身是设计决策）：
/// 1. 像素已达噪声底倍数 → `changed`（画面确实动了，语义正确性仍需复核）；
/// 2. 像素没动 **且 UIA 明确报告百分比前后未变**（`Some(false)`）→ `at_boundary`；
/// 3. 其余（像素没动但没有 UIA 证据，或 UIA 说变了却没画面变化）→ `no_visual_change`。
///
/// ⚠️ 关键区分：`percent_changed == None` **不是**「没变」，而是「不可判定」。
/// 把它当 `false` 会凭空造出 `at_boundary`，让模型误以为「已经到底了」而放弃继续找内容 ——
/// 这是本函数最重要的一条防线。
pub fn classify_scroll(
    diff: Option<f64>,
    sham_baseline: f64,
    percent_changed: Option<bool>,
) -> &'static str {
    let Some(d) = diff else {
        // 抓图失败 → 纯靠 UIA 证据（没有证据就只能给 no_visual_change）
        return match percent_changed {
            Some(true) => VERDICT_SCROLL_CHANGED,
            Some(false) => VERDICT_AT_BOUNDARY,
            None => VERDICT_NO_VISUAL_CHANGE,
        };
    };
    if d > sham_baseline.max(0.0) * super::policy::RECEIPT_SHAM_MULTIPLIER {
        return VERDICT_SCROLL_CHANGED;
    }
    match percent_changed {
        Some(false) => VERDICT_AT_BOUNDARY,
        _ => VERDICT_NO_VISUAL_CHANGE,
    }
}

/// 客户区边界判定（纯函数，可穷举单测）。
///
/// 语义：`(client_x, client_y)` 落在 `[0, cw) × [0, ch)` 之外即「越界」——
/// 右/下边界取开区间，因为 `x == cw` 已超出最后一个像素。
pub fn is_outside_client_rect(client_x: i32, client_y: i32, cw: i32, ch: i32) -> bool {
    client_x < 0 || client_y < 0 || client_x >= cw || client_y >= ch
}

/// 越界溢出量（各轴超出的像素数，未越界的分量为 0；纯函数，可单测）。
///
/// 只报告「越出」的方向，避免把「左越界 16px」与「右越界 16px」混为一谈：
/// 前者常见于标题栏按钮（y<0），后者常见于窗宽变化后的陈旧坐标。
pub fn client_overflow(client_x: i32, client_y: i32, cw: i32, ch: i32) -> (i32, i32) {
    let x = if client_x < 0 {
        -client_x
    } else if client_x >= cw {
        client_x - cw + 1
    } else {
        0
    };
    let y = if client_y < 0 {
        -client_y
    } else if client_y >= ch {
        client_y - ch + 1
    } else {
        0
    };
    (x, y)
}

/// 四档判定的**纯逻辑内核**（无 Win32 调用，可穷举单测）。
///
/// 判定顺序即优先级（顺序本身是设计决策，勿调换）：
/// 1. 客户区越界 → `outside_client_area`。**必须排第一**：靶点客户区之外的坐标
///    连「有没有控件」都问不出来（UIA 落点查询也无意义），而且这是模型最容易
///    误读的档（旧实现把它错报成 `no_widget_at_point`）。
/// 2. 命中且 `enabled == false` → `widget_disabled`。
/// 3. 命中且可用 → `no_visual_change`（控件在，只是像素没动）。
/// 4. 未命中 → `no_widget_at_point`（真的没控件）。
///
/// 返回 `(verdict, hint)`：两者必须成对出现，否则模型只看到「为什么失败」却不知道
/// 「下一步做什么」——这正是会话 cb6fcc1d 里模型写「标题栏不在注入靶点范围内」
/// 只能靠猜的根本原因。
pub fn classify_click_miss(
    in_client: bool,
    hit: Option<&probe::HitElement>,
) -> (&'static str, &'static str) {
    if !in_client {
        return (VERDICT_OUTSIDE_CLIENT_AREA, HINT_OUTSIDE_CLIENT_AREA);
    }
    match hit {
        Some(h) if !h.enabled => (VERDICT_WIDGET_DISABLED, HINT_WIDGET_DISABLED),
        Some(_) => (VERDICT_NO_VISUAL_CHANGE, HINT_NO_VISUAL_CHANGE),
        None => (VERDICT_NO_WIDGET_AT_POINT, HINT_NO_WIDGET_AT_POINT),
    }
}

/// 取注入靶点客户区尺寸 `(width, height)`。
///
/// 失败返回 `None`（不报错）：这是**诊断加分项**，拿不到尺寸时上层按
/// 「在客户区内」继续走 UIA 取证，绝不因为尺寸查询失败而让点击返回 ApiFailed。
fn target_client_size(target: HWND) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: rect 是栈上有效 RECT；target 已由 ensure_target_alive 校验过。
    unsafe { GetClientRect(target, &mut rect) }.ok()?;
    Some((
        rect.right.saturating_sub(rect.left),
        rect.bottom.saturating_sub(rect.top),
    ))
}

/// 客户区坐标 → 屏幕坐标（`ClientToScreen` 直接原地换算）。
///
/// 与 [`frame_xy_to_target_client`] 里的 `ClientToScreen(0,0)` 用法一致：
/// 返回值是 BOOL 而非 Result，FALSE 必须降级为 `None`（**绝不猜**）。
fn client_to_screen_checked(target: HWND, x: i32, y: i32) -> Option<POINT> {
    let mut p = POINT { x, y };
    // SAFETY: p 是栈上有效 POINT，函数原地写入屏幕坐标。
    let ok = unsafe { ClientToScreen(target, &mut p) }.as_bool();
    ok.then_some(p)
}

/// 实际的注入动作 + 像素回执 + 回执率登记（两条点击路径共用）。
///
/// 入参 `client_x/client_y` **必须已完成坐标换算**（本函数不做任何换算）。
fn inject_click_at(
    session: &DesktopSession,
    cap: &Capability,
    client_x: i32,
    client_y: i32,
    expect_change: bool,
) -> Result<Value, String> {
    let target = cap.inject_target.hwnd();

    // 物理光标零位移的**前置证据**（验收要求）：注入全程不得移动物理光标。
    let cursor_before = inject::cursor_pos().ok();
    // 前台窗口不变的前置证据
    // SAFETY: GetForegroundWindow 只读查询。
    let fg_before = unsafe { GetForegroundWindow() };

    let sham = session.sham_baseline()?;
    let opts = MouseOpts {
        expect_change,
        sham_baseline: sham,
        ..Default::default()
    };

    let result = inject::click(target, client_x, client_y, &opts);
    let result = match result {
        Ok(r) => r,
        Err(InjectError::NotEffective { diff, sham_baseline, verdict: inject_verdict }) => {
            // ───────── 四档语义取证（PCT 阶段三） ─────────
            // 旧实现直接回显 `no_widget_at_point`，把「越界」「禁用」两种**完全不同的
            // 事实**都说成「无控件」——会话 cb6fcc1d 里 4 次该 verdict 有 2 次是误判，
            // 模型因此以为按钮不存在或靠猜得出「标题栏不在注入靶点范围内」。
            // 现在按「先边界、后 UIA」的顺序取证，事实与建议成对返回。
            let (cw, ch) = match target_client_size(target) {
                Some(size) => size,
                // 拿不到客户区尺寸：无法断言越界，按「在客户区内」继续 UIA 取证。
                None => (i32::MAX, i32::MAX),
            };
            let in_client = !is_outside_client_rect(client_x, client_y, cw, ch);
            let overflow = client_overflow(client_x, client_y, cw, ch);

            // 越界时**不查 UIA**：客户区外没有可归属的元素，查了也只是浪费一次跨进程 COM 往返。
            let hit = if in_client {
                client_to_screen_checked(target, client_x, client_y)
                    .and_then(|p| probe::element_from_point(p.x, p.y))
            } else {
                None
            };

            let (self_verdict, hint) = classify_click_miss(in_client, hit.as_ref());

            return Ok(json!({
                "expect_change": expect_change,
                "client_xy": { "x": client_x, "y": client_y },
                "target_hwnd": target.0 as usize,
                "sham_baseline": sham_baseline,
                "diff": diff,
                // 原注入层 verdict 保留（改名 `inject_verdict`），便于对照新旧语义
                "inject_verdict": inject_verdict,
                "verdict": self_verdict,
                "effective": false,
                "hit_element": match &hit {
                    Some(h) => h.to_json(),
                    None => Value::Null,
                },
                "overflow": { "x": overflow.0, "y": overflow.1 },
                "client_size": { "width": cw, "height": ch },
                "hint": hint,
                "note": "已设置 expect_change=true 但画面变化未达噪声底门禁。\
                         本 verdict 由 UIA 落点取证得出（不是注入失败）：\
                         outside_client_area=靶点客户区之外、widget_disabled=控件禁用、\
                         no_visual_change=控件存在但像素未变、no_widget_at_point=确实无控件。\
                         请先读 hint，不要盲目重试同一点。",
            }));
        }
        Err(e) => return Err(format!("{e}")),
    };

    // 登记回执率（供 cursor_pos_guarded 启发式使用）
    probe::record_inject_outcome(target, result.effective);

    // 物理光标与前台窗口的**事后核对**：任何位移都说明有人动了真实输入设备（不该发生）
    let cursor_after = inject::cursor_pos().ok();
    // SAFETY: 只读查询。
    let fg_after = unsafe { GetForegroundWindow() };

    let mut v = result.to_summary();
    if let Some(o) = v.as_object_mut() {
        o.insert("no_side_effects".to_string(), json!({
            "cursor_moved": match (cursor_before, cursor_after) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            },
            "foreground_changed": fg_before != fg_after,
        }));
    }
    Ok(v)
}

/// 执行一次文本输入（**仅 CDP 通道**）。
async fn do_type(session: &DesktopSession, text: &str) -> Result<Value, String> {
    let cap = session.capability()?;
    let opts = KeyboardOpts {
        cdp_port: session.cdp_port(),
        channel: cap.keyboard_channel,
    };
    if !opts.has_cdp() || !cap.can_type_text() {
        // 关键：明确「不支持」，绝不用原生通道试一把（P0-A 已证明全灭）
        return Err(format!(
            "{}\n（capability.keyboard_channel=\"{}\", cdp_available={}）",
            unsupported_keyboard_reason(&cap.framework_hint),
            cap.keyboard_channel.as_str(),
            cap.cdp_available
        ));
    }
    if text.is_empty() {
        return Ok(json!({ "skipped": true, "reason": "空文本，未发送任何内容" }));
    }
    match inject::type_text_async(text, &opts).await {
        Ok(r) => Ok(r.to_summary()),
        Err(e) => Err(format!("{e}")),
    }
}

/// 执行一次按键（**仅 CDP 通道**）。
async fn do_press_key(session: &DesktopSession, combo: &str) -> Result<Value, String> {
    let cap = session.capability()?;
    let opts = KeyboardOpts {
        cdp_port: session.cdp_port(),
        channel: cap.keyboard_channel,
    };
    if !opts.has_cdp() {
        return Err(format!(
            "{}\n（capability.keyboard_channel=\"{}\", cdp_available={}）",
            unsupported_keyboard_reason(&cap.framework_hint),
            cap.keyboard_channel.as_str(),
            cap.cdp_available
        ));
    }
    if combo.trim().is_empty() {
        return Err("press_key 需要 `key`（如 Enter / Tab / Ctrl+Shift+P）".to_string());
    }
    match inject::press_key_async(combo, &opts).await {
        Ok(r) => Ok(r.to_summary()),
        Err(e) => Err(format!("{e}")),
    }
}

// ───────────────────────── 6. desktop_get_debug_state ─────────────────────────

/// `desktop_get_debug_state`：进程存活 + 诊断日志增量 + 能力矩阵（只读）。
pub async fn desktop_get_debug_state(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_get_debug_state";
    let tail_lines = arg_i64(args, &["tail_lines", "tailLines", "lines"])
        .unwrap_or(40)
        .clamp(1, 500) as usize;

    let key = session_key_from_args(args, host_session_id(ctx));
    let manager = global_desktop_manager();
    let session = manager.get(&key);

    let tail = read_diag_tail(tail_lines);
    let data = match &session {
        Some(s) => {
            let alive = s.is_alive();
            let cap = s.capability().ok();
            debug_state_session_payload(&cap, alive, tail)
        }
        None => json!({
            "session_found": false,
            "known_sessions": manager.keys(),
            "diag_tail": tail,
            "hint": format!(
                "会话 \"{key}\" 不在注册表中。若进程已退出，会自动摘除；\
                 若从未启动过，请先调用 desktop_launch。"
            ),
        }),
    };
    Ok(ok_json(TOOL, session.as_deref(), data))
}

/// `desktop_get_debug_state` 「会话存在」分支的返回体 `data`（**纯函数**，可穷举单测）。
///
/// ⚠️ 这里**不再**重复 `capability` 与完整 `strategy`：信封（`ok_json`）已在顶层注入
/// 完整 `capability`(673 字符) + `strategy`(349 字符)，旧实现又在 `data` 里放一遍，
/// 实测单次 8,902 字符中 `capability` 出现了 **3 次**（顶层 + `data.capability` + `data.strategy` 的重叠字段）。
/// 现在 `data.strategy` 只保留与顶层**不重叠**的排障字段（见 [`debug_strategy_json`]）。
pub(crate) fn debug_state_session_payload(
    cap: &Option<Capability>,
    alive: bool,
    tail: Value,
) -> Value {
    json!({
        "session_found": true,
        "alive": alive,
        "stdout": {
            "implemented": false,
            "reason": "本期未接管子进程 stdout/stderr（CreateProcessW 未建立管道）。\
                       目标程序的输出请在 desktop_debug.log 与程序自身日志中查看。",
        },
        "diag_tail": tail,
        "capability_ready": cap.is_some(),
        "strategy": cap.as_ref().map(debug_strategy_json),
    })
}

/// `desktop_get_debug_state` 里的 `strategy` 摘要：**只保留顶层 `strategy` 没有的字段**。
///
/// 为什么不是 `strategy_json`：信封已注入完整 strategy（9 字段）。这里再放一份完整的，
/// 单次返回就吃掉 349 字符纯重复。真正只有 debug_state 需要看的是：
/// - `inject_target_hwnd`：排障时核对注入靶点是否被重建（顶层 strategy 也有，但值不同源时最有价值）—— 保留以便一处看全；
/// - `mouse_channel` / `mouse_enabled` / `warnings`：与顶层同名同值，**但**顶层字段名是
///   `capability.mouse_channel` 与顶层 `warnings`，路径不同；debug_state 是排障入口，
///   集中一处比让模型自己拼更省往返。
///
/// 其余字段（`capture_channel` / `keyboard_channel` / `can_type_text` /
/// `inject_target_kind` / `coordinate_only`）与顶层完全重复，一律不返回。
fn debug_strategy_json(cap: &Capability) -> Value {
    let s = recommend_strategy(cap);
    json!({
        "inject_target_hwnd": s.inject_target.hwnd().0 as usize,
        "mouse_channel": s.mouse_channel,
        "mouse_enabled": s.mouse_enabled,
        "warnings": s.warnings,
    })
}

/// 读诊断日志尾部（**日志是排障的唯一现场证据**，必须能一键拿到）。
fn read_diag_tail(lines: usize) -> Value {
    let path = diag::log_path_hint();
    let p = Path::new(&path);
    match std::fs::read_to_string(p) {
        Ok(content) => {
            let all: Vec<&str> = content.lines().collect();
            let start = all.len().saturating_sub(lines);
            json!({
                "path": path,
                "total_lines": all.len(),
                "lines": &all[start..],
            })
        }
        Err(e) => json!({
            "path": path,
            "error": format!("读取失败: {e}"),
            "hint": "日志尚未产生（本进程还没走过 desktop 链路）或目录不可写",
        }),
    }
}

// ───────────────────────── 7. desktop_close ─────────────────────────

/// `desktop_close`：**精确 PID + Job Object** 终止会话（写操作）。
///
/// 绝不按进程名通配：`taskkill /IM Foo.exe` 会连带杀掉用户自己开的同名程序，
/// 这是不可接受的误伤面（与全局「进程生命周期安全红线」一致）。
pub async fn desktop_close(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_close";
    let key = session_key_from_args(args, host_session_id(ctx));
    let manager = global_desktop_manager();

    let before = manager.get(&key);
    let pid = before.as_ref().map(|s| s.pid());
    let desktop_name = before.as_ref().map(|s| s.desktop_name().to_string());

    // 记录关闭前的能力矩阵，便于在返回里保留最后一份现场
    let last_cap = before.as_ref().and_then(|s| s.capability().ok());

    let closed = manager.close(&key);
    if !closed {
        let data = json!({
            "closed": false,
            "known_sessions": manager.keys(),
            "hint": format!("会话 \"{key}\" 不存在（可能已关闭或进程已自行退出）"),
        });
        return Ok(ok_json(TOOL, None, data));
    }

    // 关闭后反向校验：进程必须真的没了（Job Object 关闭 → KILL_ON_JOB_CLOSE）
    let still_alive = match pid {
        Some(p) => wait_pid_gone(p, 3000),
        None => true,
    };

    let data = json!({
        "closed": true,
        "pid": pid,
        "desktop_name": desktop_name,
        "process_fully_terminated": still_alive,
        "last_capability": last_cap.as_ref().map(capability_json),
        "note": "已通过 Job Object 终止整个进程树（精确到本会话派生的进程），\
                 未按进程名通配，不会影响用户自己开的同名程序。",
    });

    // 会话关闭事件：前端据此清空正在观看的画面（避免面板停留在已死的会话上）。
    emit_to_host(
        ctx,
        "desktop:session_closed",
        json!({ "session_key": key }),
    );

    Ok(ok_json(TOOL, None, data))
}

/// 轮询等待 PID 消失（返回 true = 已消失）。
///
/// 用 `OpenProcess` + `GetExitCodeProcess` 判定，而不是「按名字查进程列表」：
/// 精确到 pid，避免同名进程造成误判。
fn wait_pid_gone(pid: u32, timeout_ms: u64) -> bool {
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        // SAFETY: 只读查询进程状态；句柄成对关闭。
        let alive = unsafe {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => {
                    let mut code = 0u32;
                    let ok = GetExitCodeProcess(h, &mut code).is_ok();
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                    ok && code == STILL_ACTIVE
                }
                // 打不开句柄 = 进程已消失（或权限不足，此时按已消失处理并在上层留痕）
                Err(_) => false,
            }
        };
        if !alive {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

// ───────────────────────── 8. desktop_abort ─────────────────────────

/// `desktop_abort`：清理注入残留（写操作，但**不杀进程**）。
///
/// 作为诚实的说明：本域的注入**不产生系统级残留** —— 全部通过 `PostMessage`
/// 投递到目标窗口消息队列（不碰物理光标、不改前台窗口、不装钩子）。
/// 因此「清理残留」实际要做的是清掉**进程内的判定缓存**，避免过期结论污染后续判断：
/// 1. 探测层能力/靶点缓存（`clear_cache`）；
/// 2. 会话内的噪声底缓存（重测，因为环境可能已变）；
/// 3. 回执率统计（重置，避免把「之前的空点」算进防伪推断）。
pub async fn desktop_abort(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_abort";
    let key = session_key_from_args(args, host_session_id(ctx));
    let session = global_desktop_manager().get(&key);

    probe::clear_cache();

    let mut cleared = json!({
        "probe_cache": true,
    });

    if let Some(s) = &session {
        // 噪声底重测（旧值可能来自另一个 DPI 或另一个界面状态）
        s.reset_sham_baseline();
        cleared["sham_baseline"] = json!("已重置，下次点击会重新实测");
        // 能力矩阵重新探测（skip_cache=true 强制走真实路径）
        let reprobe = s.refresh_capability(true);
        cleared["capability_reprobed"] = json!(reprobe.is_ok());
        if let Err(e) = &reprobe {
            cleared["capability_error"] = json!(e);
        }
        // API 缺口（如实告知，不假装清过）：probe.rs 目前只提供 record_inject_outcome /
        // inject_echo_of，**没有**单句柄清零入口，因此回执率累计无法在此重置。
        // 影响面有限：cursor_pos_guarded 需要「连续 ≥3 次低回执」才翻转，
        // 而清掉噪声底 + 强制重探已足以让后续点击用新的判定基线。
        cleared["inject_echo_stats"] = json!(
            "未清理（probe.rs 未提供单句柄清零 API）。若需彻底重来，请 desktop_close 后重新 desktop_launch"
        );
    }

    let data = json!({
        "cleared": cleared,
        "session_kept": session.is_some(),
        "note": "本操作**不终止进程、不关闭隐藏桌面**（那是 desktop_close 的职责）。\
                 注入通过 PostMessage 投递，不移动物理光标、不改前台窗口、不安装钩子，\
                 因此系统级无残留可清；这里清的是进程内判定缓存，避免过期结论误导后续操作。",
    });
    Ok(ok_json(TOOL, session.as_deref(), data))
}

// ───────────────────────── 9. desktop_list_sessions ─────────────────────────

/// `desktop_list_sessions`：列出当前**所有活跃**的隐藏桌面会话（只读）。
///
/// 为什么需要它（`desktop_probe` 覆盖不到的场景）：
/// `desktop_probe` 在未传 `session_key` 时会回退到默认键，键不存在就直接报错，
/// 因此**没有任何工具能回答「现在到底有哪些会话活着」**。前端面板在页面刷新、
/// 或 Agent 早已启动会话而用户后点开面板时，拿不到 key 就永远是空白画面。
///
/// 行为说明：
/// - 用 `keys()` 取全部键，再逐个 `get_alive()` 过滤；
/// - `get_alive` 会**顺带摘除**已死会话 —— 这是期望行为（清理死会话，避免被永久复用），
///   因此本工具同时兼具「探活 + 惰性 GC」效果；
/// - 不传 key、不带 session 区块：返回的是**列表**，`session` 单数区块会造成误导。
pub async fn desktop_list_sessions(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    const TOOL: &str = "desktop_list_sessions";
    // 参数目前不参与逻辑，但保留解析以便未来过滤（例如只列某个宿主会话的会话）
    let _ = session_key_from_args(args, host_session_id(ctx));

    let manager = global_desktop_manager();
    let all_keys = manager.keys();

    let mut alive: Vec<Value> = Vec::new();
    for key in &all_keys {
        // get_alive 会在会话已死时摘除该条目，故这一步同时完成过滤与清理。
        let Some(s) = manager.get_alive(key) else {
            continue;
        };
        alive.push(json!({
            "session_key": s.key,
            "pid": s.pid(),
            "window_title": s.window_title(),
            "desktop_name": s.desktop_name(),
        }));
    }

    let count = alive.len();
    let scanned = all_keys.len();
    let data = json!({
        "sessions": alive,
        "count": count,
        "scanned_count": scanned,
        "note": "只列出**目标进程仍存活**的会话；扫描过程中已死的会话会被顺带清理（不影响用户自己开的程序）。\
                 若列表为空，说明当前没有活跃会话，请先 desktop_launch。",
    });
    // 不传 session：本工具面向全集，单一会话区块会误导调用方。
    Ok(ok_json(TOOL, None, data))
}

// ───────────────────────── 契约单测（不依赖真实程序） ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // 滚动相关类型在 probe 模块里，测试里用非限定名更贴近生产写法
    use super::probe::{
        scroll_amounts_for, ScrollOutcome, Scrollability, ScrollAmount_LargeDecrement,
        ScrollAmount_LargeIncrement, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
        ScrollAmount_SmallIncrement,
    };
    use std::sync::Arc;
    use crate::tools::ToolCtx;

    /// 构造一个「无宿主」的最小 ToolCtx（与前端命令、单测的用法一致）
    fn ctx() -> ToolCtx {
        ToolCtx {
            workspace: std::env::temp_dir(),
            sandbox_root: None,
            command_timeout: std::time::Duration::from_secs(10),
            temp: None,
            host: None,
            event_id: None,
            message_id: None,
            proxy_url: None,
        }
    }

    // ── 滚动：纯逻辑内核（不依赖真实窗口/COM）──

    #[test]
    fn test_scroll_amounts_for_four_directions() {
        // Scroll 签名是 (horizontalamount, verticalamount) —— 必须按 (h, v) 返回
        let no = ScrollAmount_NoAmount;
        assert_eq!(
            scroll_amounts_for("down", true),
            Some((no, ScrollAmount_LargeIncrement))
        );
        assert_eq!(
            scroll_amounts_for("up", true),
            Some((no, ScrollAmount_LargeDecrement))
        );
        assert_eq!(
            scroll_amounts_for("right", true),
            Some((ScrollAmount_LargeIncrement, no))
        );
        assert_eq!(
            scroll_amounts_for("left", true),
            Some((ScrollAmount_LargeDecrement, no))
        );
        // line 档用 Small*
        assert_eq!(
            scroll_amounts_for("down", false),
            Some((no, ScrollAmount_SmallIncrement))
        );
        assert_eq!(
            scroll_amounts_for("up", false),
            Some((no, ScrollAmount_SmallDecrement))
        );
        // 不走的那一轴必须是 NoAmount（不能省略）
        assert_eq!(scroll_amounts_for("down", true).unwrap().0, ScrollAmount_NoAmount);
        // 非法方向 → None（不猜）
        assert_eq!(scroll_amounts_for("diagonal", true), None);
        assert_eq!(scroll_amounts_for("", false), None);
    }

    #[test]
    fn test_scrollability_can_scroll() {
        let both = Scrollability {
            vertical: true,
            horizontal: true,
            supported: true,
        };
        assert!(both.can_scroll("up") && both.can_scroll("down"));
        assert!(both.can_scroll("left") && both.can_scroll("right"));
        // 非法方向即便 supported 也是 false
        assert!(!both.can_scroll("diagonal"));

        let v_only = Scrollability {
            vertical: true,
            horizontal: false,
            supported: true,
        };
        assert!(v_only.can_scroll("down"));
        assert!(!v_only.can_scroll("right"), "horizontal=false 时右滚必须不可用");

        // 不支持时任何方向都 false（不能因为 bool 恰好为 true 就放行）
        let unsupported = Scrollability {
            vertical: true,
            horizontal: true,
            supported: false,
        };
        assert!(!unsupported.can_scroll("down"));
        assert!(!unsupported.can_scroll("right"));

        // 默认值 = 全 false（探测失败时的语义）
        let d = Scrollability::default();
        assert!(!d.supported && !d.vertical && !d.horizontal);
    }

    #[test]
    fn test_scrollability_is_horizontal_direction() {
        assert!(Scrollability::is_horizontal_direction("left"));
        assert!(Scrollability::is_horizontal_direction("right"));
        assert!(!Scrollability::is_horizontal_direction("up"));
        assert!(!Scrollability::is_horizontal_direction("down"));
        assert!(!Scrollability::is_horizontal_direction("diagonal"));
    }

    #[test]
    fn test_scroll_outcome_percent_changed() {
        // 前后都拿不到 → None（不可判定，**不是「没变」**）
        let none = ScrollOutcome::default();
        assert_eq!(none.percent_changed(), None);

        // 垂直变了 → Some(true)
        let moved = ScrollOutcome {
            supported: true,
            percent_before: (Some(10.0), None),
            percent_after: (Some(40.0), None),
            ..
Default::default()
        };
        assert_eq!(moved.percent_changed(), Some(true));

        // 垂直未变 → Some(false)：这是「到边界」的证据
        let stuck = ScrollOutcome {
            supported: true,
            percent_before: (Some(0.0), None),
            percent_after: (Some(0.0), None),
            ..Default::default()
        };
        assert_eq!(stuck.percent_changed(), Some(false));

        // 末位抖动（< 0.01 个百分点）必须视作「未变」
        let jitter = ScrollOutcome {
            supported: true,
            percent_before: (Some(50.0), None),
            percent_after: (Some(50.005), None),
            ..Default::default()
        };
        assert_eq!(jitter.percent_changed(), Some(false), "抖动不得当成滚动成功");

        // 只有一轴有数据时，用该轴结论（另一轴 None 不参与）
        let v_only = ScrollOutcome {
            supported: true,
            percent_before: (Some(10.0), None),
            percent_after: (Some(20.0), None),
            ..Default::default()
        };
        assert_eq!(v_only.percent_changed(), Some(true));

        // 两轴都有数据：任一轴变了就算变了
        let h_moved = ScrollOutcome {
            supported: true,
            percent_before: (Some(0.0), Some(0.0)),
            percent_after: (Some(0.0), Some(80.0)),
            ..Default::default()
        };
        assert_eq!(h_moved.percent_changed(), Some(true));
    }

    #[test]
    fn test_parse_scroll_direction_four_legal_values() {
        assert_eq!(parse_scroll_direction("up"), Some("up"));
        assert_eq!(parse_scroll_direction("down"), Some("down"));
        assert_eq!(parse_scroll_direction("left"), Some("left"));
        assert_eq!(parse_scroll_direction("right"), Some("right"));
        // 大小写 / 空白容错（模型常写 "Down" 或带空格）
        assert_eq!(parse_scroll_direction("  DOWN "), Some("down"));
        assert_eq!(parse_scroll_direction("Up"), Some("up"));
    }

    #[test]
    fn test_parse_scroll_direction_rejects_illegal() {
        // 任务 3 验收：非法值（如 diagonal）必须被拒绝，不能静默成某个方向
        assert_eq!(parse_scroll_direction("diagonal"), None);
        assert_eq!(parse_scroll_direction(""), None);
        assert_eq!(parse_scroll_direction("updown"), None);
        assert_eq!(parse_scroll_direction("page"), None);
        assert_eq!(parse_scroll_direction("垂直"), None);
    }

    #[test]
    fn test_normalize_scroll_amount() {
        // 默认 page（长列表一屏一屏看才是主诉求）
        assert_eq!(normalize_scroll_amount(None), "page");
        assert_eq!(normalize_scroll_amount(Some("page")), "page");
        assert_eq!(normalize_scroll_amount(Some("line")), "line");
        assert_eq!(normalize_scroll_amount(Some("LINE")), "line");
        // 非法值不报错而是落回 page（amount 是可选参数，不该因笔误整步失败）
        assert_eq!(normalize_scroll_amount(Some("huge")), "page");
    }

    #[test]
    fn test_clamp_scroll_times() {
        // 缺省：line=3、page=1
        assert_eq!(clamp_scroll_times(None, "line"), 3);
        assert_eq!(clamp_scroll_times(None, "page"), 1);
        // 显式值透传
        assert_eq!(clamp_scroll_times(Some(5), "page"), 5);
        // 钳到 1..=10
        assert_eq!(clamp_scroll_times(Some(0), "page"), 1);
        assert_eq!(clamp_scroll_times(Some(999), "line"), 10);
    }

    #[test]
    fn test_classify_scroll_changed_by_pixel() {
        let sham = 0.0030;
        // 像素显著变化（> sham × 3）→ changed，即使 UIA 说没变（画面才是指挥棒）
        assert_eq!(
            classify_scroll(Some(0.0842), sham, Some(false)),
            VERDICT_SCROLL_CHANGED
        );
        assert_eq!(
            classify_scroll(Some(0.0842), sham, None),
            VERDICT_SCROLL_CHANGED
        );
    }

    #[test]
    fn test_classify_scroll_at_boundary_requires_evidence() {
        let sham = 0.0030;
        // 像素没动 **且** UIA 明确报告百分比未变 → at_boundary
        assert_eq!(
            classify_scroll(Some(0.0), sham, Some(false)),
            VERDICT_AT_BOUNDARY
        );
        // 像素没动但 UIA 说变了（如纯文本重绘慢）→ 不是 at_boundary
        assert_eq!(
            classify_scroll(Some(0.0), sham, Some(true)),
            VERDICT_NO_VISUAL_CHANGE
        );
        // ⚠️ 最关键的一条：无 UIA 证据（None）绝不能冒出 at_boundary
        assert_eq!(
            classify_scroll(Some(0.0), sham, None),
            VERDICT_NO_VISUAL_CHANGE,
            "percent_changed=None 是「不可判定」，不是「没变」—— 否则会骗模型说已到底"
        );
        // 微小抖动（低于噪声底倍数）也应按证据分流
        assert_eq!(
            classify_scroll(Some(0.004), sham, Some(false)),
            VERDICT_AT_BOUNDARY
        );
    }

    #[test]
    fn test_classify_scroll_without_frame_uses_uia_only() {
        let sham = 0.0030;
        // 抓图失败（diff=None）时只靠 UIA 证据
        assert_eq!(
            classify_scroll(None, sham, Some(false)),
            VERDICT_AT_BOUNDARY
        );
        assert_eq!(classify_scroll(None, sham, Some(true)), VERDICT_SCROLL_CHANGED);
        assert_eq!(classify_scroll(None, sham, None), VERDICT_NO_VISUAL_CHANGE);
    }

    #[test]
    fn test_unsupported_op_message_lists_scroll() {
        // 任务 3 验收：文案必须含 scroll，否则模型不知道这个能力存在
        let m = unsupported_op_message("diagonal_scroll");
        assert!(m.contains("scroll"), "不支持的 op 文案必须列出 scroll，实际={m}");
        assert!(m.contains("diagonal_scroll"), "必须回显模型给错的 op 名");
        for op in ["click", "type", "press_key", "screenshot", "wait"] {
            assert!(m.contains(op), "文案漏了既有 op `{op}`，实际={m}");
        }
    }

    #[test]
    fn test_hint_at_boundary_semantics() {
        // at_boundary 的 hint 必须明确「不是失败」，否则模型会反复重试同方向
        assert!(HINT_AT_BOUNDARY.contains("不是失败"));
        assert!(HINT_AT_BOUNDARY.contains("desktop_snapshot"));
        assert!(HINT_AT_BOUNDARY.contains("反方向"));
        // 与「到边界」互斥的另一档 hint 必须给出可执行动作
        assert!(HINT_SCROLL_NO_VISUAL_CHANGE.contains("snapshot"));
    }

    #[test]
    fn test_verdict_constants_distinct() {
        // at_boundary 必须是新档，不能与既有四档冲突
        assert_ne!(VERDICT_AT_BOUNDARY, VERDICT_OUTSIDE_CLIENT_AREA);
        assert_ne!(VERDICT_AT_BOUNDARY, VERDICT_WIDGET_DISABLED);
        assert_ne!(VERDICT_AT_BOUNDARY, VERDICT_NO_VISUAL_CHANGE);
        assert_ne!(VERDICT_AT_BOUNDARY, VERDICT_NO_WIDGET_AT_POINT);
        // changed 与 ClickVerdict::Changed 同值（有意为之）
        assert_eq!(VERDICT_SCROLL_CHANGED, "changed");
    }

    #[test]
    fn test_batch_note_signature_reads_scroll_verdict() {
        // scroll 的 verdict 必须能被指纹收集（否则说明长文永不重发，模型读不到 scroll 语义）
        let steps = vec![json!({ "op": "scroll", "scroll": { "verdict": VERDICT_AT_BOUNDARY } })];
        assert_eq!(batch_note_signature(&steps), VERDICT_AT_BOUNDARY);
    }

    #[test]
    fn test_batch_note_full_mentions_scroll_and_at_boundary() {
        assert!(BATCH_NOTE_FULL.contains("scroll"), "长文必须提到 scroll");
        assert!(BATCH_NOTE_FULL.contains(VERDICT_AT_BOUNDARY), "长文必须解释 at_boundary");
        assert!(BATCH_NOTE_FULL.contains("direction"), "长文必须说明 direction 必填");
    }

    // ── 阶段三：click 失败的四档语义（纯逻辑，无需真实窗口） ──

    /// 构造 HitElement（测试用）
    fn hit(name: &str, enabled: bool) -> probe::HitElement {
        probe::HitElement {
            name: name.to_string(),
            role: "button".to_string(),
            enabled,
        }
    }

    #[test]
    fn test_is_outside_client_rect_four_corners() {
        // 验收要求：左上越界 / 右下越界 / 左上角在内 / 边缘在内 四种情况各一例
        // 左上越界（典型：标题栏关闭按钮换算后 y=-16，即会话 cb6fcc1d 的误判源）
        assert!(
            is_outside_client_rect(600, -16, 1200, 800),
            "y<0 必须判越界"
        );
        assert!(is_outside_client_rect(-1, 100, 1200, 800), "x<0 必须判越界");
        // 右下越界
        assert!(
            is_outside_client_rect(1200, 100, 1200, 800),
            "x==cw 已超出最后一个像素，必须判越界"
        );
        assert!(is_outside_client_rect(100, 800, 1200, 800), "y==ch 必须判越界");
        // 左上角在内
        assert!(!is_outside_client_rect(0, 0, 1200, 800), "左上角 (0,0) 在客户区内");
        // 边缘在内（右下最后一个像素）
        assert!(
            !is_outside_client_rect(1199, 799, 1200, 800),
            "(cw-1, ch-1) 是客户区内最后一个像素"
        );
    }

    #[test]
    fn test_client_overflow_counts_only_exceeded_axis() {
        // 会话 cb6fcc1d 的真实坐标：标题栏关闭按钮 → client_y = -16
        assert_eq!(client_overflow(600, -16, 1200, 800), (0, 16), "只有 y 轴越界");
        assert_eq!(client_overflow(-30, 100, 1200, 800), (30, 0), "只有 x 轴越界");
        assert_eq!(client_overflow(1200, 800, 1200, 800), (1, 1), "右/下边界各超 1 像素");
        assert_eq!(client_overflow(10, 20, 1200, 800), (0, 0), "未越界时溢出必须为 0");
    }

    #[test]
    fn test_classify_outside_client_area_wins_over_hit() {
        // 优先级 1：越界判定必须在 UIA 取证之前 —— 即使拿到了 hit 也必须报越界
        // （越界时上层根本不会去查 UIA，因此 hit 恒为 None；这里额外验证优先级）
        let (v, h) = classify_click_miss(false, None);
        assert_eq!(v, VERDICT_OUTSIDE_CLIENT_AREA);
        assert!(h.contains("desktop_close"), "越界档必须指路 desktop_close: {h}");
        assert!(h.contains("不要重试"), "越界档必须劝阻重复试: {h}");

        let some = hit("发送", true);
        let (v2, _) = classify_click_miss(false, Some(&some));
        assert_eq!(
            v2, VERDICT_OUTSIDE_CLIENT_AREA,
            "越界优先级必须高于命中判定（顺序是设计决策）"
        );
    }

    #[test]
    fn test_classify_widget_disabled() {
        // 优先级 2：命中但 disabled（会话 cb6fcc1d：输入框为空时的「发送」按钮）
        let d = hit("发送", false);
        let (v, h) = classify_click_miss(true, Some(&d));
        assert_eq!(v, VERDICT_WIDGET_DISABLED);
        assert!(h.contains("禁用"), "必须点明禁用态: {h}");
        assert!(h.contains("使能条件"), "必须给出使能条件建议: {h}");
    }

    #[test]
    fn test_classify_no_visual_change() {
        // 优先级 3：命中且可用，但像素没变
        let e = hit("发送", true);
        let (v, h) = classify_click_miss(true, Some(&e));
        assert_eq!(v, VERDICT_NO_VISUAL_CHANGE);
        assert!(h.contains("UI 树"), "必须建议改用 UI 树属性断言: {h}");
    }

    #[test]
    fn test_classify_no_widget_at_point() {
        // 优先级 4：确实没控件（正常信息）
        let (v, h) = classify_click_miss(true, None);
        assert_eq!(v, VERDICT_NO_WIDGET_AT_POINT);
        assert!(
            h.contains("desktop_snapshot"),
            "必须要求重新 snapshot 拿新 label: {h}"
        );
    }

    #[test]
    fn test_four_verdicts_are_distinct_and_never_error() {
        // 四档名字互不相同（重复会导致两档永远取不到）
        let all = [
            VERDICT_OUTSIDE_CLIENT_AREA,
            VERDICT_WIDGET_DISABLED,
            VERDICT_NO_VISUAL_CHANGE,
            VERDICT_NO_WIDGET_AT_POINT,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "verdict 名字必须互不相同");
            }
        }
        // 契约：四档全部是「信息」而不是 API 失败（不该出现 Err）
        for (in_client, h) in [
            (false, None),
            (true, Some(hit("x", false))),
            (true, Some(hit("x", true))),
            (true, None),
        ] {
            let (v, hint) = classify_click_miss(in_client, h.as_ref());
            assert!(all.contains(&v), "必须是四档之一: {v}");
            assert!(!hint.is_empty(), "每档都必须带非空 hint: {v}");
        }
    }

    // ── 阶段三：desktop_batch 说明长文的按需返回 ──

    #[test]
    fn test_batch_note_signature_sorted_and_deduped() {
        // 同一 verdict 出现多次只算一次；不同 verdict 按字典序排序（保证指纹稳定）
        let results = vec![
            serde_json::json!({ "op": "click", "click": { "verdict": "no_visual_change" } }),
            serde_json::json!({ "op": "click", "click": { "verdict": "widget_disabled" } }),
            serde_json::json!({ "op": "click", "click": { "verdict": "no_visual_change" } }),
        ];
        assert_eq!(
            batch_note_signature(&results),
            "no_visual_change,widget_disabled",
            "必须去重并排序"
        );
        // 顺序颠倒后指纹必须相同（否则等于没去重）
        let mut rev = results.clone();
        rev.reverse();
        assert_eq!(batch_note_signature(&results), batch_note_signature(&rev));
    }

    #[test]
    fn test_batch_note_signature_without_click_is_none() {
        // 本批没有 click（例如纯 screenshot/wait）→ 指纹固定 "none"
        let results = vec![
            serde_json::json!({ "op": "screenshot" }),
            serde_json::json!({ "op": "wait" }),
        ];
        assert_eq!(batch_note_signature(&results), "none");
        // 顶层也支持读 verdict（label 路径可能直接挂 item 上）
        let top = vec![serde_json::json!({ "op": "click", "verdict": "changed" })];
        assert_eq!(batch_note_signature(&top), "changed");
    }

    #[test]
    fn test_batch_note_text_full_vs_short() {
        let full = batch_note_text(true, "changed");
        let short = batch_note_text(false, "changed");
        assert_eq!(full, BATCH_NOTE_FULL, "首次/变化时必须返回原长文");
        assert!(short.len() * 8 < full.len(), "短文必须显著短于长文（token 回收）");
        assert!(short.contains("changed"), "短文必须带上本次 verdict 集合: {short}");
        assert!(short.contains("说明未变"), "短文必须说明为何省略: {short}");
    }

    #[test]
    fn test_arg_parsers_tolerate_aliases_and_types() {
        let v = serde_json::json!({
            "exe": "  C:/Apps/Foo.exe  ",
            "path": "ignored",
            "cdp_port": "9333",
            "restart": "true",
            "args": "--no-sandbox",
            "hwnd": "0x1A2B",
        });
        // 别名 + trim
        assert_eq!(
            arg_str(&v, &["exe", "path"]),
            Some("C:/Apps/Foo.exe"),
            "空格必须被 trim，且优先命中第一个非空键"
        );
        // 数字字符串
        assert_eq!(arg_i64(&v, &["cdp_port"]), Some(9333));
        // bool 字符串
        assert_eq!(arg_bool(&v, &["restart"]), Some(true));
        // 单字符串 → 单元素数组
        assert_eq!(arg_str_vec(&v, &["args"]), vec!["--no-sandbox".to_string()]);
        // 十六进制句柄（十进制先失败 → 再按 hex 解析）
        assert_eq!(arg_i64(&v, &["hwnd"]), Some(0x1A2B));
        // 缺失键不得 panic
        assert_eq!(arg_str(&v, &["nope"]), None);
        assert_eq!(arg_i64(&v, &["nope"]), None);
        assert_eq!(arg_bool(&v, &["nope"]), None);
        assert!(arg_str_vec(&v, &["nope"]).is_empty());
    }

    // ───────── 精简信封（token 优化）单测 ─────────

    /// 构造一个「与真实会话同形」的完整 session 区块（字段对齐 `DesktopSession::to_json`）
    fn full_session_json() -> Value {
        serde_json::json!({
            "session_key": "s-token-opt",
            "pid": 4242,
            "alive": true,
            "exe": "C:/Apps/MyGo.exe",
            "desktop_name": "HarnessDesktop-4242",
            "hwnd": 131072,
            "window_title": "MyGo",
            "adapter": "generic",
            "cdp_port": null,
            "age_ms": 123456
        })
    }

    /// 构造一份「健康 Chromium」能力矩阵（用于对比两版信封体积）
    fn test_cap() -> Capability {
        Capability {
            is_standard_hwnd: true,
            integrity_match: true,
            uia_available: true,
            uia_names_usable: true,
            capture_channel: "print_window_full_content".to_string(),
            inject_target: probe::InjectTarget::Child {
                hwnd: HWND(1 as *mut core::ffi::c_void),
                class: "Chrome_RenderWidgetHostHWND",
                area: 1310720,
            },
            cursor_pos_guarded: false,
            cdp_available: true,
            keyboard_channel: crate::desktop::policy::KeyboardChannel::Cdp,
            framework_hint: "chromium".to_string(),
            inject_echo_rate: 0.87,
            inject_echo_samples: 15,
            uia_descendant_count: 163,
            uia_named_count: 121,
            exe_path: Some("C:/Apps/MyGo.exe".to_string()),
            window_class: "Chrome_WidgetWin_1".to_string(),
            pid: 4242,
        }
    }

    /// 核心断言：精简版**确实更小**，且关键事实一个都不能少。
    #[test]
    fn test_compact_envelope_is_smaller_and_keeps_decision_fields() {
        let cap = test_cap();
        // 用真实量级的 data（batch 单次均值约 2,542 字符 → 这里用接近的构造）
        let data = serde_json::json!({
            "requested": 2,
            "executed": 2,
            "any_error": false,
            "steps": [
                { "op": "click", "ok": true, "click": { "effective": true, "diff": 0.0421,
                  "verdict": "changed", "target_hwnd": 131072 } },
                { "op": "wait", "ok": true, "waited_ms": 300 }
            ],
            "note": "click 的 effective=true 只代表**画面变了**，不代表点中了预期控件"
        });

        let full = ok_envelope_full(
            "desktop_batch",
            Some(full_session_json()),
            Some(&cap),
            data.clone(),
        );
        let compact = ok_envelope_compact(
            "desktop_batch",
            Some(serde_json::json!({
                "session_key": "s-token-opt", "pid": 4242, "alive": true
            })),
            Some(&cap),
            data,
        );

        assert!(
            compact.len() < full.len(),
            "精简版必须更小: compact={} full={}",
            compact.len(),
            full.len()
        );
        // 真实会话中样板占 batch 返回 32%~47%，压缩后应至少省掉三成
        let saved_ratio = 1.0 - (compact.len() as f64 / full.len() as f64);
        assert!(
            saved_ratio > 0.30,
            "节省比例必须显著（实测样板占 32%~47%）: 实际 {:.1}%, compact={} full={}",
            saved_ratio * 100.0,
            compact.len(),
            full.len()
        );

        let c: Value = serde_json::from_str(&compact).expect("精简版必须是合法 JSON");
        let f: Value = serde_json::from_str(&full).expect("完整版必须是合法 JSON");

        // ① 决策必需字段必须存在（缺任何一个都会让模型做注定失败的重试）
        assert_eq!(c["ok"], json!(true));
        assert_eq!(c["tool"], json!("desktop_batch"));
        assert_eq!(c["capability"]["can_inject_mouse"], json!(true));
        assert_eq!(c["capability"]["can_type_text"], json!(true));
        assert!(c["capability"]["mouse_channel"].is_string());
        assert!(c["capability"]["keyboard_channel"].is_string());
        assert!(c["capability"]["inject_target_kind"].is_string());
        assert!(c["capability"]["coordinate_only"].is_boolean());
        // ② warnings 必须保留（不是可选字段）
        assert!(c.get("warnings").is_some(), "精简版必须带 warnings");
        assert!(c["warnings"].is_array());
        // ③ 主体 data 必须原样保留
        assert_eq!(c["data"], f["data"], "data 主体不得被精简");
        // ④ 会话只留 key/pid/alive
        assert_eq!(c["session"]["session_key"], json!("s-token-opt"));
        assert_eq!(c["session"]["pid"], json!(4242));
        assert!(c["session"].get("exe").is_none(), "精简版不得再带 exe");
        assert!(c["session"].get("desktop_name").is_none());
        assert!(c["session"].get("age_ms").is_none());
        // ⑤ 静态诊断字段与完整 strategy / diag_log 必须丢掉
        for gone in [
            "exe_path",
            "window_class",
            "inject_echo_samples",
            "uia_descendant_count",
            "framework_hint",
            "capture_channel",
            "inject_target",
        ] {
            assert!(
                c["capability"].get(gone).is_none(),
                "精简版 capability 不该再带静态字段 {gone}"
            );
        }
        assert!(c.get("strategy").is_none(), "精简版不得带完整 strategy 块");
        assert!(c.get("diag_log").is_none(), "精简版不重复 diag_log 路径");
        // ⑥ 但必须给出「全量矩阵去哪儿拿」的指路牌
        assert_eq!(c["capability_full_from"], json!("desktop_probe"));
        // ⑦ 对照：完整版反过来必须有 strategy 与 diag_log
        assert!(f.get("strategy").is_some());
        assert!(f.get("diag_log").is_some());
        assert_eq!(f["capability"]["can_inject_mouse"], json!(true));

        eprintln!(
            "[token] batch 信封：full={} 字符, compact={} 字符, 省 {:.1}%",
            full.len(),
            compact.len(),
            saved_ratio * 100.0
        );
    }

    /// 精简版 capability 的字段白名单必须**精确**为 6 项（防止以后有人偷偷加回静态字段）
    #[test]
    fn test_compact_capability_field_whitelist() {
        let cap = test_cap();
        let st = recommend_strategy(&cap);
        let v = capability_compact_json(&cap, &st);
        let mut keys: Vec<&str> = v
            .as_object()
            .expect("必须是对象")
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "can_inject_mouse",
                "can_type_text",
                "coordinate_only",
                "inject_target_kind",
                "keyboard_channel",
                "mouse_channel",
            ],
            "精简 capability 字段集一旦变动就会影响模型判断，必须显式确认"
        );

        // 顺带量化「样板本身」的体积：完整 capability+strategy vs 精简 capability。
        // 真实会话实测完整样板固定约 1,021 字符/次（含 adapter/session 等固定项）。
        let full_block = format!(
            "{}{}",
            capability_json(&cap),
            strategy_json(&st)
        );
        let compact_block = v.to_string();
        eprintln!(
            "[token] 样板体积：capability+strategy={} 字符 → 精简 capability={} 字符（省 {:.0}）",
            full_block.len(),
            compact_block.len(),
            full_block.len().saturating_sub(compact_block.len())
        );
    }

    /// 无 CDP（自绘框架）时，精简版必须仍然把「重试无效」这条事实说出来。
    ///
    /// 会话 0e7c27ad 实测：模型读到该 warnings 后 **0 次**尝试 desktop_type / desktop_key。
    #[test]
    fn test_compact_envelope_keeps_no_cdp_warning() {
        let mut cap = test_cap();
        cap.cdp_available = false;
        cap.keyboard_channel = crate::desktop::policy::KeyboardChannel::Unsupported;
        cap.uia_names_usable = false;
        cap.framework_hint = "custom_self_drawn".to_string();

        let compact = ok_envelope_compact(
            "desktop_screenshot",
            None,
            Some(&cap),
            serde_json::json!({ "uia_elements": { "items": [] } }),
        );
        let c: Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(c["capability"]["can_type_text"], json!(false));
        let warnings = c["warnings"].as_array().expect("warnings 必须是数组");
        assert!(
            warnings.iter().any(|w| w
                .as_str()
                .unwrap_or_default()
                .contains("不支持键盘与文本输入")),
            "必须告知「重试无效」: {compact}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.as_str().unwrap_or_default().contains("Name 全为空")),
            "必须告知只能按坐标点击: {compact}"
        );
    }

    // ───────── snapshot 返回体体积治理（windows 按需 / 说明去重 / 字段唯一）单测 ─────────

    /// 递归统计某个键名在 JSON 中出现的次数（体积治理的核心断言工具）。
    fn count_key(v: &Value, key: &str) -> usize {
        match v {
            Value::Object(m) => {
                let here = usize::from(m.contains_key(key));
                here + m.values().map(|x| count_key(x, key)).sum::<usize>()
            }
            Value::Array(a) => a.iter().map(|x| count_key(x, key)).sum(),
            _ => 0,
        }
    }

    /// 构造一份「真实量级」的 snapshot `data`（默认参数：非 debug、说明已去重）。
    fn snapshot_data_default(full_notes: bool) -> Value {
        snapshot_data_json(
            "MyGo",
            3,
            None,
            131072,
            serde_json::json!({ "left": 0, "top": 0, "right": 1280, "bottom": 800 }),
            serde_json::json!({
                "kind": "child", "hwnd": 131072, "class": "Chrome_RenderWidgetHostHWND",
                "area": 1024000, "note": "鼠标注入自动打在该靶点上，调用方无需也无法指定"
            }),
            ElementDetail::Compact,
            (0..6)
                .map(|i| serde_json::json!({ "label": i, "name": "btn", "role": "button",
                                             "center": [10, 20], "enabled": true }))
                .collect(),
            163,
            121,
            400,
            false,
            80,
            false,
            true,
            true,
            full_notes,
            Vec::new(),
            "chromium",
            "print_window_full_content",
        )
    }

    /// ① 默认调用：`data.windows` 不存在，但 `window_count` 存在且正确。
    #[test]
    fn test_snapshot_default_omits_windows_list_but_keeps_count() {
        let d = snapshot_data_default(true);
        assert!(
            d.get("windows").is_none(),
            "默认（非 debug）必须不返回 windows 列表: {d}"
        );
        assert_eq!(d["window_count"], json!(3), "window_count 必须保留");
        assert_eq!(d["window_title"], json!("MyGo"), "window_title 必须保留");
    }

    /// ② `debug:true` 时 `data.windows` 必须是数组（长度与 window_count 一致）。
    #[test]
    fn test_snapshot_debug_returns_windows_array() {
        let items = vec![
            serde_json::json!({ "hwnd": 1, "pid": 4242, "is_target_process": true }),
            serde_json::json!({ "hwnd": 2, "pid": 4242, "is_target_process": true }),
        ];
        let d = snapshot_data_json(
            "MyGo",
            items.len(),
            Some(items),
            1,
            json!({}),
            json!({}),
            ElementDetail::Compact,
            Vec::new(),
            0,
            0,
            0,
            false,
            80,
            false,
            false,
            false,
            true,
            Vec::new(),
            "unknown",
            "unknown",
        );
        let w = d["windows"].as_array().expect("debug:true 时 windows 必须是数组");
        assert_eq!(w.len(), 2);
        assert_eq!(d["window_count"], json!(2), "window_count 必须与列表长度一致");
    }

    /// ③ 元素说明去重：`full_notes=false` 时不含 detail_note / coordinate_note，
    ///    但必须给出 `notes_omitted` 一行提示（否则模型以为字段没实现）。
    #[test]
    fn test_snapshot_notes_omitted_when_detail_unchanged() {
        let d = snapshot_data_default(false);
        let uia = &d["uia_elements"];
        assert!(uia.get("detail_note").is_none(), "去重后不得含 detail_note");
        assert!(
            uia.get("coordinate_note").is_none(),
            "去重后不得含 coordinate_note"
        );
        assert!(
            uia["notes_omitted"].as_str().is_some_and(|s| !s.is_empty()),
            "必须留一行「已省略」提示: {uia}"
        );
    }

    /// ③-b 选中状态的三态说明：首次/模式变化时必须返回，否则模型会把「键缺失」读成「未选中」。
    #[test]
    fn test_snapshot_selection_note_explains_missing_vs_false() {
        let d = snapshot_data_default(true);
        let note = d["uia_elements"]["selection_note"]
            .as_str()
            .expect("必须返回 selection_note 说明 is_selected 的三态语义");
        // 三个关键事实必须逐字出现：缺失≠未选中、false=支持但未选中、四类 role 显式给 false
        assert!(
            note.contains("不支持选中") && note.contains("不是「未选中」"),
            "必须说清「键缺失 = 不支持选中，而不是未选中」: {note}"
        );
        assert!(
            note.contains("is_selected:false"),
            "必须给出 false 的确切语义: {note}"
        );
        assert!(
            note.contains("radio"),
            "必须点名 radio 等四类即使未选中也给 false: {note}"
        );
        assert!(
            note.contains("Indeterminate"),
            "必须说明 toggle_state 的三种取值: {note}"
        );

        // 去重路径（full_notes=false）：不返回说明本身，但必须留 notes_omitted 一行
        let dedup = snapshot_data_default(false);
        assert!(
            dedup["uia_elements"].get("selection_note").is_none(),
            "去重时不再重复返回 selection_note"
        );
        assert!(
            dedup["uia_elements"]["notes_omitted"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "去重时必须有 notes_omitted 兜底提示"
        );
    }

    /// ④ 模式切换（compact ↔ full）后说明必须重新出现 —— 这是防「坐标语义静默错配」的关键。
    #[test]
    fn test_snapshot_notes_reappear_after_mode_switch() {
        use crate::desktop::session::element_detail_sig_changed;
        // 首次（无历史）→ 必须发全量
        assert!(element_detail_sig_changed(None, "compact"));
        // 同模式第二次 → 省略
        assert!(!element_detail_sig_changed(Some("compact"), "compact"));
        // 切换 compact → full → 必须重新发全量
        assert!(element_detail_sig_changed(Some("compact"), "full"));
        assert!(element_detail_sig_changed(Some("full"), "compact"));
        // 且重新出现时内容确实随模式变化（compact 说「未返回 bounds」，full 说「bounds 是屏幕坐标」）
        let d_compact = snapshot_data_default(true);
        let d_full = snapshot_data_json(
            "MyGo",
            0,
            None,
            1,
            json!({}),
            json!({}),
            ElementDetail::Full,
            Vec::new(),
            0,
            0,
            0,
            false,
            80,
            false,
            false,
            false,
            true,
            Vec::new(),
            "unknown",
            "unknown",
        );
        let c_note = d_compact["uia_elements"]["coordinate_note"]
            .as_str()
            .expect("首次必须带 coordinate_note");
        let f_note = d_full["uia_elements"]["coordinate_note"]
            .as_str()
            .expect("首次必须带 coordinate_note");
        assert!(c_note.contains("未返回 bounds"), "compact 说明: {c_note}");
        assert!(f_note.contains("屏幕坐标"), "full 说明: {f_note}");
        assert_ne!(c_note, f_note, "两种模式的说明必须不同");
    }

    /// ⑤ **护栏**：`label_semantics` 恒存在且非空（无论是否去重说明）。
    ///
    /// 删了它会重现会话 0e7c27ad 的「region label 不 rebind → 静默打偏成
    /// no_widget_at_point」事故：模型无法从返回体看出错配。
    #[test]
    fn test_snapshot_label_semantics_always_present() {
        for full_notes in [true, false] {
            let d = snapshot_data_default(full_notes);
            let sem = d["uia_elements"]["label_semantics"]
                .as_str()
                .unwrap_or_default();
            assert!(
                !sem.is_empty(),
                "label_semantics 必须恒存在且非空（护栏，full_notes={full_notes}）"
            );
            assert!(
                sem.contains("label"),
                "label_semantics 必须讲到 label 语义（护栏）: {sem}"
            );
        }
    }

    /// ⑥ 字段去重：`a11y_force_enabled` / `uia_names_usable` 在返回体中各只出现 1 次。
    #[test]
    fn test_snapshot_deduped_fields_appear_exactly_once() {
        let d = snapshot_data_default(true);
        for key in ["a11y_force_enabled", "uia_names_usable", "window_count"] {
            assert_eq!(
                count_key(&d, key),
                1,
                "`{key}` 在整个返回体中必须只出现一次: {d}"
            );
        }
        // 元素条数只保留 uia_elements.count（外层 uia_elements_count 已删除）
        assert_eq!(count_key(&d, "uia_elements_count"), 0);
        assert_eq!(d["uia_elements"]["count"], json!(6));
        // `a11y_forced`（旧拼写）不得残留
        assert_eq!(count_key(&d, "a11y_forced"), 0);
    }

    /// ⑦ `desktop_get_debug_state`：`capability` 只在顶层（信封）出现，`data.capability` 不存在。
    #[test]
    fn test_debug_state_capability_only_in_envelope() {
        let cap = test_cap();
        let data = debug_state_session_payload(
            &Some(cap.clone()),
            true,
            json!({ "path": "x.log", "lines": [] }),
        );
        assert!(
            data.get("capability").is_none(),
            "不得再返回 data.capability（信封顶层已有）: {data}"
        );
        // strategy 只保留 4 个不重叠字段
        let st = data["strategy"].as_object().expect("strategy 必须是对象");
        let mut keys: Vec<&str> = st.keys().map(|s| s.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["inject_target_hwnd", "mouse_channel", "mouse_enabled", "warnings"],
            "data.strategy 只允许保留与顶层不重叠的字段"
        );
        // 拼上信封后，整个返回体中 `capability` 键只出现一次（顶层）
        let envelope = ok_envelope_full(
            "desktop_get_debug_state",
            Some(full_session_json()),
            Some(&cap),
            data,
        );
        let v: Value = serde_json::from_str(&envelope).unwrap();
        assert_eq!(
            count_key(&v, "capability"),
            1,
            "capability 只允许出现在顶层: {envelope}"
        );
    }

    /// ⑧ 体积回归：默认 snapshot 返回体（去重 + 无 windows + 精简信封）必须显著变小。
    ///
    /// **口径与实测基线严格对齐**：基线 4,551 字符来自 `max_elements:1`（会话 2c79532a），
    /// 因此这里也只用 1 条元素，并按**字符数**（不是 UTF-8 字节数）度量 ——
    /// 返回体含大量中文说明，用字节数会虚高约 2 倍，与实测数据不可比。
    ///
    /// 目标：**< 1,500 字符**（去掉 windows 1,777 + 精简信封 1,348 + 说明去重 389 之后）。
    #[test]
    fn test_snapshot_payload_size_under_budget() {
        let cap = test_cap();
        let mut data = snapshot_data_default(false);
        // 收缩到 1 条元素，与实测基线（max_elements:1 → 4,551 字符）同口径
        data["uia_elements"]["items"] = json!([
            { "label": 0, "name": "btn", "role": "button", "center": [10, 20], "enabled": true }
        ]);
        data["uia_elements"]["count"] = json!(1);
        let envelope = ok_envelope_compact(
            "desktop_snapshot",
            Some(json!({ "session_key": "s-token-opt", "pid": 4242, "alive": true })),
            Some(&cap),
            data,
        );
        let chars = envelope.chars().count();
        assert!(
            chars < 1_500,
            "默认 snapshot 返回体必须 < 1,500 字符（1 条元素，基线 4,551），实际 {chars}: {envelope}"
        );
        // 相对基线至少压掉 2/3
        assert!(
            chars * 3 < 4_551,
            "必须比基线 4,551 字符小 3 倍以上，实际 {chars}"
        );
    }

    #[tokio::test]
    async fn test_require_session_error_is_structured() {
        // 无会话时，错误必须是**合法 JSON 且带 ok=false**
        let c = ctx();
        let e = match require_session("desktop_batch", &serde_json::json!({}), &c) {
            Ok(_) => panic!("无会话时应当返回错误"),
            Err(e) => e,
        };
        let v: Value = serde_json::from_str(&e).expect("错误必须是合法 JSON 字符串");
        assert_eq!(v["ok"], serde_json::json!(false));
        assert_eq!(v["tool"], serde_json::json!("desktop_batch"));
        let err = v["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("desktop_launch"),
            "错误文案必须给出可执行的修复步骤（先 launch）: {err}"
        );
    }

    #[tokio::test]
    async fn test_desktop_list_sessions_returns_array_without_host() {
        // 无宿主上下文（host=None，子会话/命令式调用）也必须正常返回，不得因「没地方 emit」而失败。
        // 返回结构是前端探活兜底对接的契约，故此处锁死字段形状。
        let raw = desktop_list_sessions(&serde_json::json!({}), &ctx())
            .await
            .expect("无宿主时列举会话不应报错");
        let v: Value = serde_json::from_str(&raw).expect("必须是合法 JSON 字符串");
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["tool"], serde_json::json!("desktop_list_sessions"));
        // 列表字段必须是数组（前端直接遍历），count 与长度一致
        let sessions = v["data"]["sessions"]
            .as_array()
            .expect("data.sessions 必须是数组（前端直接遍历）");
        assert_eq!(
            v["data"]["count"].as_u64(),
            Some(sessions.len() as u64),
            "count 必须等于 sessions 长度"
        );
        // 单会话区块会误导调用方（本工具面向全集），必须不出现
        assert!(
            v.get("session").is_none(),
            "面向全集的工具不得返回单数 session 区块"
        );
        assert_eq!(v["data"]["count"], serde_json::json!(sessions.len()));
    }

    #[tokio::test]
    async fn test_desktop_close_without_session_is_idempotent_ok() {
        // 关闭不存在的会话必须幂等成功（避免前端/模型因重复关闭而失败）
        let raw = desktop_close(&serde_json::json!({ "session_key": "unit-test-missing" }), &ctx())
            .await
            .expect("关闭不存在的会话不应报错");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["data"]["closed"], serde_json::json!(false));
        assert!(v["diag_log"].as_str().is_some(), "必须回显诊断日志路径");
    }

    #[tokio::test]
    async fn test_desktop_get_debug_state_reports_missing_session() {
        let raw = desktop_get_debug_state(
            &serde_json::json!({ "session_key": "unit-test-missing", "tail_lines": 5 }),
            &ctx(),
        )
        .await
        .expect("诊断工具在无会话时也应返回结构");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["data"]["session_found"], serde_json::json!(false));
        // 明确标注 stdout 未实现，不允许含糊
        assert_eq!(v["data"]["diag_tail"]["path"].as_str().is_some(), true);
    }

    #[tokio::test]
    async fn test_desktop_abort_without_session_clears_cache() {
        let raw = desktop_abort(&serde_json::json!({}), &ctx())
            .await
            .expect("abort 在无会话时应可安全执行");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["data"]["cleared"]["probe_cache"], serde_json::json!(true));
        assert_eq!(v["data"]["session_kept"], serde_json::json!(false));
    }

    #[test]
    fn test_frame_xy_conversion_rejects_dead_target() {
        // 无效靶点句柄 → 必须报错，绝不拿未写入的 (0,0) 去算偏移
        let fake = HWND(0x1234 as *mut core::ffi::c_void);
        let r = frame_xy_to_target_client(fake, fake, 10, 10);
        assert!(r.is_err(), "失效句柄必须报错而不是返回一个假坐标");
    }

    #[test]
    fn test_screen_to_client_checked_rejects_dead_target() {
        // label 路径的注入前换算同样必须 fail-closed
        let fake = HWND(0x9999 as *mut core::ffi::c_void);
        let r = screen_to_target_client_checked(fake, 100, 200);
        assert!(r.is_err(), "失效句柄必须报错");
    }

    #[test]
    fn test_label_and_xy_paths_are_mathematically_equivalent() {
        // 交接书要求：label 路径（屏幕坐标 → client）必须与 x/y 路径（帧坐标 → client）
        // 得到**完全相同**的 client 坐标。这里用纯函数锁死该等价性（不需要真实窗口）。
        //
        // 场景：根窗口在屏幕 (100,200)，注入靶点客户区左上角在屏幕 (108,231)
        let root_rect = RECT {
            left: 100,
            top: 200,
            right: 1100,
            bottom: 900,
        };
        let target_origin = POINT { x: 108, y: 231 };

        // 元素屏幕矩形 (200,300)-(300,400) → 中心屏幕坐标 (250,350)
        let screen_x = 250;
        let screen_y = 350;
        // 同一元素的帧坐标 = 屏幕 − 根窗左上角 = (150,150) → 中心帧坐标 (150,150)
        let frame_x = screen_x - root_rect.left;
        let frame_y = screen_y - root_rect.top;
        assert_eq!((frame_x, frame_y), (150, 150));

        let xy_path = frame_to_client_pure(&root_rect, &target_origin, frame_x, frame_y);
        // label 路径：屏幕 → client = 屏幕 − 靶点客户区左上角屏幕坐标
        let label_path = (
            screen_x - target_origin.x,
            screen_y - target_origin.y,
        );
        assert_eq!(
            xy_path, label_path,
            "两条路径必须给出完全相同的 client 坐标（否则同一点位用 label 与用坐标会命中不同像素）"
        );
        // 期望值：(250-108, 350-231) = (142, 119)
        assert_eq!(xy_path, (142, 119));
    }

    #[test]
    fn test_frame_to_client_pure_handles_saturating() {
        // 极端值不得 panic（生产路径禁 unwrap/溢出 panic）
        let root = RECT {
            left: i32::MAX,
            top: 0,
            right: i32::MAX,
            bottom: 0,
        };
        let origin = POINT { x: i32::MIN, y: 0 };
        let (cx, cy) = frame_to_client_pure(&root, &origin, i32::MAX, 0);
        assert_eq!(cy, 0);
        // 溢出被封顶为 i32::MAX 而不是回绕成负数
        assert!(cx >= 0, "饱和运算不得回绕成负坐标: {cx}");
    }

    #[test]
    fn test_frame_to_png_rejects_bad_buffer() {
        let bad = capture::Frame {
            width: 4,
            height: 4,
            px: vec![0u8; 10], // 长度不足
        };
        assert!(frame_to_png(&bad).is_err(), "缓冲长度不符必须拒绝编码");

        // 正常 2x2 帧必须能编码成 PNG（89 50 4E 47 = \x89PNG）
        let good = capture::Frame {
            width: 2,
            height: 2,
            px: vec![255u8; 16],
        };
        let png = frame_to_png(&good).expect("合法帧应能编码");
        // 用 starts_with 而非字面量索引切片：本项目禁止 `&s[..n]` 形式的字面量字节切片
        // （text 模块有跨 crate 静态扫描测试，中文/emoji 上会 panic）
        assert!(
            png.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
            "必须是 PNG 魔数"
        );
    }

    // ───────── 截图参数化（token 分级）单测 ─────────

    #[test]
    fn test_plan_screenshot_defaults_to_no_ui_tree_and_no_image() {
        // 核心契约（本轮反转）：use_ui_tree 默认 **false** —— 元素树归 desktop_snapshot，
        // 本工具只负责画面。默认值层面的字段解析用 include_image 显式开跑通路径。
        let p = plan_screenshot(&serde_json::json!({ "include_image": true }))
            .expect("include_image:true 必须合法");
        assert!(!p.use_ui_tree, "use_ui_tree 默认必须为 false（元素树归 desktop_snapshot）");
        assert_eq!(p.region, None, "region 默认 None = 全窗口");
        assert_eq!(
            p.max_elements,
            probe::UIA_DEFAULT_MAX_ELEMENTS,
            "max_elements 默认必须等于 UIA_DEFAULT_MAX_ELEMENTS"
        );
        assert!(!p.include_title_bar, "标题栏条带默认剔除");
        assert!(p.save, "include_image:true 隐含 save=true");
        // 元素序列化默认 compact（单元素 453~561 字符 → 只留模型真正读的字段）
        assert_eq!(p.element_detail, ElementDetail::Compact, "元素详细度默认必须是 compact");
        // 不传任何参数 = 两者都 false（新默认组合）→ 必须报错，不能 ok:true + 空体
        assert!(
            plan_screenshot(&serde_json::json!({})).is_err(),
            "空参数必须报错：默认组合是「什么都不要」"
        );
    }

    #[test]
    fn test_plan_screenshot_element_detail_mode() {
        // full 必须能被显式请求（排查场景），compact 两种拼写都识别
        // 注：其余参数必须至少打开一项，故统一带上 include_image:true
        let full = plan_screenshot(&serde_json::json!({ "element_detail": "full", "include_image": true })).unwrap();
        assert_eq!(full.element_detail, ElementDetail::Full);
        let full_camel = plan_screenshot(&serde_json::json!({ "elementDetail": "FULL", "include_image": true })).unwrap();
        assert_eq!(full_camel.element_detail, ElementDetail::Full, "别名 + 大小写都必须识别");
        let compact = plan_screenshot(&serde_json::json!({ "element_detail": "compact", "include_image": true })).unwrap();
        assert_eq!(compact.element_detail, ElementDetail::Compact);
        // 无法识别的值 → 回退 compact（体积优先），并给出显式 warning 而不是静默
        let bogus = plan_screenshot(&serde_json::json!({ "element_detail": "verbose2", "include_image": true })).unwrap();
        assert_eq!(bogus.element_detail, ElementDetail::Compact, "未知值必须回退 compact");
        let w = element_detail_invalid_warning(&serde_json::json!({ "element_detail": "verbose2" }))
            .expect("未知取值必须产生 warning");
        assert!(w.contains("verbose2"), "warning 必须回显原值，便于模型自查拼写");
        // 合法值不该产生 noise
        assert!(element_detail_invalid_warning(&serde_json::json!({ "element_detail": "full" })).is_none());
        assert!(element_detail_invalid_warning(&serde_json::json!({})).is_none());
    }

    #[test]
    fn test_uia_items_json_respects_detail_mode() {
        // 序列化入口必须按模式分派：compact 不含 bounds，full 必须含
        let el = probe::UiaElement {
            label: 7,
            name: "确定".to_string(),
            control_type: "ControlType.Button".to_string(),
            role: "button".to_string(),
            center: probe::PointI32 { x: 5, y: 6 },
            enabled: true,
            ..Default::default()
        };
        let compact = uia_items_json(std::slice::from_ref(&el), ElementDetail::Compact);
        assert_eq!(compact.len(), 1);
        assert!(compact[0].get("bounds").is_none());
        assert!(compact[0].get("label").is_some());
        assert!(compact[0].get("center").is_some());

        let full = uia_items_json(std::slice::from_ref(&el), ElementDetail::Full);
        assert!(full[0].get("bounds").is_some(), "full 模式必须保留 bounds（面板画框要用）");
        assert!(full[0].get("frame_bounds").is_some());
        assert!(full[0].get("depth").is_some());
        // 两种模式下 label / center 必须完全一致（click(label) 的事实来源不得漂移）
        assert_eq!(compact[0]["label"], full[0]["label"]);
        assert_eq!(compact[0]["center"], full[0]["center"]);
    }

    #[test]
    fn test_plan_screenshot_accepts_aliases_and_string_values() {
        // 容错解析：camelCase 别名、数字字符串、0/1 布尔
        let p = plan_screenshot(&serde_json::json!({
            "includeImage": 1,
            "useUiTree": "true",
            "maxElements": "40",
            "includeTitleBar": "yes",
            "save": "true",
        }))
        .expect("别名与字符串形式必须被接受");
        assert!(p.include_image);
        assert!(p.use_ui_tree);
        assert_eq!(p.max_elements, 40);
        assert!(p.include_title_bar);
        assert!(p.save);
    }

    #[test]
    fn test_plan_screenshot_rejects_empty_combination() {
        // 两个都关 = 没有任何可返回内容，必须明确报错而不是 ok:true + 空体
        let e = plan_screenshot(&serde_json::json!({
            "use_ui_tree": false,
            "include_image": false,
        }))
        .expect_err("use_ui_tree=false + include_image=false 必须报错");
        assert!(e.contains("use_ui_tree"), "报错必须点名参数: {e}");
        assert!(e.contains("include_image"), "报错必须点名参数: {e}");
    }

    #[test]
    fn test_plan_screenshot_rejects_save_without_image() {
        // 没有图却要落盘：不能静默忽略，否则用户以为文件生成了
        // 注：显式带上 use_ui_tree:true，隔离到「save 无图」这条校验（否则会先命中空组合校验）
        let e = plan_screenshot(&serde_json::json!({ "use_ui_tree": true, "save": true }))
            .expect_err("save=true 且 include_image 默认 false 必须报错");
        assert!(e.contains("include_image"), "报错必须指明需要的参数: {e}");
        // 显式带上 include_image 后必须通过
        let ok = plan_screenshot(&serde_json::json!({ "save": true, "include_image": true }))
            .expect("include_image:true + save:true 必须合法");
        assert!(ok.save && ok.include_image);
    }

    // ───────── 形态改造：include_image 隐含落盘 + image_meta 无 base64 契约 ─────────

    #[test]
    fn test_plan_screenshot_include_image_implies_save() {
        // 契约：include_image:true 时 save 自动为 true（工具面已不返回 base64，
        // 模型只能靠落盘路径 + recognize_image 看图，所以落盘是隐含行为）
        let p = plan_screenshot(&serde_json::json!({ "include_image": true }))
            .expect("include_image:true 且不传 save 必须合法");
        assert!(p.include_image);
        assert!(p.save, "include_image:true 必须隐含 save=true");
        // 显式 save:true 同样合法（冗余但不报错）
        let p2 = plan_screenshot(&serde_json::json!({ "include_image": true, "save": true }))
            .expect("显式 save:true 必须合法");
        assert!(p2.save);
    }

    #[test]
    fn test_plan_screenshot_rejects_save_false_with_include_image() {
        // 契约：显式 save:false + include_image:true 必须报错——
        // 否则模型拿不到任何路径，「include_image」等于静默失效
        let e = plan_screenshot(&serde_json::json!({ "include_image": true, "save": false }))
            .expect_err("include_image:true + save:false 必须报错");
        assert!(e.contains("include_image"), "报错必须点名参数: {e}");
        assert!(e.contains("落盘"), "报错必须说明需要落盘: {e}");
        assert!(
            e.contains("recognize_image"),
            "报错必须给出路（用 recognize_image 看图）: {e}"
        );
    }

    #[test]
    fn test_plan_screenshot_default_has_no_image_and_no_save() {
        // 只给结构时：不抓帧、不落盘（use_ui_tree 显式打开，默认已是 false）
        let p = plan_screenshot(&serde_json::json!({ "session_key": "s1", "use_ui_tree": true }))
            .expect("session_key + use_ui_tree:true 必须合法");
        assert!(p.use_ui_tree);
        assert!(!p.include_image, "include_image 默认不给图");
        assert!(!p.save, "默认不落盘");
    }

    #[test]
    fn test_image_meta_after_save_has_no_data_url() {
        // 核心契约：落盘后的 image 元信息**绝不含 data_url / base64**，
        // 只给 saved_path + view_hint + 尺寸。这是 618,216 字符 prompt 的回归闸门。
        let meta = image_meta_after_save(
            "C:/tmp/screenshots/desktop/s1/desktop_screenshot_1_llm.jpg",
            1280,
            800,
            2560,
            1600,
            12345,
            true,
        );
        assert!(
            meta.get("data_url").is_none(),
            "image 元信息绝不允许出现 data_url（base64 会撑爆上下文）"
        );
        let text = meta.to_string();
        assert!(
            !text.contains("base64"),
            "序列化结果不得出现 base64 字样: {text}"
        );
        assert_eq!(
            meta["saved_path"],
            json!("C:/tmp/screenshots/desktop/s1/desktop_screenshot_1_llm.jpg")
        );
        let hint = meta["view_hint"].as_str().expect("view_hint 必须是字符串");
        assert!(
            hint.contains("recognize_image"),
            "view_hint 必须指向 recognize_image 多模态通道: {hint}"
        );
        assert_eq!(meta["frame_width"], json!(1280));
        assert_eq!(meta["full_frame_width"], json!(2560));
        assert_eq!(meta["bytes"], json!(12345));
        assert_eq!(meta["downsampled"], json!(true));
    }

    #[test]
    fn test_max_png_bytes_is_512kb() {
        // 阈值收紧：4MB → 512KB（工具面不再返回 base64，超大帧纯属浪费编码/转码成本）
        assert_eq!(MAX_PNG_BYTES, 512 * 1024, "MAX_PNG_BYTES 必须是 512KB");
    }

    #[test]
    fn test_plan_screenshot_quick_mode_is_legal() {
        // use_ui_tree:false + include_image:true = 快速模式（只给图，跳过 UIA 枚举）
        let p = plan_screenshot(&serde_json::json!({
            "use_ui_tree": false,
            "include_image": true,
        }))
        .expect("快速模式必须合法");
        assert!(!p.use_ui_tree && p.include_image);
    }

    // ───────── 职责分离（screenshot 默认不给元素树）回归组 ─────────

    #[test]
    fn test_plan_screenshot_no_args_is_error() {
        // ① 不传任何参数 → 新默认组合正是「两者都 false」，必须 Err，
        //    否则会返回 ok:true + 空返回体（模型拿到空气还以为成功）
        let e = plan_screenshot(&serde_json::json!({}))
            .expect_err("空参数必须报错（新默认 use_ui_tree:false + include_image:false）");
        assert!(e.contains("use_ui_tree"), "报错必须点名参数: {e}");
        assert!(e.contains("include_image"), "报错必须点名参数: {e}");
    }

    #[test]
    fn test_plan_screenshot_explicit_use_ui_tree_only_is_ok() {
        // ② use_ui_tree:true 单独传 → 合法，且 include_image 仍为默认 false
        let p = plan_screenshot(&serde_json::json!({ "use_ui_tree": true }))
            .expect("use_ui_tree:true 单独传必须合法");
        assert!(p.use_ui_tree);
        assert!(!p.include_image, "未要求画面时不得抓帧");
        assert!(!p.save, "未要求画面时不得落盘");
    }

    #[test]
    fn test_plan_screenshot_include_image_only_is_ok_and_has_no_tree() {
        // ③ include_image:true 单独传 → 合法；关键断言：use_ui_tree 必须是 false
        //    （这就是本轮默认值反转的核心契约：看画面不再顺带拖元素树）
        let p = plan_screenshot(&serde_json::json!({ "include_image": true }))
            .expect("include_image:true 单独传必须合法");
        assert!(p.include_image);
        assert!(!p.use_ui_tree, "只要画面时不得连带枚举元素树（元素树归 desktop_snapshot）");
        assert!(p.save, "include_image:true 隐含落盘");
    }

    #[test]
    fn test_plan_screenshot_both_true_is_ok() {
        // ④ 两者都 true → 合法（确需「画面 + 结构」一次拿全时显式请求）
        let p = plan_screenshot(&serde_json::json!({
            "use_ui_tree": true,
            "include_image": true,
        }))
        .expect("两者都 true 必须合法");
        assert!(p.use_ui_tree && p.include_image && p.save);
    }

    #[test]
    fn test_plan_screenshot_empty_combo_error_mentions_both_ways_out() {
        // ⑤ 显式两者都 false → Err，且文案必须给出两条出路并点名 desktop_snapshot
        let e = plan_screenshot(&serde_json::json!({
            "use_ui_tree": false,
            "include_image": false,
        }))
        .expect_err("显式两者都 false 必须报错");
        assert!(e.contains("desktop_snapshot"), "文案必须点名 desktop_snapshot 作为结构来源: {e}");
        assert!(e.contains("include_image"), "文案必须给出「要画面传 include_image:true」这条出路: {e}");
        assert!(e.contains("use_ui_tree"), "文案必须说明本工具内如何要结构: {e}");
        assert!(e.contains("saved_path"), "文案应说明画面落盘后的拿法: {e}");
    }

    #[test]
    fn test_plan_screenshot_clamps_max_elements() {
        // 上限钳位：0 → 1，超大 → UIA_ELEMENT_LIMIT（不得 panic、不得返回 0 条）
        // 注：带上 include_image:true 以绕开「两者都 false」的空组合校验
        let low = plan_screenshot(&serde_json::json!({ "max_elements": 0, "include_image": true }))
            .expect("0 应被钳位");
        assert_eq!(low.max_elements, 1);
        let high =
            plan_screenshot(&serde_json::json!({ "max_elements": 99999, "include_image": true }))
                .expect("超大应被钳位");
        assert_eq!(high.max_elements, probe::UIA_ELEMENT_LIMIT);
    }

    #[test]
    fn test_parse_region_accepts_array_and_object() {
        let arr = parse_region(&serde_json::json!({ "region": [10, 20, 300, 200] }))
            .expect("数组形式必须解析成功")
            .expect("必须返回 Some");
        assert_eq!(arr, RegionRect { x: 10, y: 20, w: 300, h: 200 });

        let obj = parse_region(&serde_json::json!({ "region": { "x": 1, "y": 2, "w": 3, "h": 4 } }))
            .expect("对象形式必须解析成功")
            .expect("必须返回 Some");
        assert_eq!(obj, RegionRect { x: 1, y: 2, w: 3, h: 4 });

        // 字符串数字也要容忍（模型常把数字写成字符串）
        let s = parse_region(&serde_json::json!({ "region": ["5", "6", "7", "8"] }))
            .expect("字符串数字必须容忍")
            .expect("必须返回 Some");
        assert_eq!(s, RegionRect { x: 5, y: 6, w: 7, h: 8 });

        // 缺省 / null = 全窗口
        assert_eq!(parse_region(&serde_json::json!({})).expect("缺省合法"), None);
        assert_eq!(
            parse_region(&serde_json::json!({ "region": null })).expect("null 合法"),
            None
        );
    }

    #[test]
    fn test_parse_region_rejects_illegal_values() {
        // 长度不为 4
        assert!(parse_region(&serde_json::json!({ "region": [1, 2, 3] })).is_err());
        // 零尺寸：意图必然错，不能静默返回空图
        assert!(parse_region(&serde_json::json!({ "region": [0, 0, 0, 10] })).is_err());
        // 负尺寸
        assert!(parse_region(&serde_json::json!({ "region": [0, 0, -5, 10] })).is_err());
        // 负起点
        assert!(parse_region(&serde_json::json!({ "region": [-1, 0, 10, 10] })).is_err());
        // 类型完全不对
        assert!(parse_region(&serde_json::json!({ "region": "10,20,30,40" })).is_err());
        // 对象缺字段
        assert!(parse_region(&serde_json::json!({ "region": { "x": 1, "y": 2 } })).is_err());
        // 非整数
        assert!(parse_region(&serde_json::json!({ "region": [1, 2, 3, "abc"] })).is_err());
    }

    #[test]
    fn test_crop_frame_extracts_expected_pixels() {
        // 4x3 帧，每像素编码 (x*10 + y) 便于逐点断言
        let mut px = Vec::with_capacity(4 * 3 * 4);
        for y in 0..3u32 {
            for x in 0..4u32 {
                let v = (x * 10 + y) as u8;
                px.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let frame = capture::Frame { width: 4, height: 3, px };

        let (cropped, actual, clipped) =
            crop_frame(&frame, RegionRect { x: 1, y: 1, w: 2, h: 2 }).expect("合法裁剪必须成功");
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(actual, RegionRect { x: 1, y: 1, w: 2, h: 2 });
        assert!(!clipped, "完全落在帧内的 region 不应标记 clipped");
        // 左上像素 = 原帧 (1,1) = 11
        assert_eq!(cropped.px[0], 11);
        // 右上像素 = 原帧 (2,1) = 21
        assert_eq!(cropped.px[4], 21);
        // 左下像素 = 原帧 (1,2) = 12
        assert_eq!(cropped.px[8], 12);
    }

    #[test]
    fn test_crop_frame_clips_out_of_bounds_and_reports() {
        let frame = capture::Frame {
            width: 4,
            height: 4,
            px: vec![7u8; 4 * 4 * 4],
        };
        // 宽高越界 → 钳位 + clipped=true（容错，不让模型白跑一轮）
        let (cropped, actual, clipped) =
            crop_frame(&frame, RegionRect { x: 2, y: 2, w: 100, h: 100 }).expect("越界必须被钳位");
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(actual, RegionRect { x: 2, y: 2, w: 2, h: 2 });
        assert!(clipped, "钳位必须显式回显 clipped=true");
        assert_eq!(cropped.px.len(), 2 * 2 * 4, "裁剪后缓冲长度必须匹配新尺寸");

        // 起点完全在帧外 → 报错（不能返回空图）
        // 注意：Frame 未实现 Debug，故不能用 expect_err（它要求 Ok 侧可 Debug）
        match crop_frame(&frame, RegionRect { x: 4, y: 0, w: 2, h: 2 }) {
            Ok(_) => panic!("起点落在帧外必须报错"),
            Err(e) => assert!(e.contains("帧外"), "报错必须说明原因: {e}"),
        }

        // 零尺寸 → 报错
        assert!(crop_frame(&frame, RegionRect { x: 0, y: 0, w: 0, h: 5 }).is_err());
    }

    #[test]
    fn test_filter_scan_by_region_prefilters_before_labeling() {
        let mk = |left: i32, top: i32, w: i32, h: i32| probe::UiaElement {
            frame_bounds: probe::RectI32 { left, top, right: left + w, bottom: top + h },
            ..Default::default()
        };
        let raw = vec![
            mk(0, 0, 10, 10),    // 与 region 相交
            mk(500, 500, 10, 10), // 完全在外
            mk(45, 45, 20, 20),  // 部分相交
        ];
        // 不传 region → 原样返回
        assert_eq!(filter_scan_by_region(raw.clone(), None).len(), 3);

        let kept = filter_scan_by_region(raw, Some(RegionRect { x: 0, y: 0, w: 50, h: 50 }));
        assert_eq!(kept.len(), 2, "应只保留与 region 相交的 2 个元素");
        // 关键：过滤必须发生在 label 分配之前，故保留元素此时 label 仍为 0（未被分配）
        assert!(kept.iter().all(|e| e.label == 0), "预筛阶段不得分配 label");
    }

    /// 端到端全链路验收（`#[ignore]`：需要真实 GUI 程序，CI 不跑）。
    ///
    /// 跑通即证明：`desktop_launch → desktop_probe → desktop_snapshot →
    /// desktop_screenshot → desktop_batch(screenshot/wait) → desktop_get_debug_state
    /// → desktop_close` 在真实隐藏桌面上可用，且隔离断言全部生效。
    ///
    /// 为什么 fixture 用 `winver.exe`：它是纯标准 Win32 对话框（class `#32770`），
    /// 一定建窗、启动快、不依赖用户数据目录，是验证「隔离/抓图/关闭」链路最稳的靶子
    /// （不涉及 Chromium/自绘通道差异 —— 那是 P0-A/P0-B 已单独实测过的部分）。
    #[tokio::test]
    #[ignore = "需要真实 GUI 程序（winver.exe），CI 不跑"]
    async fn it_full_chain_on_real_hidden_desktop() {
        let exe = PathBuf::from(r"C:\Windows\System32\winver.exe");
        if !exe.is_file() {
            eprintln!("跳过：winver.exe 不存在");
            return;
        }
        let c = ctx();
        let key = format!("e2e-{}", std::process::id());

        // ── 1. launch ──
        let raw = desktop_launch(
            &serde_json::json!({ "exe": exe.to_string_lossy(), "session_key": key }),
            &c,
        )
        .await
        .expect("launch 应返回结构化结果");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true), "launch 失败: {raw}");
        let pid = v["session"]["pid"].as_u64().unwrap_or(0);
        assert!(pid > 0, "必须拿到 pid");
        eprintln!("[e2e] pid={pid} desktop={}", v["session"]["desktop_name"]);

        // ── 2. 隔离断言：主桌面不得出现该进程窗口（launch 内部已断言，这里做独立复核） ──
        // 已由 HiddenDesktop::assert_no_leak_to_main_desktop 在 launch 内执行；
        // 若泄漏过不了 launch，故此处只需确认 session 的 hwnd 存在（说明窗口建在隐藏桌面）。
        assert!(
            !v["session"]["hwnd"].is_null(),
            "隐藏桌面上必须建出窗口: {raw}"
        );

        // ── 3. screenshot（PW2 + 门禁） ──
        let raw = desktop_screenshot(&serde_json::json!({ "session_key": key }), &c)
            .await
            .expect("screenshot 应返回结构化结果");
        let sv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(sv["ok"], serde_json::json!(true), "screenshot 失败: {raw}");
        let distinct = sv["data"]["gate"]["distinct_colors"].as_u64().unwrap_or(0);
        eprintln!(
            "[e2e] frame={}x{} channel={} distinct={} nonBlack={}",
            sv["data"]["width"], sv["data"]["height"], sv["data"]["channel"], distinct,
            sv["data"]["gate"]["non_black_ratio"]
        );
        assert_eq!(
            sv["data"]["channel"], serde_json::json!("print_window_full_content"),
            "抓图通道必须是 PW2（唯一可信通道）"
        );
        assert!(
            distinct >= 400,
            "门禁应已通过（真实界面 distinct 应远大于 200 的空图）: {distinct}"
        );
        // 形态改造后：工具面返回落盘路径 + 查看指引，**不再返回 base64**
        assert!(
            sv["data"]["image"]["saved_path"]
                .as_str()
                .unwrap_or_default()
                .len()
                > 0,
            "include_image:true 必须落盘并返回 image.saved_path（工具面已不返回 base64）: {raw}"
        );
        assert!(
            sv["data"]["data_url"].is_null() && sv["data"]["image"]["data_url"].is_null(),
            "include_image:true 绝不允许返回 data_url（base64 会撑爆上下文）"
        );

        // ── 4. probe（能力矩阵） ──
        let raw = desktop_probe(&serde_json::json!({ "session_key": key }), &c)
            .await
            .expect("probe 应返回结构化结果");
        let pv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(pv["ok"], serde_json::json!(true), "probe 失败: {raw}");
        let cap = &pv["capability"];
        eprintln!(
            "[e2e] capability: std_hwnd={} integrity={} uia={}/{} target={} cdp={} kb={} framework={}",
            cap["is_standard_hwnd"], cap["integrity_match"], cap["uia_available"],
            cap["uia_names_usable"], cap["inject_target"]["kind"], cap["cdp_available"],
            cap["keyboard_channel"], cap["framework_hint"]
        );
        // 标准 Win32 对话框必须被识别为标准窗口 + 靶点有效
        assert_eq!(cap["is_standard_hwnd"], serde_json::json!(true));
        assert!(
            cap["inject_target"]["hwnd"].as_u64().unwrap_or(0) > 0,
            "注入靶点句柄必须非 0"
        );

        // ── 5. snapshot ──
        let raw = desktop_snapshot(&serde_json::json!({ "session_key": key }), &c)
            .await
            .expect("snapshot 应返回结构化结果");
        let nv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(nv["ok"], serde_json::json!(true));
        assert!(
            nv["data"]["window_count"].as_u64().unwrap_or(0) >= 1,
            "隐藏桌面上至少应枚举到 1 个窗口: {raw}"
        );
        // 未实现的能力必须明确标注，不许含糊
        assert_eq!(
            nv["data"]["uia_elements"]["implemented"],
            serde_json::json!(false),
            "UIA 元素枚举本期未实现，必须如实标注"
        );

        // ── 6. batch：wait + screenshot（不点，避免依赖具体界面布局） ──
        let raw = desktop_batch(
            &serde_json::json!({
                "session_key": key,
                "steps": [
                    { "op": "wait", "ms": 120, "desc": "等一帧" },
                    { "op": "screenshot", "desc": "快照复核" }
                ]
            }),
            &c,
        )
        .await
        .expect("batch 应返回结构化结果");
        let bv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(bv["ok"], serde_json::json!(true), "batch 失败: {raw}");
        assert_eq!(bv["data"]["executed"], serde_json::json!(2));
        assert_eq!(bv["data"]["any_error"], serde_json::json!(false), "batch 不应有错: {raw}");
        eprintln!(
            "[e2e] batch screenshot saved={:?}",
            bv["data"]["steps"][1]["screenshot"]["saved_path"]
        );

        // ── 7. get_debug_state（日志尾部） ──
        let raw = desktop_get_debug_state(&serde_json::json!({ "session_key": key }), &c)
            .await
            .expect("debug_state 应返回结构化结果");
        let dv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(dv["data"]["session_found"], serde_json::json!(true));
        assert_eq!(dv["data"]["alive"], serde_json::json!(true), "进程应还活着");
        assert_eq!(
            dv["data"]["stdout"]["implemented"],
            serde_json::json!(false),
            "stdout 捕获本期未实现，必须如实标注"
        );
        let lines = dv["data"]["diag_tail"]["lines"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!lines.is_empty(), "诊断日志必须已有内容（链路走过的现场证据）");

        // ── 8. close（精确 PID + Job Object） ──
        let raw = desktop_close(&serde_json::json!({ "session_key": key }), &c)
            .await
            .expect("close 应返回结构化结果");
        let cv: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(cv["data"]["closed"], serde_json::json!(true), "close 失败: {raw}");
        assert_eq!(
            cv["data"]["process_fully_terminated"],
            serde_json::json!(true),
            "关闭后必须确认进程已消失（反向校验）: {raw}"
        );
        eprintln!("[e2e] closed pid={pid} fully_terminated={}", cv["data"]["process_fully_terminated"]);

        // ── 9. 关闭后不得残留会话 ──
        let raw = desktop_get_debug_state(&serde_json::json!({ "session_key": key }), &c)
            .await
            .unwrap();
        let dv2: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            dv2["data"]["session_found"],
            serde_json::json!(false),
            "关闭后会话必须已摘除"
        );
    }
}
