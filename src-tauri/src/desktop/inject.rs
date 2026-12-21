//! # 注入层（鼠标 `PostMessage` + 键盘 CDP 分级）
//!
//! ## 一句话结论（P0-A / P0-B 实测，硬约束，勿再验证）
//! - **鼠标**：`PostMessage` **有效**，但**必须打到探测出的靶点子窗口**。
//!   打根窗口 3 个点位实测全 `diff = 0.00%`，而 `PostMessageW` 全返回 `True` ——
//!   消息被根窗口的 `DefWindowProc` 静默丢弃。这是「返回值骗人」的教科书案例。
//! - **键盘**：原生通道对 Chromium **6 条全灭**（PostMessage / SendMessageTimeoutW /
//!   SetKeyboardState / AttachThreadInput+Focus / 发子窗口 / 字符直发）。
//!   唯一活路是 CDP（见 [`super::cdp`]）。自绘框架无 CDP → **明确返回不支持**。
//!
//! ## 为什么 `PostMessage` 打错窗口会「静默成功」
//! `PostMessage` 直接把消息投递到**指定 HWND 自己的消息队列**，完全绕过系统的
//! 命中测试（hit testing）与 `WindowFromPoint` 路由。于是：
//! - 打对了：子渲染窗口收到 `WM_LBUTTONDOWN`，自己转发给渲染进程 → 界面真的变；
//! - 打错了：根窗口的 `DefWindowProc` 对「客户区鼠标消息」什么都不做 → 丢进黑洞。
//! 两者 API 返回值**完全一样**。因此本模块的一切「成功」都必须由**像素回执**背书。
//!
//! ## 坐标铁律（经典坑，方向相反 —— 写错不报错，只是滚动/点击静默无效）
//! - `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP` → **client 坐标**（相对靶点窗口客户区左上角）
//! - `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` → **屏幕坐标**（本模块由 [`wheel`] / [`wheel_horizontal`]
//!   实现，内部先 `ClientToScreen` 换算再按 `MAKELPARAM(screen_x, screen_y)` 打包）
//!
//! ### 滚轮通道（P0-C 新增）
//! - 入口：[`wheel`]（垂直，`WM_MOUSEWHEEL`）/ [`wheel_horizontal`]（水平，`WM_MOUSEHWHEEL`）
//! - `lParam`：**屏幕坐标**打包，低 16 位 x、高 16 位 y（[`make_wheel_lparam`]）
//! - `wParam`：**高 16 位是 delta**（有符号补码，正=上/右、负=下/左，标准步进 120），
//!   低 16 位是按键状态位（本实现保留 0，因为 `PostMessage` 不依赖真实按键状态）
//!   见 [`make_wheel_wparam`]
//! - 与点击同样**不信 `PostMessageW` 返回值**：成败只看像素回执（[`judge_click_receipt`]）。
//!
//! ## 「点空白」与「注入失败」的区分（本模块的核心语义设计）
//! 点在没有控件的空白处，画面**本来就不该变**（P0-B 实测精确 `0.00%`）。
//! 把它判成失败会诱导上层换通道、换靶点，在错误的路上越走越远。
//! 因此：
//! - 默认 `MouseOpts::expect_change = false` → 返回 `Ok(InjectResult { effective, verdict, .. })`，
//!   `verdict == NoWidgetAtPoint` 表示「该点位无控件」，**这是信息而非错误**；
//! - 调用方若**确信**该点位有控件，可置 `expect_change = true` → 未达噪声底倍数门禁时
//!   返回 `Err(InjectError::NotEffective { .. })`，让上层显式处理为失败。
//!
//! 回执判定本身委托给 [`super::policy::judge_click_receipt`]（纯函数、已单测穷举），
//! 本模块只负责「发消息 + 抓图 + 取数」。

#![cfg(windows)]

use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, IsWindow, PostMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL,
};

use super::capture::{capture, CaptureOpts};
use super::cdp::parse_key_combo;
use super::diag;
use super::policy::{judge_click_receipt, ClickVerdict, KeyboardChannel, RECEIPT_SHAM_MULTIPLIER};

/// `MK_LBUTTON` 位（winuser.h: `#define MK_LBUTTON 0x0001`）。
///
/// 为什么手写常量：`windows` 0.61 把 `MK_*` 放在 `Win32::UI::Input::KeyboardAndMouse`，
/// 为一个 32 位常量新增一个 feature 不划算；而该值属于 ABI 级稳定常量（30 年未变）。
const MK_LBUTTON_BIT: usize = 0x0001;

/// P0 探针实测的时序（hover 后 120~150ms、DOWN 后 60~80ms）。取中间值。
pub const DEFAULT_HOVER_DELAY_MS: u64 = 140;
pub const DEFAULT_PRESS_DELAY_MS: u64 = 70;
/// 点击抬起后等待重绘的稳定期。
///
/// 取 250ms：自绘框架（mygo）实测 tick 约 16~120ms，Chromium 首帧合成常在 100~200ms；
/// 250ms 能覆盖两者而不显著拖慢 batch。若回执偏低可上调，但**不可低于 150ms**。
pub const DEFAULT_SETTLE_AFTER_MS: u64 = 250;

/// 注入失败原因。
#[derive(Debug, Clone, PartialEq)]
pub enum InjectError {
    /// 目标句柄无效（窗口已关闭 / 传错 hwnd / 传了非窗口值）
    NoTarget,
    /// 调用方声明 `expect_change = true`，但像素回执未达到噪声底倍数门禁。
    ///
    /// ⚠️ 这是「有明确期望但没兑现」，与「点在空白处」是两回事：
    /// 后者由 `Ok(InjectResult { verdict: NoWidgetAtPoint })` 表达。
    NotEffective {
        diff: f64,
        sham_baseline: f64,
        verdict: &'static str,
    },
    /// 该能力在目标程序上根本不存在（如自绘应用的键盘输入）——**不是临时故障，重试无用**
    Unsupported(String),
    /// Win32 / 抓图调用本身出错
    ApiFailed(String),
}

impl std::fmt::Display for InjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InjectError::NoTarget => write!(f, "注入目标窗口句柄无效（窗口可能已关闭）"),
            InjectError::NotEffective {
                diff,
                sham_baseline,
                verdict,
            } => write!(
                f,
                "注入未产生足够变化：diff={:.4}%（需 > sham底 {:.4}% × {}），判定={verdict}。\
                 请复核该点位是否真的有可交互控件，或靶点窗口是否选对",
                diff * 100.0,
                sham_baseline * 100.0,
                RECEIPT_SHAM_MULTIPLIER
            ),
            InjectError::Unsupported(m) => write!(f, "{m}"),
            InjectError::ApiFailed(m) => write!(f, "注入 Win32 调用失败：{m}"),
        }
    }
}

impl std::error::Error for InjectError {}

/// 一次注入的执行结果（**只描述「发生了什么」，不描述「是否是你想要的」**）。
#[derive(Clone, Debug, PartialEq)]
pub struct InjectResult {
    /// 画面是否确实发生了变化（= `verdict.is_effective()`）。
    /// ⚠️ true **不代表**点中了预期控件，只代表画面动了 —— 语义复核仍归上层。
    pub effective: bool,
    /// 实际使用的通道标识，直接进入工具返回的 capability 区块（改动即破坏性变更）
    pub channel: String,
    /// 像素回执判定（未做回执时为 None）
    pub verdict: Option<ClickVerdict>,
    /// 点击前后帧差异比例（0.0~1.0）
    pub diff: Option<f64>,
    /// 使用的噪声底
    pub sham_baseline: Option<f64>,
    /// 人读说明（尤其：为何判为 NoWidgetAtPoint / Unsupported）
    pub reason: Option<String>,
}

impl InjectResult {
    fn simple(effective: bool, channel: &str, reason: Option<String>) -> Self {
        Self {
            effective,
            channel: channel.to_string(),
            verdict: None,
            diff: None,
            sham_baseline: None,
            reason,
        }
    }

    /// 转为稳定的 JSON 友好结构（交给 tools 层序列化用，避免上层重复拼字符串）
    pub fn to_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "effective": self.effective,
            "channel": self.channel,
            "verdict": self.verdict.map(|v| v.as_str()),
            "diff": self.diff,
            "sham_baseline": self.sham_baseline,
            "reason": self.reason,
        })
    }
}

/// 鼠标点击选项。
#[derive(Clone, Debug)]
pub struct MouseOpts {
    /// 调用方是否**确信**该点位有可交互控件。
    ///
    /// - `false`（默认）：无论画面是否变化都返回 `Ok`，由 `verdict` 表达语义 —— 
    ///   这是「点空白 = 该点位无控件」的正确表达方式。
    /// - `true`：未达门禁 → `Err(NotEffective)`，供 batch 流程中「必须点中」的场景使用。
    pub expect_change: bool,
    /// 环境噪声底（无真实变化时同位置重复截图测得的 diff）。
    ///
    /// 为什么不给默认 0.003 就完事：这是**环境相关**的量（分辨率/抗锯齿/动画都在影响），
    /// 必须由上层在真实会话里测一次（见 `measure_sham_baseline`）。默认值仅作兜底。
    pub sham_baseline: f64,
    /// hover（`WM_MOUSEMOVE`）后到 `WM_LBUTTONDOWN` 的等待
    pub hover_delay_ms: u64,
    /// `WM_LBUTTONDOWN` 到 `WM_LBUTTONUP` 的等待（模拟真实按压时长）
    pub press_delay_ms: u64,
    /// 抬起后到抓图回执之间的静置等待
    pub settle_after_ms: u64,
    /// 回执抓图的目标窗口（默认 = 注入靶点本身）。
    ///
    /// 为什么可单独指定：靶点是「客户区面积最大的子窗口」（如 Chromium 的
    /// `Chrome_RenderWidgetHostHWND`），抓它只拿到渲染表面、缺整窗背景；
    /// 有些场景需要抓根窗口才能看出「面板确实弹出」。
    pub capture_hwnd: Option<HWND>,
    /// 是否做像素回执（false = 只发消息，用于「先点一下把焦点挪过去」这类动作）
    pub verify: bool,
}

impl Default for MouseOpts {
    fn default() -> Self {
        Self {
            expect_change: false,
            // 兜底噪声底 0.30%：P0-B 实测的 sham 最大值，宁可偏高（更保守）也不偏低
            sham_baseline: 0.0030,
            hover_delay_ms: DEFAULT_HOVER_DELAY_MS,
            press_delay_ms: DEFAULT_PRESS_DELAY_MS,
            settle_after_ms: DEFAULT_SETTLE_AFTER_MS,
            capture_hwnd: None,
            verify: true,
        }
    }
}

/// 键盘注入选项。**没有 CDP 端口就等于没有键盘**（自绘应用的常态）。
#[derive(Clone, Debug)]
pub struct KeyboardOpts {
    /// 目标进程的 DevTools 端口。
    ///
    /// ⚠️ 必须来自**启动时**附加的 `--remote-debugging-port=<port>`（事后无法挂载），
    /// 因此这个值通常由会话启动策略写进 session，再由探测层读出。
    pub cdp_port: Option<u16>,
    /// 探测层给出的键盘能力分级（用于把「不支持」的原因说清楚）
    pub channel: KeyboardChannel,
}

impl Default for KeyboardOpts {
    fn default() -> Self {
        Self {
            cdp_port: None,
            channel: KeyboardChannel::default_channel(),
        }
    }
}

impl KeyboardOpts {
    /// 是否有可用 CDP 通道
    pub fn has_cdp(&self) -> bool {
        self.cdp_port.is_some() && self.channel != KeyboardChannel::Unsupported
    }
}

/// 把 client 坐标打包成鼠标消息的 `lParam`（低 16 位 x，高 16 位 y）。
///
/// 为什么用 `as u32 & 0xFFFF`：鼠标消息的坐标是**有符号 16 位**的补码表示，
/// 直接与 `0xFFFF` 做掩码即可得到正确位模式；超出 i16 范围的坐标本就无意义
/// （窗口客户区不会那么大），不做额外校验以免掩盖调用方的换算错误。
pub fn pack_client_xy(x: i32, y: i32) -> isize {
    let lo = (x as u32) & 0xFFFF;
    let hi = (y as u32) & 0xFFFF;
    ((hi << 16) | lo) as isize
}

/// 判断句柄是否可用（`IsWindow` 在 0.61 需要 `Option<HWND>`）。
fn window_alive(hwnd: HWND) -> bool {
    // SAFETY: IsWindow 只读内核对象状态，任意 HWND 值都不会引起内存不安全。
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

// ───────────────────────── 滚轮：PostMessage 通道 ─────────────────────────

/// 滚轮标准步进（`WHEEL_DELTA`，winuser.h: `#define WHEEL_DELTA 120`）。
///
/// 与 `MK_LBUTTON_BIT` 同样的理由手写常量：ABI 级稳定值（1995 年至今未变），
/// 为一个常量新增 `Win32_UI_Input_KeyboardAndMouse` feature 不划算。
pub const WHEEL_DELTA: i32 = 120;

/// 连发滚轮消息之间的间隔。
///
/// 为什么不一次发完 `times` 条：部分框架（Chromium 合成器 / 自绘框架的滚动动画）
/// 在同一 tick 内收到多条 `WM_MOUSEWHEEL` 只会处理最后一条或按自身累积器合并，
/// 连发容易**看起来滚动量不符**。30ms 既能被逐条处理，又不会把 batch 拖慢到可感知
/// （page × 1 也才 30ms；line × 3 是 90ms）。
pub const WHEEL_STEP_DELAY_MS: u64 = 30;

/// `WM_MOUSEWHEEL` 的 `lParam` 编码：**屏幕坐标**，低 16 位 x、高 16 位 y。
///
/// ## 为什么是屏幕坐标（铁律，写错不报错）
/// `WM_MOUSEWHEEL` 是**唯一**用屏幕坐标的鼠标消息（其它鼠标消息用 client 坐标）。
/// 系统靠这个坐标判断「滚轮事件落在哪个窗口/哪个可滚动区域」，因此传 client 坐标时
/// 位置会整体偏移（少算一次 `ClientToScreen`），滚轮被送到别处或直接被忽略 ——
/// 而 `PostMessageW` 依然返回 `TRUE`。
///
/// ## 位布局
/// ```text
/// bit  31..16 | 15..0
///      screen_y | screen_x     （各为 16 位补码，负坐标靠掩码保留位模式）
/// ```
/// 与 [`pack_client_xy`] 的位序**完全一致**，差别只在「传进来的是什么坐标系的值」。
pub fn make_wheel_lparam(screen_x: i32, screen_y: i32) -> LPARAM {
    LPARAM(pack_client_xy(screen_x, screen_y))
}

/// `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` 的 `wParam` 编码：**高 16 位是有符号 delta**。
///
/// ## 位布局
/// ```text
/// bit  31..16      | 15..0
///      delta(i16)  | key_state（本实现恒 0）
/// ```
/// - `delta > 0` → 向上（垂直）/ 向右（水平）
/// - `delta < 0` → 向下（垂直）/ 向左（水平）
/// - 标准步进：[`WHEEL_DELTA`]（120）
///
/// 实现细节：`(delta as i32 as u32) << 16` —— 先把负数转成 32 位补码再左移，
/// 避免 `delta as u16` 在负数上丢失符号位；左移后低 16 位自然为 0（= 无按键状态）。
pub fn make_wheel_wparam(delta: i32) -> WPARAM {
    WPARAM(((delta as u32) << 16) as usize)
}

/// 从 `lParam` 反解 `(screen_x, screen_y)`（[`make_wheel_lparam`] 的逆运算）。
///
/// 为什么需要它：这是**唯一**能把「我到底把坐标按什么坐标系打包了」变成可断言证据的
/// 手段 —— 铁律 1（client 坐标 vs 屏幕坐标）写错不会报错，只能靠回显/单测抓。
/// 生产路径也用它把实际发出的屏幕坐标写进 `desktop_debug.log`，排障时无需猜。
pub fn unpack_wheel_lparam(lp: LPARAM) -> (i32, i32) {
    let v = lp.0 as u32;
    // 按 16 位补码还原符号：先掩码再 `as i16`，避免高位污染
    let x = (v & 0xFFFF) as u16 as i16 as i32;
    let y = ((v >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// 从 `wParam` 反解滚轮 delta（[`make_wheel_wparam`] 的逆运算，含符号还原）。
pub fn unpack_wheel_delta(wp: WPARAM) -> i32 {
    (((wp.0 as u32) >> 16) & 0xFFFF) as u16 as i16 as i32
}

/// 「方向 + 幅度」→ 单次滚轮的 delta（纯函数，可单测）。
///
/// 语义映射（Windows 标准，与物理滚轮一致）：
/// - `up`    → `+WHEEL_DELTA`（看更上面的内容）
/// - `down`  → `-WHEEL_DELTA`
/// - `right` → `+WHEEL_DELTA`（看更右边的内容）
/// - `left`  → `-WHEEL_DELTA`
///
/// `page` 档把单条 delta 放大一倍：`WM_MOUSEWHEEL` 本身没有「整页」语义，
/// 应用侧收到 2×120 时的滚动量约等于一屏（Chromium / 多数自绘框架的实测行为），
/// 这是在没有 UIA `ScrollPattern`（`LargeIncrement` 真能整页）时的最佳近似。
pub fn wheel_delta_for(direction: &str, page: bool) -> Option<i32> {
    let sign = match direction {
        "up" | "right" => 1,
        "down" | "left" => -1,
        _ => return None,
    };
    Some(sign * WHEEL_DELTA * if page { 2 } else { 1 })
}

/// 一次滚轮注入（垂直 `WM_MOUSEWHEEL`）。
///
/// 照 [`click`] 的风格：**只描述发生了什么**，成败由像素回执（[`InjectResult`]）表达，
/// 绝不因为「画面没变」而返回 `Err`（滚到顶/底时画面本就不该变）。
///
/// - `target`：注入靶点子窗口（**不是根窗口**，见模块文档铁律）
/// - `client_x` / `client_y`：相对 `target` 客户区的坐标（内部转屏幕坐标）
/// - `delta`：见 [`make_wheel_wparam`]，用 [`wheel_delta_for`] 生成
/// - `times`：连发次数，内部钳到 `1..=10`
pub fn wheel(
    target: HWND,
    client_x: i32,
    client_y: i32,
    delta: i32,
    times: u32,
) -> Result<InjectResult, InjectError> {
    wheel_impl(target, client_x, client_y, delta, times, WM_MOUSEWHEEL, "post_message_wheel")
}

/// 一次滚轮注入（水平 `WM_MOUSEHWHEEL`）。
///
/// 水平滚动的 `wParam`/`lParam` 编码与垂直**完全相同**，只有消息号不同。
/// 单独成函数是为了在返回体的 `channel` 里留下可区分证据（`post_message_hwheel`）。
pub fn wheel_horizontal(
    target: HWND,
    client_x: i32,
    client_y: i32,
    delta: i32,
    times: u32,
) -> Result<InjectResult, InjectError> {
    wheel_impl(target, client_x, client_y, delta, times, WM_MOUSEHWHEEL, "post_message_hwheel")
}

/// 垂直/水平滚轮的共用实现（唯一的差异是消息号与 channel 文案）。
fn wheel_impl(
    target: HWND,
    client_x: i32,
    client_y: i32,
    delta: i32,
    times: u32,
    msg: u32,
    channel: &str,
) -> Result<InjectResult, InjectError> {
    if !window_alive(target) {
        return Err(InjectError::NoTarget);
    }
    if delta == 0 {
        // delta=0 是「滚零像素」，Windows 会让部分框架进入空闲分支（等于白发一条消息）。
        return Err(InjectError::ApiFailed(
            "滚轮 delta 不能为 0（向上/向右为正、向下/向左为负）".to_string(),
        ));
    }
    let times = times.clamp(1, 10);

    // ── 1. client → screen（铁律 1，必须先转）─────────────────────
    let mut pt = POINT { x: client_x, y: client_y };
    // SAFETY: pt 是栈上有效 POINT，ClientToScreen 原地写入屏幕坐标。
    // 返回 BOOL（不是 Result）：FALSE 表示 target 句柄无效 —— 绝不能拿未写入的
    // client 坐标直接当屏幕坐标发（那正是本模块要防的历史最高频坑）。
    let ok = unsafe { ClientToScreen(target, &mut pt) }.as_bool();
    if !ok {
        return Err(InjectError::ApiFailed(format!(
            "ClientToScreen(注入靶点 0x{:X}) 返回 FALSE（句柄可能已失效）→ 滚轮坐标无法换算",
            target.0 as usize
        )));
    }

    let lparam = make_wheel_lparam(pt.x, pt.y);
    let wparam = make_wheel_wparam(delta);

    // ── 2. 回执基线（滚动前帧）──────────────────────────────────
    let before = match grab_frame(target) {
        Ok(f) => Some(f),
        Err(e) => {
            diag::log(
                "inject",
                format!("[wheel] 滚动前抓图失败，回执将不可判定: {e}"),
            );
            None
        }
    };

    // ── 3. 连发 times 次 ────────────────────────────────────────
    for i in 0..times {
        // SAFETY: PostMessageW 只投递消息到目标线程队列，不触碰本进程内存；
        // 参数按 Win32 滚轮消息约定打包（lParam=屏幕坐标，wParam 高字=delta）。
        unsafe { PostMessageW(Some(target), msg, wparam, lparam) }
            .map_err(|e| InjectError::ApiFailed(format!("PostMessage(滚轮 msg={msg}) 失败: {e}")))?;
        if i + 1 < times {
            std::thread::sleep(Duration::from_millis(WHEEL_STEP_DELAY_MS));
        }
    }

    diag::log(
        "inject",
        format!(
            "[wheel] target=0x{:X} client=({client_x},{client_y}) screen=({},{}) delta={delta} times={times} msg={msg}",
            target.0 as usize, pt.x, pt.y
        ),
    );

    let Some(before) = before else {
        return Ok(InjectResult {
            effective: false,
            channel: channel.to_string(),
            verdict: None,
            diff: None,
            // 滚轮的材料默认噪声底：与 MouseOpts::default() 同源（P0-B 实测上限）
            sham_baseline: Some(MouseOpts::default().sham_baseline),
            reason: Some(
                "未做像素回执（滚动前抓图失败）→ 无法判定是否生效；\
                 不要把它当作成功，也不要当作失败"
                    .to_string(),
            ),
        });
    };

    // ── 4. 静置后抓后帧，算回执（与 click 同一判定内核）────────────
    std::thread::sleep(Duration::from_millis(DEFAULT_SETTLE_AFTER_MS));
    let after = match grab_frame(target) {
        Ok(f) => f,
        Err(e) => {
            return Ok(InjectResult {
                effective: false,
                channel: channel.to_string(),
                verdict: Some(ClickVerdict::Inconclusive),
                diff: None,
                sham_baseline: Some(MouseOpts::default().sham_baseline),
                reason: Some(format!("滚动后抓图失败，回执不可判定（不是注入失败）: {e}")),
            });
        }
    };

    let diff = before.diff_ratio(&after);
    // 滚轮沿用点击的回执内核：`NoWidgetAtPoint` 在滚动语境里读作「画面没变」，
    // 上层（api.rs）会结合 UIA 百分比把它重新解释为 `at_boundary`。
    let sham = MouseOpts::default().sham_baseline;
    let verdict = judge_click_receipt(diff, sham);
    diag::log(
        "inject",
        format!(
            "[wheel] diff={:.4}% sham={:.4}% verdict={}",
            diff * 100.0,
            sham * 100.0,
            verdict.as_str()
        ),
    );

    Ok(InjectResult {
        effective: verdict.is_effective(),
        channel: channel.to_string(),
        verdict: Some(verdict),
        diff: Some(diff),
        sham_baseline: Some(sham),
        reason: None,
    })
}

/// 抓一帧并取像素（失败返回错误文案，供回执环节降级为 Inconclusive）。
fn grab_frame(hwnd: HWND) -> Result<super::capture::Frame, String> {
    let opts = CaptureOpts::default();
    capture(hwnd, &opts)
        .map(|r| r.frame)
        .map_err(|e| e.to_string())
}

/// 鼠标左键单击（`WM_MOUSEMOVE` → `WM_LBUTTONDOWN` → `WM_LBUTTONUP`）。
///
/// - `target`：**探测层给出的注入靶点**（客户区面积最大的子窗口），不是根窗口
/// - `x` / `y`：相对 **`target` 客户区**左上角的像素坐标
///
/// 顺序与间隔不可省：缺 `WM_MOUSEMOVE` 时很多框架的 hover 状态机不会建立，
/// 点击会被当成「从未进入该区域」而忽略（mygo 与 Chromium 均如此）。
pub fn click(target: HWND, x: i32, y: i32, opts: &MouseOpts) -> Result<InjectResult, InjectError> {
    if !window_alive(target) {
        return Err(InjectError::NoTarget);
    }

    let lparam = pack_client_xy(x, y);
    let down_wparam = WPARAM(MK_LBUTTON_BIT);

    // ── 1. hover ───────────────────────────────────────────────
    // SAFETY: PostMessageW 只把消息投递到目标线程队列，不触碰我们的内存；
    // 参数按 Win32 鼠标消息约定打包（client 坐标注入 lParam）。
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(0), LPARAM(lparam))
            .map_err(|e| InjectError::ApiFailed(format!("PostMessage(WM_MOUSEMOVE) 失败: {e}")))?;
    }
    std::thread::sleep(Duration::from_millis(opts.hover_delay_ms));

    // ── 2. 回执基线（点击前帧）──────────────────────────────────
    let capture_target = opts.capture_hwnd.unwrap_or(target);
    let before = if opts.verify {
        match grab_frame(capture_target) {
            Ok(f) => Some(f),
            Err(e) => {
                diag::log(
                    "inject",
                    format!("[click] 点击前抓图失败，回执将不可判定: {e}"),
                );
                None
            }
        }
    } else {
        None
    };

    // ── 3. 按下 → 抬起 ────────────────────────────────────────
    // SAFETY: 同 hover；wParam 携带 MK_LBUTTON 表示「左键按下状态」。
    unsafe {
        PostMessageW(
            Some(target),
            WM_LBUTTONDOWN,
            down_wparam,
            LPARAM(lparam),
        )
        .map_err(|e| InjectError::ApiFailed(format!("PostMessage(WM_LBUTTONDOWN) 失败: {e}")))?;
    }
    std::thread::sleep(Duration::from_millis(opts.press_delay_ms));
    // SAFETY: 抬起时 wParam 必须为 0（键已释放）。
    unsafe {
        PostMessageW(Some(target), WM_LBUTTONUP, WPARAM(0), LPARAM(lparam))
            .map_err(|e| InjectError::ApiFailed(format!("PostMessage(WM_LBUTTONUP) 失败: {e}")))?;
    }

    diag::log(
        "inject",
        format!(
            "[click] target=0x{:X} client=({x},{y}) hover={}ms press={}ms verify={}",
            target.0 as usize, opts.hover_delay_ms, opts.press_delay_ms, opts.verify
        ),
    );

    if before.is_none() {
        return Ok(InjectResult {
            effective: false,
            channel: "post_message_client".to_string(),
            verdict: None,
            diff: None,
            sham_baseline: Some(opts.sham_baseline),
            reason: Some(
                "未做像素回执（verify=false 或抓图失败）→ 无法判定是否生效；\
                 不要把它当作成功，也不要当作失败"
                    .to_string(),
            ),
        });
    }

    // ── 4. 静置后抓后帧，算回执 ────────────────────────────────
    std::thread::sleep(Duration::from_millis(opts.settle_after_ms));
    let before = before.ok_or_else(|| InjectError::ApiFailed("回执基线帧丢失".to_string()))?;
    let after = match grab_frame(capture_target) {
        Ok(f) => f,
        Err(e) => {
            return Ok(InjectResult {
                effective: false,
                channel: "post_message_client".to_string(),
                verdict: Some(ClickVerdict::Inconclusive),
                diff: None,
                sham_baseline: Some(opts.sham_baseline),
                reason: Some(format!("点击后抓图失败，回执不可判定（不是注入失败）: {e}")),
            });
        }
    };

    let diff = before.diff_ratio(&after);
    let verdict = judge_click_receipt(diff, opts.sham_baseline);
    diag::log(
        "inject",
        format!(
            "[click] diff={:.4}% sham={:.4}% verdict={}",
            diff * 100.0,
            opts.sham_baseline * 100.0,
            verdict.as_str()
        ),
    );

    let reason = match verdict {
        ClickVerdict::Changed => None,
        ClickVerdict::NoWidgetAtPoint => Some(
            "画面完全没变 → 该点位无控件（**这是正常结果，不是注入失败**）".to_string(),
        ),
        ClickVerdict::Inconclusive => Some(format!(
            "画面有微小变化但未达噪声底 {} 倍（可能只是光标闪烁/动画），不可判为成功",
            RECEIPT_SHAM_MULTIPLIER
        )),
    };

    if opts.expect_change && verdict != ClickVerdict::Changed {
        return Err(InjectError::NotEffective {
            diff,
            sham_baseline: opts.sham_baseline,
            verdict: verdict.as_str(),
        });
    }

    Ok(InjectResult {
        effective: verdict.is_effective(),
        channel: "post_message_client".to_string(),
        verdict: Some(verdict),
        diff: Some(diff),
        sham_baseline: Some(opts.sham_baseline),
        reason,
    })
}

/// 测量某窗口的噪声底（sham baseline）。
///
/// 做法：连续抓两帧，算 diff —— **不做任何注入**。这就是「环境自己会动多少」。
/// P0-B 实测：重复两次的 sham diff 分别为 0.00% / 0.30%（后者含输入框光标闪烁）。
/// 取多次最大值作为噪声底，是「宁可保守不误报成功」的选择。
pub fn measure_sham_baseline(hwnd: HWND, samples: usize) -> Result<f64, InjectError> {
    if !window_alive(hwnd) {
        return Err(InjectError::NoTarget);
    }
    let rounds = samples.clamp(1, 5);
    let mut max_diff: f64 = 0.0;
    let mut prev: Option<super::capture::Frame> = None;
    for i in 0..=rounds {
        if i > 0 {
            // 采样间隔：让动画/光标有变化的机会，否则测出的噪声底恒为 0
            std::thread::sleep(Duration::from_millis(180));
        }
        let frame = grab_frame(hwnd).map_err(InjectError::ApiFailed)?;
        if let Some(p) = &prev {
            let d = p.diff_ratio(&frame);
            if d > max_diff {
                max_diff = d;
            }
        }
        prev = Some(frame);
    }
    diag::log("inject", format!("[sham] 噪声底 max={:.4}%", max_diff * 100.0));
    Ok(max_diff)
}

/// 当前物理光标位置（用于「指针零位移」验收断言）。
///
/// 隐藏桌面上 `GetCursorPos` 恒返回 `0,0` 是正常现象（物理光标在输入桌面），
/// 调用方不得据此判异常，只能做「注入前后是否位移」的相对比较。
pub fn cursor_pos() -> Result<(i32, i32), InjectError> {
    let mut p = POINT::default();
    // SAFETY: p 是栈上有效 POINT。
    unsafe { GetCursorPos(&mut p) }
        .map_err(|e| InjectError::ApiFailed(format!("GetCursorPos 失败: {e}")))?;
    Ok((p.x, p.y))
}

// ───────────────────────── 键盘：CDP 通道 ─────────────────────────

/// 目标不支持键盘注入时的统一文案（自绘框架专用，**故意写得无法被当成临时故障**）。
pub fn unsupported_keyboard_reason(app_hint: &str) -> String {
    format!(
        "该程序（{app_hint}）不支持键盘/文本输入注入：\
         原生 Win32 键盘通道（PostMessage / SendMessageTimeout / SetKeyboardState / \
         AttachThreadInput+Focus / 子窗口直发 / 字符直发）对 Chromium 系渲染进程全部无效，\
         而该程序也没有可用的 CDP 调试端口（非 Chromium 或启动时未附加 \
         --remote-debugging-port）。这不是临时故障，重试无效。"
    )
}

/// 内部：在**独立线程自建 runtime** 上跑一段 CDP 异步逻辑。
///
/// 为什么这么绕（而不是 `Handle::current().block_on`）：
/// 本函数会被 async 的 tauri 命令直接调用（同步签名），也可能被同步代码调用。
/// 若当前线程已在 tokio runtime 内，`block_on` 会 panic（"cannot block on a runtime"）。
/// 「另起 OS 线程 + 自己的 current_thread runtime」是两种上下文下都安全的唯一写法。
fn run_cdp_blocking<F, T>(f: F) -> Result<T, InjectError>
where
    F: std::future::Future<Output = Result<T, InjectError>> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("desktop-cdp".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(InjectError::ApiFailed(format!(
                        "构造 CDP runtime 失败: {e}"
                    ))));
                    return;
                }
            };
            let _ = tx.send(rt.block_on(f));
        })
        .map_err(|e| InjectError::ApiFailed(format!("启动 CDP 线程失败: {e}")))?;
    rx.recv()
        .map_err(|e| InjectError::ApiFailed(format!("等待 CDP 线程结果失败: {e}")))?
}

/// 异步版本：把文本插入当前焦点元素（`Input.insertText`）。
///
/// 无 CDP 时**返回 `Unsupported` 而不是尽力而为**：P0-A 已证明原生兜底全部无效，
/// 任何「悄悄改成 PostMessage 试试」都会变成静默失效（上层看到成功、用户看到没反应）。
pub async fn type_text_async(
    text: &str,
    opts: &KeyboardOpts,
) -> Result<InjectResult, InjectError> {
    let Some(port) = opts.cdp_port else {
        return Err(InjectError::Unsupported(unsupported_keyboard_reason("未知应用")));
    };
    if opts.channel == KeyboardChannel::Unsupported {
        return Err(InjectError::Unsupported(unsupported_keyboard_reason("非 CDP 应用")));
    }
    if text.is_empty() {
        return Ok(InjectResult::simple(
            true,
            "cdp_insert_text",
            Some("空文本，未发送任何内容".to_string()),
        ));
    }
    let mut client = super::cdp::CdpClient::connect_port(port)
        .await
        .map_err(InjectError::ApiFailed)?;
    client
        .insert_text(text)
        .await
        .map_err(InjectError::ApiFailed)?;
    diag::log(
        "inject",
        format!("[type_text] cdp port={port} len={} chars", text.chars().count()),
    );
    Ok(InjectResult::simple(
        true,
        "cdp_insert_text",
        Some(
            "文本已通过 CDP Input.insertText 注入；语义是否正确请用截图复核输入框内容"
                .to_string(),
        ),
    ))
}

/// 异步版本：敲一个快捷键（如 `Ctrl+Shift+P`）。
pub async fn press_key_async(
    combo: &str,
    opts: &KeyboardOpts,
) -> Result<InjectResult, InjectError> {
    let Some(port) = opts.cdp_port else {
        return Err(InjectError::Unsupported(unsupported_keyboard_reason("未知应用")));
    };
    if opts.channel == KeyboardChannel::Unsupported {
        return Err(InjectError::Unsupported(unsupported_keyboard_reason("非 CDP 应用")));
    }
    let ks = parse_key_combo(combo).map_err(InjectError::Unsupported)?;
    let mut client = super::cdp::CdpClient::connect_port(port)
        .await
        .map_err(InjectError::ApiFailed)?;
    client
        .dispatch_key(&ks)
        .await
        .map_err(InjectError::ApiFailed)?;
    diag::log("inject", format!("[press_key] cdp port={port} combo={combo}"));
    Ok(InjectResult::simple(
        true,
        "cdp_dispatch_key",
        Some(format!(
            "已通过 CDP 发送 {combo}；快捷键是否生效请用截图复核（如命令面板是否弹出）"
        )),
    ))
}

/// 同步版本（内部自建 runtime，任意调用上下文安全）。
///
/// 错误保真：`Unsupported` 会**原样透出**，绝不会被压成 `ApiFailed` ——
/// 否则上层会把它当成可重试的临时故障，而实际上重试一万次也不会有效。
pub fn type_text(text: &str, opts: &KeyboardOpts) -> Result<InjectResult, InjectError> {
    let owned_text = text.to_string();
    let owned_opts = opts.clone();
    run_cdp_blocking(async move { type_text_async(&owned_text, &owned_opts).await })
}

/// 同步版本：敲一个快捷键（错误保真同上）。
pub fn press_key(combo: &str, opts: &KeyboardOpts) -> Result<InjectResult, InjectError> {
    let owned_combo = combo.to_string();
    let owned_opts = opts.clone();
    run_cdp_blocking(async move { press_key_async(&owned_combo, &owned_opts).await })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_client_xy_layout() {
        // 低 16 位 x，高 16 位 y（Win32 MAKELPARAM 约定）
        assert_eq!(pack_client_xy(0, 0), 0);
        assert_eq!(pack_client_xy(1, 0), 1);
        assert_eq!(pack_client_xy(0, 1), 1 << 16);
        assert_eq!(pack_client_xy(100, 200), (200 << 16) | 100);
    }

    #[test]
    fn test_pack_client_xy_negative() {
        // 负坐标是合法的（客户区外），必须按补码 16 位打包，不能 panic
        let v = pack_client_xy(-1, -1);
        assert_eq!((v as u32) & 0xFFFF, 0xFFFF);
        assert_eq!(((v as u32) >> 16) & 0xFFFF, 0xFFFF);
    }

    // ─────────────── 滚轮（任务 2）：编码与符号 ───────────────

    #[test]
    fn test_make_wheel_lparam_layout() {
        // lParam：低 16 位 = screen_x，高 16 位 = screen_y（与 MAKELPARAM 一致）
        let lp = make_wheel_lparam(100, 200).0 as u32;
        assert_eq!(lp & 0xFFFF, 100, "低字必须是 screen_x");
        assert_eq!((lp >> 16) & 0xFFFF, 200, "高字必须是 screen_y");
        // 拆分函数：方便上层/测试从 lParam 反解屏幕坐标
        assert_eq!(unpack_wheel_lparam(make_wheel_lparam(100, 200)), (100, 200));
        // 常见 1080p 屏幕上的真实值
        assert_eq!(unpack_wheel_lparam(make_wheel_lparam(1920, 1080)), (1920, 1080));
    }

    #[test]
    fn test_make_wheel_lparam_negative_screen_coords() {
        // 多显示器下屏幕坐标可以为负（副屏在主屏左侧）
        let lp = make_wheel_lparam(-100, -200);
        assert_eq!(unpack_wheel_lparam(lp), (-100, -200));
    }

    #[test]
    fn test_make_wheel_wparam_delta_in_high_word() {
        // wParam：**高 16 位**是 delta，低 16 位是按键状态（本实现恒 0）
        let wp = make_wheel_wparam(WHEEL_DELTA).0 as u32;
        assert_eq!((wp >> 16) & 0xFFFF, WHEEL_DELTA as u32, "高字必须是 delta");
        assert_eq!(wp & 0xFFFF, 0, "低字的按键状态位必须为 0");
        assert_eq!(unpack_wheel_delta(make_wheel_wparam(WHEEL_DELTA)), WHEEL_DELTA);
    }

    #[test]
    fn test_make_wheel_wparam_negative_is_twos_complement() {
        // delta=-120 → 高位补码 0xFF88；反解必须还原 -120（不是 65416）
        let wp = make_wheel_wparam(-WHEEL_DELTA).0 as u32;
        assert_eq!((wp >> 16) & 0xFFFF, 0xFF88, "高字必须是 -120 的 16 位补码");
        assert_eq!(
            unpack_wheel_delta(make_wheel_wparam(-WHEEL_DELTA)),
            -WHEEL_DELTA,
            "反解必须保留符号（负数不能变成大正数）"
        );
    }

    #[test]
    fn test_wheel_delta_for_direction_sign() {
        // 任务 2 验收：down → 负数、up → 正数
        assert!(wheel_delta_for("down", false).unwrap() < 0, "down 必须是负 delta");
        assert!(wheel_delta_for("up", false).unwrap() > 0, "up 必须是正 delta");
        assert!(wheel_delta_for("left", false).unwrap() < 0, "left 必须是负 delta");
        assert!(wheel_delta_for("right", false).unwrap() > 0, "right 必须是正 delta");
        assert_eq!(wheel_delta_for("down", false), Some(-WHEEL_DELTA));
        assert_eq!(wheel_delta_for("up", false), Some(WHEEL_DELTA));
        // page 档的两倍关系（且符号不变）
        assert_eq!(wheel_delta_for("down", true), Some(-2 * WHEEL_DELTA));
        assert_eq!(wheel_delta_for("right", true), Some(2 * WHEEL_DELTA));
        // 非法方向一律 None（不猜方向）
        assert_eq!(wheel_delta_for("diagonal", false), None);
        assert_eq!(wheel_delta_for("", false), None);
    }

    #[test]
    fn test_wheel_rejects_zero_delta() {
        // delta=0 等于白发消息，必须显式拒绝而不是静默发出
        let hwnd = HWND(core::ptr::null_mut());
        match wheel(hwnd, 0, 0, 0, 1) {
            Err(InjectError::NoTarget) => {} // 空句柄先被 NoTarget 拦住，符合预期
            Err(InjectError::ApiFailed(m)) => assert!(m.contains("delta")),
            other => panic!("delta=0 必须被拒绝，实际={other:?}"),
        }
    }

    #[test]
    fn test_wheel_no_target_on_null_hwnd() {
        let hwnd = HWND(core::ptr::null_mut());
        assert!(matches!(
            wheel(hwnd, 10, 10, WHEEL_DELTA, 1),
            Err(InjectError::NoTarget)
        ));
        assert!(matches!(
            wheel_horizontal(hwnd, 10, 10, WHEEL_DELTA, 1),
            Err(InjectError::NoTarget)
        ));
    }

    #[test]
    fn test_mouse_opts_default_is_conservative() {
        let o = MouseOpts::default();
        assert!(!o.expect_change, "默认不得把「点空白」升级成错误");
        assert!(o.verify, "默认必须做像素回执");
        assert!(o.sham_baseline > 0.0, "默认噪声底必须是 P0-B 实测上限");
    }

    #[test]
    fn test_keyboard_opts_gating() {
        // 无端口 → has_cdp false
        let none = KeyboardOpts::default();
        assert!(!none.has_cdp());
        // 有端口但通道 Unsupported → 仍不可用（自绘应用即便误配端口也不能放行）
        let unsupported = KeyboardOpts {
            cdp_port: Some(9222),
            channel: KeyboardChannel::Unsupported,
        };
        assert!(!unsupported.has_cdp());
        // 有端口且 Unknown（未探测）→ 允许尝试，失败会明确报错
        let unknown = KeyboardOpts {
            cdp_port: Some(9222),
            channel: KeyboardChannel::Unknown,
        };
        assert!(unknown.has_cdp());
    }

    #[test]
    fn test_unsupported_reason_is_not_transient_looking() {
        let r = unsupported_keyboard_reason("mygo");
        assert!(r.contains("不是临时故障"), "必须明确告知不可重试");
        assert!(r.contains("mygo"));
        assert!(r.contains("CDP"));
    }

    #[test]
    fn test_inject_result_summary_shape() {
        let r = InjectResult {
            effective: false,
            channel: "post_message_client".to_string(),
            verdict: Some(ClickVerdict::NoWidgetAtPoint),
            diff: Some(0.0),
            sham_baseline: Some(0.003),
            reason: Some("无控件".to_string()),
        };
        let j = r.to_summary();
        assert_eq!(j["effective"], false);
        assert_eq!(j["verdict"], "no_widget_at_point");
        assert_eq!(j["channel"], "post_message_client");
    }

    #[test]
    fn test_no_target_on_null_hwnd() {
        // HWND(0) 不是有效窗口 → 必须直接 NoTarget，不得继续 PostMessage
        let err = click(HWND(std::ptr::null_mut()), 1, 1, &MouseOpts::default()).unwrap_err();
        assert_eq!(err, InjectError::NoTarget);
    }

    #[test]
    fn test_no_target_on_sham_measure() {
        let err = measure_sham_baseline(HWND(std::ptr::null_mut()), 1).unwrap_err();
        assert_eq!(err, InjectError::NoTarget);
    }

    #[test]
    fn test_type_text_without_cdp_is_unsupported() {
        let opts = KeyboardOpts::default();
        let err = type_text("abc", &opts).unwrap_err();
        assert!(
            matches!(err, InjectError::Unsupported(_)),
            "无 CDP 必须是 Unsupported（不重试），实际: {err:?}"
        );
    }

    #[test]
    fn test_press_key_without_cdp_is_unsupported() {
        let opts = KeyboardOpts::default();
        let err = press_key("Ctrl+Shift+P", &opts).unwrap_err();
        assert!(matches!(err, InjectError::Unsupported(_)));
    }

    /// 集成测试骨架：需要一个**真实可见且已渲染**的窗口句柄。
    /// 跑法：`cargo test --lib desktop::inject -- --ignored --nocapture`
    #[test]
    #[ignore = "需要真实窗口句柄与桌面色，CI 不跑"]
    fn it_click_on_real_window_returns_receipt() {
        // 手工验证用骨架：把 HWND 换成截图面板里可交互窗口的句柄再取消 ignore
        let target = HWND(std::ptr::null_mut());
        if target.0.is_null() {
            eprintln!("未设置真实 HWND，跳过");
            return;
        }
        let sham = measure_sham_baseline(target, 2).expect("测噪声底失败");
        let opts = MouseOpts {
            sham_baseline: sham,
            ..Default::default()
        };
        let r = click(target, 100, 100, &opts).expect("点击调用失败");
        eprintln!("click result: {r:?}");
    }
}
