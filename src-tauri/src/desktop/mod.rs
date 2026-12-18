//! # desktop 域：桌面应用 computer use 的底层地基
//!
//! 本域负责「把被控桌面应用跑在**用户看不见**的地方，并能对它有控制权」：
//!
//! | 子模块 | 职责 | 平台 |
//! |---|---|---|
//! | [`diag`] | 诊断日志（`desktop_debug.log`），把每次 Win32 调用的真实统计值落盘 | 全平台可编译 |
//! | [`policy`] | 跨子模块共享的门禁/回执阈值常量与纯判定逻辑（无 Win32 依赖，可单测） | 全平台可编译 |
//! | [`hidden_desktop`] | 隐藏桌面创建 + 进程启动 + Job Object 防孤儿 + 两条防假 PASS 断言 | 仅 Windows |
//! | [`capture`] | 抓图（**仅信 `PrintWindow(PW_RENDERFULLCONTENT)`**）+ 像素门禁 + BMP 存证 | 仅 Windows |
//!
//! ## 为什么 `hidden_desktop` / `capture` 带 `#![cfg(windows)]`
//! 它们直接调用 `user32`/`gdi32`/`kernel32`，在非 Windows 平台没有任何等价物。
//! 给整个文件加 `#![cfg(windows)]` 而不是逐个 fn 加，是为了让「本模块非 Windows → 空模块」
//! 这一事实在文件头一眼可见，避免将来有人在 CI 的 Linux 上误以为这些能力可用。
//!
//! ## 分层约定（探测层/注入层已按此实现）
//! 1. **能力探测**只做只读查询（`list_windows` / `capture` / `probe`），不得改变目标状态。
//! 2. **注入**必须经由探测得出的真实靶点句柄（客户区面积最大的**子**窗口），
//!    绝不默认根窗口 —— 打错窗口会被 `DefWindowProc` 静默丢弃（返回 True 但 diff=0）。
//! 3. 任何「看起来成功了」的判定都必须有**像素级回执**（`Frame::diff_ratio`）支撑，
//!    不能只信 Win32 返回值。
//!
//! ## 数据流（谁调谁）
//! ```text
//! HiddenDesktop::spawn_on_desktop  →  pid + 窗口句柄
//!                                       │
//!                probe::probe(pid,hwnd) ▼        （只读：能力矩阵 9 项）
//!                             Capability ──► probe::recommend_strategy → Strategy
//!                                  │
//!          inject_target（客户区最大子窗口）
//!                                  ▼
//!               inject::click(target,x,y)      （鼠标：PostMessage 三连 + 像素回执）
//!               inject::type_text(KeyboardOpts) （键盘：必须 CDP，否则 Unsupported）
//!                                  │
//!                                  ▼
//!                     capture::capture(hwnd)    （回执取数与面板展示）
//! ```
//!
//! 关键约束：`inject` 永不自行挑选靶点，**必须**吃 `probe` 给出的 `inject_target`；
//! 「点空白」与「注入失败」是两种不同语义（详见 [`inject`] 模块文档）。

pub mod diag;
pub mod policy;

#[cfg(windows)]
pub mod adapter;
#[cfg(windows)]
pub mod adapters;
#[cfg(windows)]
pub mod api;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod cdp;
#[cfg(windows)]
pub mod hidden_desktop;
#[cfg(windows)]
pub mod inject;
#[cfg(windows)]
pub mod probe;
#[cfg(windows)]
pub mod session;

/// 端到端验收实证（仅 `cfg(test)` 编译；`#[ignore]` 用例需真实 GUI 程序）。
#[cfg(all(windows, test))]
mod e2e_acceptance;

#[cfg(windows)]
pub use adapter::{adapter_name_for, global_adapters, DesktopAdapter, LaunchPlan};
#[cfg(windows)]
pub use api::{
    desktop_abort, desktop_batch, desktop_close, desktop_get_debug_state, desktop_launch,
    desktop_list_sessions, desktop_probe, desktop_screenshot, desktop_snapshot,
};
#[cfg(windows)]
pub use session::{
    global_desktop_manager, resolve_session_key, DesktopManager, DesktopSession, LaunchSpec,
    DEFAULT_SESSION_KEY,
};

#[cfg(windows)]
pub use capture::{
    analyze_pixels, capture, save_bmp, CaptureError, CaptureOpts, CaptureReport, Frame, PixelStats,
};
#[cfg(windows)]
pub use cdp::{parse_key_combo, CdpClient, KeyStroke};
#[cfg(windows)]
pub use hidden_desktop::{HiddenDesktop, SpawnedProcess, WindowInfo};
#[cfg(windows)]
pub use inject::{
    click, cursor_pos, measure_sham_baseline, press_key, type_text, InjectError, InjectResult,
    KeyboardOpts, MouseOpts,
};
#[cfg(windows)]
pub use probe::{
    probe, probe_plain, recommend_strategy, Capability, InjectTarget, ProbeOpts, Strategy,
};
