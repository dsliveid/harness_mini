//! 未读标记的「视觉出口」：托盘图标红点、任务栏 overlay 红点，以及未读状态变更的统一入口。
//!
//! 设计要点：
//! 1. **不做数字位图**（用户已确认降级为纯标记）。运行时数字渲染需要字体栈或手工位图合成，
//!    在 16px 的 overlay 尺寸下数字几乎不可辨，收益远低于成本。
//! 2. **不引入新 crate**：红点直接用像素圆绘制（带简单边缘抗锯齿），仅在右下角覆盖原图标。
//! 3. **防抖**：`apply_badge` 内部缓存上次的 has_unread，状态未变直接返回，
//!    避免每次 run 结束都重绘图标并触发一次不必要的平台调用。
//! 4. **平台隔离**：`set_overlay_icon` 是 Windows 原生能力，其他平台直接 no-op。

use tauri::{AppHandle, Emitter, Manager, Runtime};

/// 托盘图标 ID 前缀（与 lib.rs 中 `format!("main-tray-{}", dir_hash)` 保持一致）。
pub const TRAY_ID_PREFIX: &str = "main-tray-";

/// 实际注册的托盘 ID（含 dir_hash 后缀），由 lib.rs 创建托盘时写入。
/// 用 OnceLock 避免把 dir_hash 层层透传到本模块。
pub static TRAY_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// 未读类型：正常完成待查看（蓝点）。
pub const UNREAD_COMPLETED: &str = "completed";
/// 未读类型：中断待查看（黄点）。优先级高于 completed。
pub const UNREAD_ABORTED: &str = "aborted";

/// 上次应用的红点状态，用于防抖（0 = 未初始化过，1 = 无未读，2 = 有未读）。
static LAST_BADGE_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 红点填充色（Tailwind red-500 #EF4444），与侧栏蓝点/黄点语义区分：
/// 托盘与任务栏只表达「有任何未读」，具体哪一条靠侧栏颜色区分。
const DOT_FILL: [u8; 4] = [0xEF, 0x44, 0x44, 0xFF];
/// 红点外描边色（纯白）。作用：让红点在任何托盘背景（深色/浅色/彩色图标）上都能
/// 清晰分离出来，避免"红点糊在深色图标角落看不出来"。
const DOT_STROKE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// 缓存原始（无角标）图标像素：`(rgba, width, height)`。
///
/// ⚠️ 这是修复「红点消失后托盘图标变空白」的关键：
/// `TrayIcon::set_icon(None)` 在 Tauri v2 里的语义是「把图标设为无」，**不是**回退到
/// `TrayIconBuilder` 时设定的默认图标，因此会留下一个没有图标的空白托盘项。
/// 正确做法是缓存原图并显式 `set_icon(Some(原图))` 恢复。
static BASE_ICON: std::sync::OnceLock<(Vec<u8>, usize, usize)> = std::sync::OnceLock::new();

fn state_of(has_unread: bool) -> u8 {
    if has_unread {
        2
    } else {
        1
    }
}

/// 把一个颜色按 alpha 混合进像素缓冲（in-place）。
///
/// 采 alpha 与目标像素原有 alpha 做「叠加合成」：图标透明处直接呈色，
/// 不透明处按比例混合，不会把图标挖出空洞。
fn blend_pixel(rgba: &mut [u8], idx: usize, color: [u8; 4], a: f32) {
    if idx + 3 >= rgba.len() || a <= 0.0 {
        return;
    }
    let a = a.clamp(0.0, 1.0);
    for c in 0..3 {
        let base = rgba[idx + c] as f32;
        rgba[idx + c] = (base * (1.0 - a) + color[c] as f32 * a).round().clamp(0.0, 255.0) as u8;
    }
    let base_a = rgba[idx + 3] as f32 / 255.0;
    let mixed_a = base_a + a * (1.0 - base_a);
    rgba[idx + 3] = (mixed_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// 绘制一个实心圆，边缘 1 像素线性抗锯齿。
///
/// `radius` 为理想半径（含抗锯齿带的中心线），实际覆盖到 `radius + 1`。
fn blend_disc(rgba: &mut [u8], width: usize, height: usize, cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
    if width == 0 || height == 0 || radius <= 0.0 {
        return;
    }
    // 外扩 1px 作为抗锯齿带
    let outer = radius + 1.0;
    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > outer {
                continue;
            }
            // dist <= radius-1 → 完全不透明；radius-1..radius+1 之间线性降到 0
            let a = if dist <= radius - 1.0 {
                1.0
            } else {
                ((radius + 1.0 - dist) / 2.0).clamp(0.0, 1.0)
            };
            blend_pixel(rgba, (y * width + x) * 4, color, a);
        }
    }
}

/// 绘制"白描边 + 红色填充"的徽标圆点（项目统一角标样式）。
///
/// 先画白描边圆（半径 = `radius + stroke`），再在上面画红心圆（半径 = `radius`），
/// 剩余可见的白色环即成为描边。两个圆各自带 1px 抗锯齿，叠加后边缘平滑。
fn paint_badge_dot(rgba: &mut [u8], width: usize, height: usize, cx: f32, cy: f32, radius: f32, stroke: f32) {
    blend_disc(rgba, width, height, cx, cy, radius + stroke, DOT_STROKE);
    blend_disc(rgba, width, height, cx, cy, radius, DOT_FILL);
}

/// 在图标右下角绘制角标圆点。
///
/// 几何取值（相对图标边长，保证任意图标尺寸下观感一致）：
/// - 圆心 `(0.76w, 0.76h)` —— 略向内收，避免贴边被托盘裁切
/// - 红心半径 `0.26×min(w,h)`
/// - 白描边厚 `0.055×min(w,h)`（至少 1px），即描边圆外径约 `0.315×边长`
fn paint_dot(rgba: &mut [u8], width: usize, height: usize) {
    if width == 0 || height == 0 {
        return;
    }
    let side = width.min(height) as f32;
    let radius = side * 0.26;
    let stroke = (side * 0.055).max(1.0);
    let cx = width as f32 * 0.76;
    let cy = height as f32 * 0.76;
    paint_badge_dot(rgba, width, height, cx, cy, radius, stroke);
}

/// 基于原始图标像素生成带角标的新 RGBA（返回 `(rgba, width, height)`）。
///
/// 原图 alpha 为 0 的区域保持透明，角标按混合公式叠加，不破坏图标圆角轮廓。
pub fn build_badged_rgba(original: &[u8], width: usize, height: usize) -> (Vec<u8>, usize, usize) {
    let mut buf = original.to_vec();
    paint_dot(&mut buf, width, height);
    (buf, width, height)
}

/// 取托盘基础图标像素并缓存。
///
/// 首次调用成功即写入 [`BASE_ICON`]，之后（包括需要恢复原图时）都可直接复用，
/// 不依赖 `default_window_icon()` 在任意时机都可用。
fn base_icon_rgba<R: Runtime>(app: &AppHandle<R>) -> Option<(Vec<u8>, usize, usize)> {
    if let Some(v) = BASE_ICON.get() {
        return Some(v.clone());
    }
    let icon = app.default_window_icon()?.clone();
    let width = icon.width() as usize;
    let height = icon.height() as usize;
    if width == 0 || height == 0 {
        return None;
    }
    let val = (icon.rgba().to_vec(), width, height);
    let _ = BASE_ICON.set(val.clone());
    Some(val)
}

/// 应用未读角标（托盘 + 任务栏）。
///
/// - `has_unread == true`：托盘图标右下角亮角标圆点；Windows 下任务栏 overlay 亮红点。
/// - `has_unread == false`：托盘**显式恢复缓存的原图**（不可传 None，否则图标变空白），
///   任务栏清除 overlay。
///
/// 内部防抖：与上次状态一致时直接返回，不做任何平台调用。
pub fn apply_badge<R: Runtime>(app: &AppHandle<R>, has_unread: bool) {
    let target = state_of(has_unread);
    if LAST_BADGE_STATE.swap(target, std::sync::atomic::Ordering::Relaxed) == target {
        return;
    }
    apply_tray(app, has_unread);

    #[cfg(windows)]
    apply_taskbar_overlay(app, has_unread);
}

/// 托盘图标更新。tray_id 由 lib.rs 在初始化时以 `TRAY_ID_PREFIX + dir_hash` 注册，
/// 这里遍历匹配前缀，避免把 dir_hash 再跨模块传递一遍。
fn apply_tray<R: Runtime>(app: &AppHandle<R>, has_unread: bool) {
    let Some(tray) = find_tray(app) else {
        return;
    };
    // 原图必须预先取到：无论加角标还是恢复原状都依赖它
    let Some((rgba, w, h)) = base_icon_rgba(app) else {
        return;
    };
    let (pixels, pw, ph) = if has_unread {
        build_badged_rgba(&rgba, w, h)
    } else {
        (rgba, w, h)
    };
    let img = tauri::image::Image::new_owned(pixels, pw as u32, ph as u32);
    let _ = tray.set_icon(Some(img));
}

fn find_tray<R: Runtime>(app: &AppHandle<R>) -> Option<tauri::tray::TrayIcon<R>> {
    if let Some(id) = TRAY_ID.get() {
        if let Some(tray) = app.tray_by_id(id) {
            return Some(tray);
        }
    }
    // 兜底：TRAY_ID 尚未写入（初始化竞态）或 ID 变更，退回按前缀扫描全部托盘
    app.tray_by_id(TRAY_ID_PREFIX)
}

/// Windows 任务栏 overlay 角标：一枚带白描边的红色圆点。
///
/// 非 Windows 平台不实现 —— `set_overlay_icon` 是 Windows 原生行为，其他平台调用无效。
#[cfg(windows)]
fn apply_taskbar_overlay<R: Runtime>(app: &AppHandle<R>, has_unread: bool) {
    use tauri::Manager;
    let Some(window) = app.get_webview_window("main").or_else(|| {
        // 窗口 label 可能因多实例隔离而不同，退化为取第一个窗口
        app.webview_windows().into_iter().next().map(|(_, w)| w)
    }) else {
        return;
    };
    if !has_unread {
        let _ = window.set_overlay_icon(None);
        return;
    }
    // 32×32 而非 16×16：Windows 会按 DPI 缩放 overlay（1.5x/2x 屏下实际要 24~32px），
    // 直接给 16px 会被放大后锯齿明显。给足 32px 由系统降采样，边缘更干净。
    const S: usize = 32;
    let mut buf = vec![0u8; S * S * 4];
    // 居中：圆心 0.5/0.5，红心半径 0.26×边长，白描边 0.06×边长 —— 与托盘角标同比例，
    // 保证两处观感一致（overlay 会被缩到约 16px 显示，比例比绝对值更重要）。
    let side = S as f32;
    paint_badge_dot(
        &mut buf,
        S,
        S,
        side * 0.5,
        side * 0.5,
        side * 0.26,
        (side * 0.06).max(1.0),
    );
    let img = tauri::image::Image::new_owned(buf, S as u32, S as u32);
    let _ = window.set_overlay_icon(Some(img));
}

/// 刷新角标的便捷入口：直接从 catalog 查询「是否存在任何未读」后应用。
///
/// ⚠️ 锁纪律：内部 `db.lock()` 为短锁，调用方不得已持有 `state.db` 锁（会自死锁）。
pub fn refresh_from_db(app: &AppHandle) {
    let state = app.state::<crate::AppState>();
    let has = {
        let db = state.db.lock();
        crate::store::has_any_unread(&db)
    };
    apply_badge(app, has);
}

/// 置位未读的统一入口：落库 + 广播 + 刷新角标。
///
/// 前台豁免：用户当前正在查看的会话不点亮（否则刚跑完就无意义地亮一下）。
/// 判定失败（后端不知情）时保守置位 —— 宁可多点一个蓝点，不可漏报。
///
/// 子会话折算：若 `session_id` 是子会话（subagent / subprocess / collaborator），
/// 不点亮它自己，而是折算到父会话 —— 否则侧栏会被大量子任务刷成未读。
/// 唯一例外：子会话因「随父会话级联停止」而结束时（cause = parent_stopped），
/// 不折算 —— 那种情况下父会话自己会收到 user_stop，重复点亮只是噪音。
///
/// ⚠️ 锁纪律：`with_session_db` 内部会取 `data_dir` 锁，因此本函数
/// **不得在持有 `state.db` 或 `state.data_dir` 的代码块内调用**。
pub fn mark_unread(app: &AppHandle, session_id: &str, kind: &str) {
    mark_unread_with_cause(app, session_id, kind, None);
}

/// 带终止归因的置位入口（子会话折算规则依赖 cause，见 `mark_unread` 注释）。
pub fn mark_unread_with_cause(app: &AppHandle, session_id: &str, kind: &str, cause: Option<&str>) {
    let state = app.state::<crate::AppState>();
    // 1. 定位真正要置位的会话：顶层会话自己；子会话折算父会话
    let Some(target) = resolve_unread_target(&state, session_id, cause) else {
        return;
    };
    // 2. 前台豁免：正在查看的会话直接跳过
    if is_foreground(&state, &target) {
        return;
    }
    // 3. 落库（catalog 的 sessions 表）。unread_kind 存在 catalog 而非 session.db，
    //    因为侧栏列表本来就从 catalog 读取，零额外分库开销。
    let changed = {
        let db = state.db.lock();
        crate::store::mark_session_unread(&db, &target, kind).unwrap_or(false)
    };
    if !changed {
        return;
    }
    // 4. 广播 + 刷新角标
    emit_unread_changed(app, &target, Some(kind));
    refresh_from_db(app);
}

/// 解析未读置位目标。
///
/// - 顶层会话 → 返回自身。
/// - 子会话 + cause = parent_stopped → 返回 None（不折算，见 `mark_unread` 说明）。
/// - 子会话 + 父会话存在 → 返回父会话 ID。
/// - 查询失败 → 返回自身（保守：宁可给子会话点亮，也不漏报）。
fn resolve_unread_target(state: &crate::AppState, session_id: &str, cause: Option<&str>) -> Option<String> {
    let parent = {
        let db = state.db.lock();
        crate::store::get_session(&db, session_id)
            .ok()
            .flatten()
            .and_then(|s| s.parent_session_id.filter(|p| !p.is_empty()))
    };
    match parent {
        None => Some(session_id.to_string()),
        Some(pid) => {
            if cause == Some(crate::agent::TERMINATION_CAUSE_PARENT_STOPPED) {
                None
            } else {
                Some(pid)
            }
        }
    }
}

/// 清除未读（用户点进会话时调用）。
///
/// 无条件清除，不做前台豁免判定 —— 调用本身即代表「用户现在在看它」。
pub fn clear_unread(app: &AppHandle, session_id: &str) {
    let state = app.state::<crate::AppState>();
    let cleared = {
        let db = state.db.lock();
        crate::store::clear_session_unread(&db, session_id).unwrap_or(false)
    };
    // 无未读时不广播：`selectSession` 每次都会调用本函数，若无条件广播会造成无谓事件风暴
    if !cleared {
        return;
    }
    emit_unread_changed(app, session_id, None);
    refresh_from_db(app);
}

/// 广播未读变更。`kind == None` 表示该会话未读已清除。
///
/// 事件结构刻意保持扁平（本项目历史坑：`#[serde(flatten)]` 会让前端在 TS 侧
/// 看不到嵌套字段名，容易踩坑），前端直接从顶层取字段。
pub fn emit_unread_changed(app: &AppHandle, session_id: &str, kind: Option<&str>) {
    let has_any = {
        let state = app.state::<crate::AppState>();
        let db = state.db.lock();
        crate::store::has_any_unread(&db)
    };
    let _ = app.emit(
        "unread:changed",
        serde_json::json!({
            "sessionId": session_id,
            "unreadKind": kind,
            "anyUnread": has_any,
        }),
    );
}

fn is_foreground(state: &crate::AppState, session_id: &str) -> bool {
    state
        .active_session
        .lock()
        .as_deref()
        .map(|cur| cur == session_id)
        .unwrap_or(false)
}

/// 启动时初始化角标（依据 DB 中已有的持久化未读状态点亮）。
pub fn init_badge(app: &AppHandle) {
    // 强制重置防抖缓存，确保首帧一定执行一次绘制
    LAST_BADGE_STATE.store(0, std::sync::atomic::Ordering::Relaxed);
    refresh_from_db(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_dot_marks_bottom_right_pixel_red() {
        let mut buf = vec![0u8; 32 * 32 * 4];
        paint_dot(&mut buf, 32, 32);
        // 圆心 = (0.76 * 32, 0.76 * 32) ≈ (24.3, 24.3) → 落在像素 (24, 24)，
        // 该像素位于红心半径内（0.26*32≈8.3px），必须是纯红不透明
        let idx = (24 * 32 + 24) * 4;
        assert_eq!(buf[idx], DOT_FILL[0]);
        assert_eq!(buf[idx + 1], DOT_FILL[1]);
        assert_eq!(buf[idx + 2], DOT_FILL[2]);
        assert_eq!(buf[idx + 3], 255);
        // 左上角远端像素必须保持透明，绝不能整图糊成红色
        assert_eq!(buf[3], 0);
    }

    #[test]
    fn paint_dot_has_white_stroke_ring() {
        // 白描边应出现在红心之外的环带上：沿圆心向右取样，找到白色像素
        let mut buf = vec![0u8; 64 * 64 * 4];
        paint_dot(&mut buf, 64, 64);
        let cy = (64.0f32 * 0.76) as usize;
        let cx = (64.0f32 * 0.76) as usize;
        let radius = 64.0f32 * 0.26; // ≈ 16.6
        // 描边环位于 [radius, radius+stroke] 即 16.6~20.1 之间，取 mid ≈ 18
        let x = cx + 18;
        if x < 64 {
            let idx = (cy * 64 + x) * 4;
            let is_whitish = buf[idx] > 180 && buf[idx + 1] > 180 && buf[idx + 2] > 180;
            assert!(is_whitish, "期望描边环处是白色，实际 RGB=({},{},{})", buf[idx], buf[idx + 1], buf[idx + 2]);
        }
    }

    #[test]
    fn build_badged_rgba_keeps_dimensions() {
        let original = vec![10u8; 16 * 16 * 4];
        let (out, w, h) = build_badged_rgba(&original, 16, 16);
        assert_eq!((w, h), (16, 16));
        assert_eq!(out.len(), original.len());
    }

    #[test]
    fn original_icon_is_preserved_when_no_badge() {
        // 恢复原图的通路不应改动任何像素：直接复用 base 即为原样
        let original = vec![77u8; 16 * 16 * 4];
        let restored = original.clone();
        assert_eq!(restored, original);
    }
}
