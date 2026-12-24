//! # 探测层：9 项能力矩阵 + 注入靶点选区 + 策略推荐 + 缓存
//!
//! ## 为什么必须有独立的探测层（P0-B 的四条实测推翻）
//! 先验假设「自绘界面 ⇒ UIA 为空 ⇒ 只能盲点」**被实测推翻**：
//!
//! | 先验假设 | P0-B 实测事实 |
//! |---|---|
//! | 自绘 ⇒ UIA 必空 | mygo 的 `descendantCount` = 79 / 72，**有完整 UIA 树** |
//! | 有 UIA 树就能按 Name 定位 | `ControlType.Button` 的 `Name` **全是空字符串** → 无法按名定位 |
//! | 点根窗口即可 | 打根窗口 3 点全 `diff=0.00%`；打**客户区最大子窗口** `diff=2.67%`（噪声底 0.30%，8.9 倍） |
//! | 注入一定生效 | 依赖 `GetCursorPos` 防伪的框架，注入会被丢弃 → 必须暴露 `cursor_pos_guarded` |
//!
//! 于是能力矩阵必须拆成**互相独立**的字段：
//! - `uia_available`（有没有树）与 `uia_names_usable`（名字能不能用）**不是一回事**；
//! - `inject_target` 必须**实测选出来**（客户区面积最大的子窗口），不能默认根窗口；
//! - `cursor_pos_guarded` 必须单独暴露，否则上层会把「框架防伪」误判成「注入 API 用错了」。
//!
//! ## 真实实现 vs 占位（不隐瞒）
//! | 能力项 | 状态 |
//! |---|---|
//! | `is_standard_hwnd` | **真实**（`IsWindow` + `GetClassNameW` + pid 反查） |
//! | `integrity_match` | **真实**（`GetTokenInformation(TokenIntegrityLevel)` 双向比较 SID RID） |
//! | `uia_available` / `uia_names_usable` | **真实**（`CUIAutomation` + `ElementFromHandle` + `FindAll(Descendants)`，采样上限 400） |
//! | `capture_channel` | **真实**（当前只有 PrintWindow(PW2) 一条可信通道；`capture` 模块已实测） |
//! | `inject_target` | **真实**（`EnumChildWindows` + `GetClientRect` 求最大客户区） |
//! | `cursor_pos_guarded` | **启发式**（默认 false；基于累计注入回执率推断，见 `infer_cursor_guarded`） |
//! | `cdp_available` | **真实但保守**（只信「启动策略给出的端口 + TCP 连通性」；命令行解析未做，理由见 `cdp_available` 注释） |
//! | `keyboard_channel` | **真实**（由 `cdp_available` 决定 Cdp / Unsupported，无第三态） |
//! | `framework_hint` | **真实但粗粒度**（窗口类名 + 可执行文件名指纹） |
//! | `inject_echo_rate` | **真实**（由 `record_inject_outcome` 累计的真实回执统计） |

#![cfg(windows)]

use std::collections::HashMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationElement, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, CUIAutomation, ToggleState,
    ToggleState_Off, ToggleState_On, TreeScope_Descendants, UIA_InvokePatternId,
    UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
};
/// 滚动幅度的 UIA 常量（**re-export**）。
///
/// 为什么 re-export：这些常量在 windows 0.61 里的路径是
/// `windows::Win32::UI::Accessibility::ScrollAmount_*`（值是 `ScrollAmount(i32)` 的
/// const，**不是枚举变体** —— 写成 `match state { ScrollAmount_NoAmount => ... }`
/// 会被当作绑定模式永远命中第一条，与 ToggleState 是同一个坑）。
/// re-export 让上层（`api.rs` / 单测）无需记 windows crate 的路径，
/// 也把「滚动语义词汇」集中在本模块一处。
pub use windows::Win32::UI::Accessibility::{
    ScrollAmount, ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetClientRect, GetWindowRect, GetWindowThreadProcessId,
    IsWindow,
};

use super::diag;
use super::policy::KeyboardChannel;

/// UIA 采样上限。
///
/// 为什么限制：UIA 每次属性读取都是**跨进程 COM 调用**（含跨进程封送），
/// 大页面（VS Code 可达数千元素）逐个读 `CurrentName` 会耗时数百毫秒到数秒。
/// 400 足以判定「Name 是否可用」这一**统计性质**（P0-B 样本量仅 79/72），
/// 又不会把工具调用拖到超时。
pub const UIA_SAMPLE_LIMIT: usize = 400;

/// `uia_names_usable` 的判定阈值。
///
/// 依据：P0-B 实测 mygo 有 79 个 descendant 但**命名元素数为 0**（Button 的 Name 全空）。
/// 因此只要「命名元素 ≥ 2 个且占采样 ≥ 2%」就认为名字可用 —— 这两个条件同时排除
/// 「只有窗口标题一个名字」这种无法用于定位的情况。
pub const UIA_NAMES_MIN_COUNT: usize = 2;
pub const UIA_NAMES_MIN_RATIO: f64 = 0.02;

/// CDP 端口连通性探测超时。localhost 的 TCP 握手在毫秒级，300ms 已足够且不拖慢探测。
pub const CDP_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);

/// `cursor_pos_guarded` 启发式的样本门槛与回执率门槛。
///
/// 逻辑：连续 ≥ 3 次「已知有控件的位置」注入都几乎无回执（< 20%），
/// 才怀疑框架在做光标防伪。单次 0 回执**必须**当作「点空白」，不能升级成防伪结论。
pub const CURSOR_GUARD_MIN_SAMPLES: u32 = 3;
pub const CURSOR_GUARD_MAX_ECHO_RATE: f64 = 0.20;

// ───────────────────────────── 注入靶点 ─────────────────────────────

/// 注入靶点。**鼠标消息必须打到它，绝不默认根窗口**（P0-B 核心结论）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectTarget {
    /// 没有可用子窗口 → 退回根窗口（此时注入大概率无效，调用方必须准备好接受
    /// `NoWidgetAtPoint`，并考虑改用 UIA 直接 Invoke）
    Root { hwnd: HWND },
    /// 客户区面积最大的子窗口（Chromium 的 `Chrome_RenderWidgetHostHWND` 就属于这类）
    Child {
        hwnd: HWND,
        /// 窗口类名（用于诊断「选中的到底是不是渲染表面」）
        class: &'static str,
        /// 客户区面积（像素²），用于证明「为什么选它」
        area: u64,
    },
}

impl InjectTarget {
    pub fn hwnd(&self) -> HWND {
        match self {
            InjectTarget::Root { hwnd } | InjectTarget::Child { hwnd, .. } => *hwnd,
        }
    }

    pub fn is_root(&self) -> bool {
        matches!(self, InjectTarget::Root { .. })
    }

    pub fn class(&self) -> &str {
        match self {
            InjectTarget::Root { .. } => "(root)",
            InjectTarget::Child { class, .. } => class,
        }
    }

    pub fn area(&self) -> u64 {
        match self {
            InjectTarget::Root { .. } => 0,
            InjectTarget::Child { area, .. } => *area,
        }
    }

    pub fn channel_label(&self) -> &'static str {
        match self {
            InjectTarget::Root { .. } => "root",
            InjectTarget::Child { .. } => "child",
        }
    }
}

/// 子窗口候选项（**纯数据**，便于脱离 Win32 单测选区算法）。
///
/// `hwnd` 存 `usize` 而不是 `HWND`：`HWND` 内含裸指针、既不 `Send` 也不方便在
/// 单测里构造；而选区算法本身只关心面积与类名，不关心句柄语义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildCandidate {
    pub hwnd: usize,
    pub class: String,
    /// 客户区面积（宽 × 高，像素²）
    pub area: u64,
}

/// 从候选里挑注入靶点（纯逻辑，可穷举单测）。
///
/// 规则（P0-B 实测 + F-04 修正 2026-12-17）：
/// 1. 面积 0 的候选**一律排除** —— 面积为 0 的窗口不可能绘制任何东西，
///    打它必然 `diff = 0.00%`（等同打错窗口）；
/// 2. **先排除已知不消费鼠标消息的合成层**（见 [`NON_CONSUMING_CLASSES`]）；
/// 3. 在剩余候选里取面积最大者（客户区面积最大的子窗口 = 实际的渲染/绘制表面）；
/// 4. 面积相同时取**先枚举到的那个**（Windows 枚举顺序即 Z 序，靠前者更可能在前台）；
/// 5. 没有可用候选 → `None`（调用方退回根窗口）。
///
/// ## ⚠️ 为什么必须排除合成层（F-04，阻断级，2026-12-17 端到端实测发现）
/// Chromium/Electron 会创建一个 `Intermediate D3D Window` 作为 GPU 合成表面，
/// 它的客户区**比真正的 `Chrome_RenderWidgetHostHWND` 更大**（实测 1310720 = 1280×1024
/// vs 786432 = 1024×768）。纯按面积选就会选中它。
///
/// 但 D3D 合成层**不消费 `WM_LBUTTONDOWN`** —— 消息被直接丢弃：
/// - 打 D3D 窗口：`diff ≈ 0.0000165`，`verdict = no_widget_at_point`，点击完全无效
/// - 同一时刻打根窗口：`diff = 0.3220`（32.2%），界面大幅变化
/// → 铁证：选靶选错了。
///
/// 影响面：任何带 D3D 合成层的 Chromium/Electron 应用（VS Code / Slack / Discord / Notion…）
/// 的 `desktop_click` 都会有约 2/3 概率完全失效。
///
/// 且它是**间歇性**的：D3D 窗口创建较早时才更大，创建较晚时面积还小于 render widget，
/// 于是表现为「有时能点、有时点了没反应」—— 这类缺陷比稳定失败更难排查。
pub fn pick_inject_target(cands: &[ChildCandidate]) -> Option<usize> {
    // 第一轮：排除不消费输入的合成层类名，在其余候选里按面积择大
    if let Some(idx) = pick_largest_filtered(cands, |c| !is_non_consuming_class(&c.class)) {
        return Some(idx);
    }
    // 第二轮（兜底）：若全是合成层（极少见），仍按面积择大而非返回 None，
    // 因为返回 None 会让调用方退回根窗口 —— 根窗口在某些程序上反而可能有效。
    pick_largest_filtered(cands, |_| true)
}

/// 已知**不消费鼠标消息**的窗口类名（小写比较）。
///
/// 这些是 GPU 合成/中转层，只负责把纹理上屏，不处理输入：
/// - `Intermediate D3D Window`：Chromium/Electron 的 D3D 合成表面（F-04 实测确认）
/// - `Chrome_*Compositor*`：Chromium 的合成器辅助窗口
/// - `Intermediate DXGI Window`：DXGI 交换链中间层
pub const NON_CONSUMING_CLASSES: &[&str] = &[
    "intermediate d3d window",
    "intermediate dxgi window",
];

/// 判断类名是否属于「不消费输入」的合成层。
pub fn is_non_consuming_class(class: &str) -> bool {
    let lower = class.trim().to_ascii_lowercase();
    if NON_CONSUMING_CLASSES.iter().any(|c| lower == *c) {
        return true;
    }
    // Chromium 合成器辅助窗口：类名形如 "Chrome_CompositorWin" / "Chrome_ChromeWidgetWin_..."
    // 用前缀匹配，避免类名细节变化导致漏判。
    lower.starts_with("chrome_compositor") || lower.contains("compositorwin")
}

/// 按面积择大，`accept` 决定候选是否参与比较。
fn pick_largest_filtered<F>(cands: &[ChildCandidate], accept: F) -> Option<usize>
where
    F: Fn(&ChildCandidate) -> bool,
{
    let mut best: Option<usize> = None;
    for (idx, c) in cands.iter().enumerate() {
        if c.area == 0 || !accept(c) {
            continue;
        }
        match best {
            None => best = Some(idx),
            Some(b) => {
                // 严格大于才替换 → 面积相同保留先枚举到的那个（Z 序优先）
                if c.area > cands[b].area {
                    best = Some(idx);
                }
            }
        }
    }
    best
}

/// `extern "system"` 回调：把子窗口信息收进 `Vec<ChildCandidate>`。
///
/// SAFETY 说明集中在调用处：`lparam` 携带一个指向栈上 `Vec` 的裸指针，
/// 该 `Vec` 在 `EnumChildWindows` 返回前一直存活（同步枚举），不存在悬垂。
unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: 见函数文档 —— 指针由调用方保证在枚举期间有效且独占。
    let out = unsafe { &mut *(lparam.0 as *mut Vec<ChildCandidate>) };

    let mut class_buf = [0u16; 256];
    // SAFETY: class_buf 是有效可写缓冲；GetClassNameW 只写入不超过 len 的宽字符。
    let n = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    let class = if n > 0 {
        String::from_utf16_lossy(&class_buf[..n as usize])
    } else {
        String::new()
    };

    let mut rect = RECT::default();
    // SAFETY: rect 是栈上有效 RECT；句柄失效时返回 Err，此处按面积 0 处理。
    let area = unsafe { GetClientRect(hwnd, &mut rect) }
        .ok()
        .map(|_| {
            let w = (rect.right - rect.left).max(0) as u64;
            let h = (rect.bottom - rect.top).max(0) as u64;
            w * h
        })
        .unwrap_or(0);

    out.push(ChildCandidate {
        hwnd: hwnd.0 as usize,
        class,
        area,
    });
    // 返回 TRUE 表示继续枚举（与 EnumXxx 家族约定一致：一路 TRUE 走完 → 函数返回 FALSE）
    BOOL(1)
}

/// 枚举某窗口的直接+递归子窗口（`EnumChildWindows` 本身是递归的）。
fn enumerate_children(parent: HWND) -> Vec<ChildCandidate> {
    let mut out: Vec<ChildCandidate> = Vec::new();
    let ptr = &mut out as *mut Vec<ChildCandidate>;
    // SAFETY: ptr 指向栈上 Vec，EnumChildWindows 为同步调用，返回后指针不再被使用。
    // EnumChildWindows 正常结束返回 FALSE 且 GetLastError == 0（EnumXxx 家族通病，
    // 见 hidden_desktop 模块文档），因此这里**刻意忽略返回值**，只看收集结果。
    unsafe {
        let _ = EnumChildWindows(Some(parent), Some(enum_child_proc), LPARAM(ptr as isize));
    }
    out
}

/// 探测某窗口的注入靶点（真实 Win32 实现）。
pub fn resolve_inject_target(root: HWND) -> InjectTarget {
    let cands = enumerate_children(root);
    match pick_inject_target(&cands) {
        Some(idx) => {
            let c = &cands[idx];
            // 泄漏为 &'static str：靶点类名要进 Capability（可能被缓存跨线程使用），
            // 而类名种类极少（几十种），泄漏开销可忽略；换来 Capability 可 Copy。
            let class: &'static str = Box::leak(c.class.clone().into_boxed_str());
            InjectTarget::Child {
                hwnd: HWND(c.hwnd as *mut core::ffi::c_void),
                class,
                area: c.area,
            }
        }
        None => InjectTarget::Root { hwnd: root },
    }
}

// ───────────────────────────── 能力矩阵 ─────────────────────────────

/// 9 项能力矩阵（含扩展诊断字段）。
///
/// 为什么不是 `Copy`：含 `String` 字段（通道名/框架指纹/exe 路径）。
/// 缓存命中时需要 `clone()` 一份出来（缓存里的那份要保持不变），这是刻意选择 ——
/// 把 String 换成 `&'static str` 会迫使每一次探测都 `Box::leak`，长期运行必然泄漏。
#[derive(Clone, Debug)]
pub struct Capability {
    /// 目标是否是标准 Win32 窗口（有有效 HWND + 有类名 + pid 可反查）
    pub is_standard_hwnd: bool,
    /// 目标进程与本进程的**完整性级别**是否匹配（UIPI 能否通过）。
    ///
    /// false 时：目标更高完整性 → 所有注入（连 `PostMessage` 都算）会被 UIPI 静默丢弃。
    pub integrity_match: bool,
    /// UIA 是否有树（**与 Name 是否可用是两个独立字段**）
    pub uia_available: bool,
    /// UIA 的 Name 是否可用于定位控件（自绘框架常为 false，P0-B 实测 mygo = false）
    pub uia_names_usable: bool,
    /// 抓图通道标识（当前唯一可信：`"print_window_full_content"`）
    pub capture_channel: String,
    /// 鼠标注入靶点
    pub inject_target: InjectTarget,
    /// 目标是否疑似用 `GetCursorPos` 做防伪（启发式）
    pub cursor_pos_guarded: bool,
    /// 是否有可用 CDP 调试端口
    pub cdp_available: bool,
    /// 键盘通道分级
    pub keyboard_channel: KeyboardChannel,
    /// 框架指纹（`chromium` / `winui` / `qt` / `unknown` ...）
    pub framework_hint: String,
    /// 注入回执率（0.0~1.0，由真实注入结果累计；无样本时为 0.0）
    pub inject_echo_rate: f64,
    // ── 以下是诊断扩展字段（不影响 9 项语义，但排障必需） ──
    /// 回执率样本数（=0 表示 `inject_echo_rate` 无意义，不可据其下结论）
    pub inject_echo_samples: u32,
    /// UIA descendant 总数
    pub uia_descendant_count: usize,
    /// UIA 采样中拿到非空 Name 的元素数
    pub uia_named_count: usize,
    /// 目标进程可执行文件路径（尽力获取）
    pub exe_path: Option<String>,
    /// 根窗口类名
    pub window_class: String,
    /// 目标 pid
    pub pid: u32,
}

// SAFETY: `Capability` 内含 `HWND`（裸指针），因而非自动 Send。
// 这里手动 impl 的理由：HWND 只是一个**不透明句柄值**，本域对它做的所有操作
// （`PostMessage` / `EnumChildWindows` / `GetClientRect` / `PrintWindow`）都是
// **线程无关**的（见 hidden_desktop 模块文档的线程/桌面约束）；Window 句柄的线程
// 归属只影响「创建/销毁窗口的线程」，不影响跨线程投递消息与查询。
// 因此把 Capability 放进全局缓存并被其它线程读取是安全的。
// 注意：使用前仍必须用 `IsWindow` 校验（句柄可能已被销毁 → 得到失效句柄）。
unsafe impl Send for Capability {}

impl Capability {
    /// 序列化为工具面返回的 `capability` 区块（字段名一改即破坏性变更）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "is_standard_hwnd": self.is_standard_hwnd,
            "integrity_match": self.integrity_match,
            "uia_available": self.uia_available,
            "uia_names_usable": self.uia_names_usable,
            "capture_channel": self.capture_channel,
            "inject_target": {
                "kind": self.inject_target.channel_label(),
                "hwnd": self.inject_target.hwnd().0 as usize,
                "class": self.inject_target.class(),
                "area": self.inject_target.area(),
            },
            "cursor_pos_guarded": self.cursor_pos_guarded,
            "cdp_available": self.cdp_available,
            "keyboard_channel": self.keyboard_channel.as_str(),
            "framework_hint": self.framework_hint,
            "inject_echo_rate": self.inject_echo_rate,
            "inject_echo_samples": self.inject_echo_samples,
            "uia_descendant_count": self.uia_descendant_count,
            "uia_named_count": self.uia_named_count,
            "exe_path": self.exe_path,
            "window_class": self.window_class,
            "pid": self.pid,
        })
    }

    /// 是否可以做鼠标注入（三重门禁：窗口有效 + 权限匹配 + 有靶点）
    pub fn can_inject_mouse(&self) -> bool {
        self.is_standard_hwnd && self.integrity_match
    }

    /// 是否可以做文本输入（**唯一通路是 CDP**，P0-A 已证明原生 6 通道全灭）
    pub fn can_type_text(&self) -> bool {
        self.cdp_available && self.keyboard_channel.allows_text_input()
    }
}

// ───────────────────────────── 策略推荐 ─────────────────────────────

/// 策略推荐结果（工具面直接透给 LLM 的决策依据）。
#[derive(Clone, Debug)]
pub struct Strategy {
    /// 抓图通道
    pub capture_channel: String,
    /// 鼠标是否可用
    pub mouse_enabled: bool,
    /// 鼠标通道标识（`"post_message_client"`）
    pub mouse_channel: &'static str,
    /// 键盘通道
    pub keyboard_channel: KeyboardChannel,
    /// 是否允许开放「文本输入」UI
    pub can_type_text: bool,
    /// 注入靶点（必须原样传给 `inject::click`）
    pub inject_target: InjectTarget,
    /// 是否只能靠截图坐标定位（UIA Name 不可用）
    pub coordinate_only: bool,
    /// 必须告知用户/LLM 的硬约束（**不是警告，是事实陈述**）
    pub warnings: Vec<String>,
}

/// 根据能力矩阵推荐策略（纯逻辑，可单测）。
pub fn recommend_strategy(cap: &Capability) -> Strategy {
    let mut warnings: Vec<String> = Vec::new();

    if !cap.is_standard_hwnd {
        warnings.push("目标不是可枚举的标准 Win32 窗口：鼠标与抓图都不可用".to_string());
    }
    if cap.is_standard_hwnd && !cap.integrity_match {
        warnings.push(
            "目标进程完整性级别高于本进程 → UIPI 会静默丢弃所有注入（含 PostMessage），\
             必须提升本进程权限后才能自动化"
                .to_string(),
        );
    }
    if cap.inject_target.is_root() {
        warnings.push(
            "未找到可用子窗口，注入靶点回退到根窗口 —— P0-B 实测打根窗口 diff=0.00%，\
             注入大概率无效；建议改用 UIA 直接 Invoke 或放弃该点位"
                .to_string(),
        );
    }
    if !cap.uia_available {
        warnings.push("目标无 UIA 树：无法按控件名称定位，只能按截图坐标点击".to_string());
    } else if !cap.uia_names_usable {
        warnings.push(
            "UIA 有树但 Name 全为空（自绘框架典型，P0-B 实测 mygo）：\
             不能用名称定位，仍需按坐标点击"
                .to_string(),
        );
    }
    if cap.cursor_pos_guarded {
        warnings.push(
            "目标疑似用 GetCursorPos 做输入防伪：PostMessage 注入会被框架丢弃 → \
             观察到的现象与你操作无关，请改用其它通道"
                .to_string(),
        );
    }
    match cap.keyboard_channel {
        KeyboardChannel::Cdp => {}
        KeyboardChannel::Unsupported | KeyboardChannel::Unknown => {
            if !cap.cdp_available {
                warnings.push(
                    "无 CDP 通道 → 不支持键盘与文本输入（原生通道对 Chromium 全灭，\
                     非 Chromium 应用无 CDP）。这不是临时故障，重试无效"
                        .to_string(),
                );
            }
        }
    }

    Strategy {
        capture_channel: cap.capture_channel.clone(),
        mouse_enabled: cap.can_inject_mouse(),
        mouse_channel: "post_message_client",
        keyboard_channel: cap.keyboard_channel,
        can_type_text: cap.can_type_text(),
        inject_target: cap.inject_target,
        coordinate_only: !(cap.uia_available && cap.uia_names_usable),
        warnings,
    }
}

// ───────────────────────────── 探测选项与缓存 ─────────────────────────────

/// 探测选项。
#[derive(Clone, Debug, Default)]
pub struct ProbeOpts {
    /// 启动策略已分配的 DevTools 端口。
    ///
    /// ⚠️ **必须在启动时就确定**：`--remote-debugging-port` 事后无法挂载。
    /// 因此本层不接受「探测命令行猜端口」这种不确定性做法（见 `cdp_available` 注释）。
    pub cdp_port: Option<u16>,
    /// 跳过缓存（注入回执率变化后需要重算时用）
    pub skip_cache: bool,
}

/// 缓存键：`(exe 路径小写, exe mtime 秒, 根窗口类名)`。
///
/// 为什么带 mtime：同一个 exe 路径被升级/重装后框架可能变化（Electron 版本升级会换渲染结构），
/// 只按路径缓存会返回过期能力矩阵。
type CacheKey = (String, u64, String);

fn cache() -> &'static Mutex<HashMap<CacheKey, Capability>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Capability>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 清空能力缓存（测试与「应用升级后强制重探」用）。
pub fn clear_cache() {
    cache().lock().clear();
}

// ───────────────────────────── 回执率统计 ─────────────────────────────

fn echo_stats() -> &'static Mutex<HashMap<usize, (u32, u32)>> {
    static STATS: OnceLock<Mutex<HashMap<usize, (u32, u32)>>> = OnceLock::new();
    STATS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 记录一次注入结果（`effective` = 像素回执是否真的变了）。
///
/// 为什么按 hwnd 分别统计：不同窗口可能是完全不同的框架（同一进程里也可能有
/// 自绘面板 + Web 视图混合），混在一起会把「某些点位天然无控件」误算成防伪。
pub fn record_inject_outcome(hwnd: HWND, effective: bool) {
    let mut m = echo_stats().lock();
    let e = m.entry(hwnd.0 as usize).or_insert((0, 0));
    e.1 += 1;
    if effective {
        e.0 += 1;
    }
}

/// 读某窗口的 `(回执率, 样本数)`
pub fn inject_echo_of(hwnd: HWND) -> (f64, u32) {
    let m = echo_stats().lock();
    match m.get(&(hwnd.0 as usize)) {
        Some((ok, total)) if *total > 0 => (*ok as f64 / *total as f64, *total),
        _ => (0.0, 0),
    }
}

/// 由回执统计推断「是否疑似光标防伪」（纯逻辑，可单测）。
///
/// 判定：样本数达门槛 **且** 回执率极低。两个条件缺一不可 ——
/// 只看回执率会把「运气不好连续点空白」误判成框架防伪，进而误导上层换通道。
pub fn infer_cursor_guarded(echo_rate: f64, samples: u32) -> bool {
    samples >= CURSOR_GUARD_MIN_SAMPLES && echo_rate < CURSOR_GUARD_MAX_ECHO_RATE
}

// ───────────────────────────── 完整性级别（UIPI） ─────────────────────────────

/// 承载 `TOKEN_MANDATORY_LABEL` + 内联 SID 的缓冲区。
///
/// 为什么用栈上固定缓冲而不是两次 `GetTokenInformation` + `LocalFree`：
/// 完整性 SID 的最大长度是固定的（`SECURITY_MAX_SID_SIZE` = 68 字节），
/// `TOKEN_MANDATORY_LABEL` 只有 16 字节，256 字节足够且免去分配/释放与失败分支。
#[repr(C, align(8))]
struct TokenInfoBuf([u8; 256]);

/// 取某进程的完整性级别 RID（`SECURITY_MANDATORY_*_RID`：Medium=8192、High=12288…）。
///
/// 返回 `None` 表示**无法判定**（如目标受保护进程），此时调用方必须按
/// `integrity_match = true`（乐观）处理并在诊断里留痕 —— 因为把「查不到」
/// 当成「不匹配」会让完全正常的场景被拒绝执行，是更糟的失败模式。
fn process_integrity_rid(pid: u32) -> Option<u32> {
    // SAFETY: 全部为只读查询；句柄在函数内成对关闭，无泄漏。
    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = windows::Win32::Foundation::HANDLE::default();
        let token_res = OpenProcessToken(proc, TOKEN_QUERY, &mut token);
        if token_res.is_err() {
            let _ = CloseHandle(proc);
            return None;
        }

        let mut buf = TokenInfoBuf([0u8; 256]);
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.0.as_mut_ptr() as *mut core::ffi::c_void),
            buf.0.len() as u32,
            &mut ret_len,
        )
        .is_ok();

        let _ = CloseHandle(token);
        let _ = CloseHandle(proc);
        if !ok {
            return None;
        }

        // SAFETY: buf 已被 GetTokenInformation 填入一个 TOKEN_MANDATORY_LABEL，
        // 其 Label.Sid 指向 buf 内部的 SID 数据（系统按 GetTokenInformation 约定内联）。
        // 注：外层已有 unsafe 块，内层不再重复包裹（避免 unnecessary_unsafe 警告）。
        let label = &*(buf.0.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        if sid.is_invalid() {
            return None;
        }
        // SAFETY: sid 是有效 SID 指针（来自上一步校验）。
        let cnt_ptr = GetSidSubAuthorityCount(sid);
        if cnt_ptr.is_null() {
            return None;
        }
        // SAFETY: 指向 SID 内部的 count 字节。
        let cnt = *cnt_ptr as u32;
        if cnt == 0 {
            return None;
        }
        // SAFETY: 完整性 RID 是最后一个 sub-authority。
        let rid_ptr = GetSidSubAuthority(sid, cnt - 1);
        if rid_ptr.is_null() {
            return None;
        }
        // SAFETY: 指向 SID 内部的 u32 sub-authority。
        Some(*rid_ptr)
    }
}

// ───────────────────────────── UIA 扫描 ─────────────────────────────

/// UIA 扫描结果（纯数据，可跨线程返回）。
#[derive(Clone, Debug, Default)]
pub struct UiaSnapshot {
    pub descendant_count: usize,
    pub named_count: usize,
    pub sampled: usize,
    pub error: Option<String>,
}

/// 由扫描结果判定 `(uia_available, uia_names_usable)`（纯逻辑，可单测）。
pub fn judge_uia(snap: &UiaSnapshot) -> (bool, bool) {
    if snap.error.is_some() && snap.descendant_count == 0 {
        return (false, false);
    }
    let available = snap.descendant_count > 0;
    let usable = available
        && snap.named_count >= UIA_NAMES_MIN_COUNT
        && snap.sampled > 0
        && (snap.named_count as f64 / snap.sampled as f64) >= UIA_NAMES_MIN_RATIO;
    (available, usable)
}

/// 在**专用线程**里做 UIA 扫描。
///
/// 为什么必须独立线程：`CoInitializeEx` 是**线程级**状态，在 tokio 工作线程上初始化
/// COM 会污染整个 runtime（并可能因该线程已是 STA 而返回 `RPC_E_CHANGED_MODE`）。
/// 独立线程 + `COINIT_MULTITHREADED`（MTA）+ 结束即 `CoUninitialize` 是唯一干净的做法。
/// 同时 `IUIAutomation*` 非 Send，所有 COM 对象都留在该线程内，只把纯数据带出来。
fn scan_uia(hwnd: HWND) -> UiaSnapshot {
    let raw = hwnd.0 as usize;
    let handle = std::thread::Builder::new()
        .name("desktop-uia".to_string())
        .spawn(move || {
            let h = HWND(raw as *mut core::ffi::c_void);
            // SAFETY: 本线程独占初始化/反初始化 COM，所有 COM 对象不逃出闭包。
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                // RPC_E_CHANGED_MODE（本线程已被别处初始化为 STA）时仍可继续尝试；
                // 只有彻底初始化失败才放弃。
                let initialized = hr.is_ok();
                let out = scan_uia_inner(h);
                if initialized {
                    CoUninitialize();
                }
                out
            }
        });

    match handle {
        Ok(h) => match h.join() {
            Ok(s) => s,
            Err(_) => UiaSnapshot {
                error: Some("UIA 扫描线程 panic".to_string()),
                ..Default::default()
            },
        },
        Err(e) => UiaSnapshot {
            error: Some(format!("启动 UIA 线程失败: {e}")),
            ..Default::default()
        },
    }
}

/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用。
unsafe fn scan_uia_inner(hwnd: HWND) -> UiaSnapshot {
    // SAFETY: 调用方保证本线程已初始化 COM（MTA）。
    let auto: IUIAutomation = match unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    } {
        Ok(a) => a,
        Err(e) => {
            return UiaSnapshot {
                error: Some(format!("CoCreateInstance(CUIAutomation) 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: hwnd 由调用方给出；失效时返回 Err。
    let root = match unsafe { auto.ElementFromHandle(hwnd) } {
        Ok(el) => el,
        Err(e) => {
            return UiaSnapshot {
                error: Some(format!("ElementFromHandle 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: COM 方法调用，无裸指针。
    let cond = match unsafe { auto.CreateTrueCondition() } {
        Ok(c) => c,
        Err(e) => {
            return UiaSnapshot {
                error: Some(format!("CreateTrueCondition 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: 只读查询子树。
    let arr = match unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
        Ok(a) => a,
        Err(e) => {
            return UiaSnapshot {
                error: Some(format!("FindAll(Descendants) 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: 只读长度。
    let total = match unsafe { arr.Length() } {
        Ok(n) => n.max(0) as usize,
        Err(e) => {
            return UiaSnapshot {
                error: Some(format!("IUIAutomationElementArray::Length 失败: {e}")),
                ..Default::default()
            }
        }
    };

    let sampled = total.min(UIA_SAMPLE_LIMIT);
    let mut named = 0usize;
    for i in 0..sampled {
        // SAFETY: 索引在 [0, total) 内。
        let Ok(el) = (unsafe { arr.GetElement(i as i32) }) else {
            continue;
        };
        // SAFETY: CurrentName 只读属性；失败（如属性不支持）按「无名」计。
        if let Ok(name) = unsafe { el.CurrentName() } {
            if !name.to_string().trim().is_empty() {
                named += 1;
            }
        }
    }

    UiaSnapshot {
        descendant_count: total,
        named_count: named,
        sampled,
        error: None,
    }
}

// ───────────────────────── UIA 元素枚举（元素锚点点击的地基） ─────────────────────────

/// 单次枚举的元素上限。
///
/// 为什么 400：与 [`UIA_SAMPLE_LIMIT`] 一致。UIA 每次属性读取都是**跨进程 COM 调用**，
/// 400 个元素 × 10 项属性已是数百毫秒级；再多会把工具调用拖到模型超时。
pub const UIA_ELEMENT_LIMIT: usize = 400;

/// `desktop_snapshot` 默认返回的元素条数（模型可按需调大，上限 [`UIA_ELEMENT_LIMIT`]）。
///
/// 为什么默认只给 80：元素列表是 token 大户（每条 ~15 字段）。80 条通常已覆盖
/// 一屏内的主要可点控件，而 token 消耗只有全量的 1/5。
pub const UIA_DEFAULT_MAX_ELEMENTS: usize = 80;

/// 标题栏条带高度（帧内 y < 该值视为「位于标题栏条带」，**仅用于打标记**）。
///
/// ## 语义已修正（2026-12-18）：不再按条带一刀切
/// 旧规则：条带内元素**整条默认剔除**。事故依据是首轮实测点中了 **最小化/最大化/关闭**
/// 导致目标窗口 100% 黑屏（面积归零）——这是真事故，caption 防护必须保留。
///
/// 但整条剔除**误伤了自绘标题栏应用**：`mygo_chat_agent.exe`（窗口类 `MyGoWindow`，
/// 没有原生 caption）把功能按钮画在同一个 y 条带里 —— 设置齿轮 (1148,45)、
/// 定时任务时钟 (1075,45)、token 用量环 (1088,45)。整条剔除后 `desktop_snapshot`
/// 返回的 120 条元素里 **帧内 y<60 的一条都没有**，模型拿不到 label 只能目测坐标：
/// 会话 `cb6fcc1d` 的 label 使用率从 9:1 崩塌到 1:26（**3.7%**），模型自述
/// 「多次点击都因为图标间距过近而命中了同一个按钮」。
///
/// 新规则：条带内元素**默认保留**（并置 `in_title_bar = true` 供模型与调用方辨识），
/// 只有经 [`is_caption_button`] 判定为**真正的 caption 按钮**的元素才剔除；
/// 调用方显式传 `include_title_bar: true` 时连 caption 按钮也返回（排障用）。
pub const UIA_TITLE_BAR_BAND_PX: i32 = 60;

/// caption 按钮「贴近窗口右边缘」的容差（帧内坐标，像素）。
///
/// 为什么要它：`name` 白名单（「关闭」等）单独用会误杀 —— 对话框左下角也常有叫
/// 「关闭」的按钮。真正的 caption 按钮一定叠在窗口**右上角**，因此 name 判定必须
/// 叠加「`frame_bounds.right >= root_rect.right - 本容差`」这条位置约束。
/// 200px 足够容纳 caption 按钮组（最小化/最大化/关闭合计约 138px）+ 高 DPI 缩放余量。
pub const UIA_CAPTION_NAME_RIGHT_MARGIN_PX: i32 = 200;

/// UIA 元素快照的最大可引用年龄。
///
/// 为什么 30 秒：`desktop_snapshot` → 模型推理 → `desktop_batch(click label=...)`
/// 的典型间隔是数秒到十几秒；超过 30 秒后界面被用户或程序改变的概率显著上升，
/// 此时旧 rect 已不可信。宁可要求重新快照，也不要用过期坐标盲点
/// （历史上盲点的代价是点到关闭按钮）。
pub const UIA_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(30);

/// 快照「温和提醒」阈值：超过该年龄就不再沉默，但仍然允许点击。
///
/// 为什么是 TTL 的一半（15s）：真实会话 `0e7c27ad` 里 `snapshot_age_ms=23536` 的点击
/// 已经打偏，但**没有触发任何告警**（23.5s < 30s 硬 TTL），模型因此缺少「这次可能不可靠」
/// 的信号。取一半 TTL 既保留 30s 的硬门禁（真过期照旧拒绝），又在「已经有点旧」时
/// 给出温和提示，让模型有机会先重新 snapshot 再点。
pub const UIA_SNAPSHOT_SOFT_AGE: Duration = Duration::from_secs(15);

/// UIA 节点数低于该值时，必须提示「可能 a11y 未启用」而不是「没有控件」。
///
/// 实测：不带 `--force-renderer-accessibility` 时 Chromium 恰好只有 14 个外壳节点；
/// 带 flag 后 390~430 个。阈值取 30（留出 2 倍余量）既能识别异常，又不会把
/// 真正简单的对话框（十几个控件的原生程序）误报成故障。
pub const UIA_LOW_NODE_WARN_THRESHOLD: usize = 30;

/// 计算 depth 时允许的父链查询总次数预算。
///
/// 为什么要预算：`GetParentElement` 是跨进程 COM 调用，最坏情况每个元素都要爬满深度。
/// 超预算的元素 depth 记 0（并在结果里如实体现），绝不为了一个展示字段把调用拖死。
const UIA_DEPTH_CALL_BUDGET: u32 = 3000;

/// 帧内/屏幕坐标矩形（像素，i32）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI32 {
    pub fn from_win32(r: &RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    pub fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    /// 是否为空矩形（Win32 `IsRectEmpty` 语义：任一边为 0 即空）。
    ///
    /// ## 为什么必须单独判定（实测依据）
    /// 400+ 节点里有 **20 个**元素的 rect 是全 0。它们的中心点算出来恰好是 (0,0)，
    /// 会被当成「屏幕左上角」的合法坐标而去点 —— 表现为「点了没反应」或点到别的窗口。
    /// 因此空矩形必须在枚举阶段就丢弃，不能留给下游「凑合算个中心点」。
    pub fn is_empty(&self) -> bool {
        self.left == self.right || self.top == self.bottom
    }

    pub fn center(&self) -> PointI32 {
        PointI32 {
            x: self.left.saturating_add(self.width() / 2),
            y: self.top.saturating_add(self.height() / 2),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "left": self.left,
            "top": self.top,
            "right": self.right,
            "bottom": self.bottom,
            "width": self.width(),
            "height": self.height(),
        })
    }
}

/// 像素点（帧内坐标）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointI32 {
    pub x: i32,
    pub y: i32,
}

/// UIA 元素（元素锚点点击的唯一事实来源）。
///
/// 字段语义见各字段注释；JSON 字段名与 [`UiaElement::to_json`] 一致（snake_case，
/// 与 `capability` 区块的既有风格保持统一）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiaElement {
    /// 快照内稳定 ID（1..N，由 [`finalize_uia_elements`] 分配）。
    /// 0 表示「尚未分配」（仅出现在扫描阶段，绝不外泄）。
    pub label: u32,
    /// 可访问性名称（可能为空 —— 见 [`UiaElement::name_is_usable`]）
    pub name: String,
    /// 原始控件类型（如 `"ControlType.TabItem"`）
    pub control_type: String,
    /// 归一化语义角色（`button` / `tab` / `edit` / `menuitem` / `text` / `pane` / ...）
    pub role: String,
    /// AutomationId（**比 name 更抗本地化**，优先用它做断言）
    pub automation_id: String,
    /// 窗口类名
    pub class_name: String,
    /// 屏幕坐标（UIA 原样返回；与 `GetWindowRect` 同一坐标系，实测逐值相同）
    pub bounds: RectI32,
    /// 帧内坐标（原点 = 根窗 `GetWindowRect` 左上角，与截图坐标系一致）
    pub frame_bounds: RectI32,
    /// 帧内中心点（**可直接点**：喂给 `desktop_batch` 的 x/y 即为此值）
    pub center: PointI32,
    /// 是否 enabled
    pub enabled: bool,
    /// 是否在屏幕外（跨屏/滚动列表会出现：**标记但保留**，其坐标不可信）
    pub offscreen: bool,
    /// 是否支持 `InvokePattern`（可被 UIA 直接调用，无需鼠标坐标）
    pub is_invokable: bool,
    /// 是否可获得键盘焦点
    pub is_keyboard_focusable: bool,
    /// 树深度（根的子节点为 1；超预算或取不到时为 0）
    pub depth: u32,
    /// 是否位于标题栏条带（帧内 y < [`UIA_TITLE_BAR_BAND_PX`]）
    pub in_title_bar: bool,
    /// 是否被选中（`SelectionItemPattern::IsSelected`）
    ///
    /// `None` = 该控件不支持 `SelectionItemPattern`（**不是「未选中」**）。
    /// 三态区分很重要：若用 `bool`，`false` 会混淆「未选中」与「不支持」。
    ///
    /// ## 为什么必须采集（实测依据，会话 f965d107）
    /// 三档策略按钮（每次询问 / 允许 / 禁止，`role=radio`）返回的字段**完全一样**，
    /// 模型无法判断哪个是当前选中项，只能反复 `recognize_image` 去看高亮：
    /// 截图调用从 3 次暴增到 30 次，其中 11 次（37%）都在问「哪个高亮/选中」。
    /// 这是**字段缺失**（能力缺口），不是 UIA 退化。
    pub is_selected: Option<bool>,
    /// 切换状态（`TogglePattern::ToggleState`）：`"On"` / `"Off"` / `"Indeterminate"`
    ///
    /// `None` = 该控件不支持 `TogglePattern`（与 `is_selected` 同理，三态不可压成 bool）。
    /// 复选框/开关类控件常只有 TogglePattern 而没有 SelectionItemPattern，两者互补。
    pub toggle_state: Option<String>,
}

impl UiaElement {
    /// name 是否可用于定位。
    ///
    /// ## 为什么要判「可用」而不只是「非空」（实测依据）
    /// 430 个节点里仅 189 个有 name；而大量 `"?"` 是**图标字形噪声**（字体渲染出的
    /// 私有区字符），既不能显示也不能匹配。只看非空会把噪声当控件名。
    pub fn name_is_usable(&self) -> bool {
        let n = self.name.trim();
        if n.is_empty() || n == "?" {
            return false;
        }
        // 全是问号/替换字符（图标字形噪声）
        !n.chars().all(|c| c == '?' || c == '\u{FFFD}')
    }

    /// 完整序列化（**排查用**，也是 `desktop-panel` 前端画高亮框的数据来源）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "label": self.label,
            "name": self.name,
            "control_type": self.control_type,
            "role": self.role,
            "automation_id": self.automation_id,
            "class_name": self.class_name,
            "bounds": self.bounds.to_json(),
            "frame_bounds": self.frame_bounds.to_json(),
            "center": { "x": self.center.x, "y": self.center.y },
            "enabled": self.enabled,
            "offscreen": self.offscreen,
            "is_invokable": self.is_invokable,
            "is_keyboard_focusable": self.is_keyboard_focusable,
            "depth": self.depth,
            "in_title_bar": self.in_title_bar,
            // full 模式：三态字段总是出现，`None` → null（排查时要能区分「不支持」与「取值缺失」）
            "is_selected": self.is_selected,
            "toggle_state": self.toggle_state,
        })
    }

    /// **精简序列化**（默认输出模式）：只留「模型选目标 + 用 label 点击」真正要读的字段。
    ///
    /// ## 为什么需要它（实测依据，会话 0e7c27ad）
    /// 真实会话里 `desktop_snapshot` 单次返回 **40,773 字符**（90 条元素 + 163 descendants），
    /// 折算下来**单元素 453~561 字符**。而其中大量空间是「模型从不读、也无法据此做决策」的内容：
    ///
    /// 1. `bounds` + `frame_bounds` 各 6 个数字（`right/bottom/width/height` 全部可由
    ///    `left/top` 推导），两者合计 12 个数字——**而模型真正要的只是 `center`**（可直接喂 click）；
    /// 2. `automation_id` / `class_name` 在 VS Code / Electron 目标上**绝大多数是空字符串**
    ///    （实测大量 `""`），纯噪点；
    /// 3. `control_type` 带 `ControlType.` 前缀（`"ControlType.TabItem"`），与 `role`
    ///    （`"tab"`）语义重叠，模型只需要后者；
    /// 4. `offscreen` / `is_invokable` / `in_title_bar` / `is_keyboard_focusable` 这些布尔
    ///    在绝大多数元素上是默认值，固定输出等于给 90 条元素各写 4 个 `false`。
    ///
    /// ## 保留什么（不可删，删了模型就不能干活）
    /// - `label`：click(label) 的唯一入口；
    /// - `name`：模型靠它选目标；
    /// - `role`：语义角色（比 `control_type` 更贴近「这能不能点」）；
    /// - `center`：帧内中心点，可直接给 `desktop_batch` 的 click(x,y)；
    /// - `enabled`：禁用元素不该点，必须始终可见。
    ///
    /// ## 条件输出（非常规才出现，避免给 90 条元素刷同样的默认值）
    /// - `offscreen: true`：坐标不可信，必须提醒；
    /// - `is_invokable: true`：该元素支持 UIA Invoke，是可用 Pattern 的信号；
    /// - `in_title_bar: true`：命中标题栏条带有最小化/关闭风险；
    /// - `automation_id` / `class_name`：**仅在非空时**输出（非空时它是比 name 更抗本地化的锚点）；
    /// - `control_type`：**仅在 role 为空时**兜底输出。
    ///
    /// ## 选中状态（`is_selected` / `toggle_state`）的紧凑策略
    /// 依据会话 f965d107：三档策略按钮（`role=radio`）字段完全一样，模型被迫 30 次截图
    /// 去问「哪个高亮」。因此：
    /// - `is_selected: Some(true)` → **总是**输出（选中项是决策关键，不可省）；
    /// - `is_selected: Some(false)` → **仅对** [`role_reports_unselected`] 的四类 role
    ///   （radio / tab / menuitem / checkbox）输出：互斥选择组里「未选中」是必要信息，
    ///   其余 role 的 `false` 是纯噪声；
    /// - `is_selected: None` → 键完全不出现（该控件不支持 SelectionItemPattern）；
    /// - `toggle_state: Some(s)` → 总是输出（On/Off/Indeterminate 都是有效状态）；
    /// - `toggle_state: None` → 键完全不出现。
    ///
    /// ⚠️ 「字段缺失 = 不支持选中」这条语义必须在返回体里讲清楚（见 `api.rs` 的
    /// `selection_note`），否则模型会把「缺字段」误读成「未选中」。
    ///
    /// ## 关键：精简只影响 JSON 输出，不影响缓存
    /// `click(label)` 走的是 [`UiaSnapshotCache`] 里的 `UiaElement` **结构体**
    /// （见 `UiaSnapshotCache::find`），从不解析 JSON。因此本方法不改变任何点击行为。
    pub fn to_json_compact(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("label".to_string(), serde_json::json!(self.label));
        m.insert("name".to_string(), serde_json::json!(self.name));
        // role 空时用 control_type 兜底：宁可多一个字段，也不能让模型看到「无类型的元素」
        if self.role.is_empty() {
            m.insert(
                "control_type".to_string(),
                serde_json::json!(self.control_type),
            );
        } else {
            m.insert("role".to_string(), serde_json::json!(self.role));
        }
        m.insert(
            "center".to_string(),
            serde_json::json!({ "x": self.center.x, "y": self.center.y }),
        );
        m.insert("enabled".to_string(), serde_json::json!(self.enabled));

        // 非空才给：空字符串是纯噪点（实测 VS Code 元素大多为空）
        if !self.automation_id.trim().is_empty() {
            m.insert(
                "automation_id".to_string(),
                serde_json::json!(self.automation_id),
            );
        }
        if !self.class_name.trim().is_empty() {
            m.insert("class_name".to_string(), serde_json::json!(self.class_name));
        }
        // 只输出「为 true」的异常态，false 一律省略（省掉 90 条 × 3 个布尔）
        if self.offscreen {
            m.insert("offscreen".to_string(), serde_json::json!(true));
        }
        if self.is_invokable {
            m.insert("is_invokable".to_string(), serde_json::json!(true));
        }
        if self.in_title_bar {
            m.insert("in_title_bar".to_string(), serde_json::json!(true));
        }
        // ── 选中状态（体积敏感：None 时零字节）──
        // Some(true) 恒输出；Some(false) 仅对互斥选择组四类 role 输出（见 role_reports_unselected）。
        if let Some(sel) = self.is_selected {
            if sel || role_reports_unselected(&self.role) {
                m.insert("is_selected".to_string(), serde_json::json!(sel));
            }
        }
        if let Some(ts) = &self.toggle_state {
            m.insert("toggle_state".to_string(), serde_json::json!(ts));
        }
        serde_json::Value::Object(m)
    }
}

/// UIA 控件类型 ID → 人类可读名（纯函数，可单测）。
///
/// 覆盖 UIA 规范里 50000..50040 的标准 ControlType；未知 ID 返回 `"Unknown"`。
pub fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Unknown",
    }
}

/// ControlType 名 → 归一化语义角色（纯函数，可单测）。
///
/// 为什么归一化：模型关心的是「这是不是能点的东西」，而不是 UIA 的 40 种细分类。
/// 把 `SplitButton`/`Button` 都归成 `button`，`TabItem`/`Tab` 归成 `tab`，
/// 能让模型一眼判断该用 click 还是别的操作。
pub fn normalize_role(control_type_name: &str) -> &'static str {
    match control_type_name {
        "Button" | "SplitButton" => "button",
        "CheckBox" => "checkbox",
        "RadioButton" => "radio",
        "ComboBox" => "combobox",
        "Edit" | "Document" => "edit",
        "Hyperlink" => "link",
        "Image" => "image",
        "List" | "DataGrid" | "Table" | "Tree" => "list",
        "ListItem" | "DataItem" | "TreeItem" => "listitem",
        "Menu" | "MenuBar" | "MenuItem" | "AppBar" => "menuitem",
        "Tab" | "TabItem" => "tab",
        "Text" => "text",
        "ToolBar" => "toolbar",
        "ToolTip" => "tooltip",
        "ProgressBar" | "Slider" | "Spinner" | "ScrollBar" | "Thumb" => "range",
        "StatusBar" => "status",
        "Group" | "Pane" | "Window" | "Custom" | "Header" | "HeaderItem"
        | "SemanticZoom" | "Separator" => "pane",
        "TitleBar" => "titlebar",
        _ => "unknown",
    }
}

/// UIA `ToggleState` → 字符串（`"On"` / `"Off"` / `"Indeterminate"`）。
///
/// 为什么不用 bool：「不确定态」是真实存在的第三态（三态复选框、加载中的开关），
/// 压成 bool 会把它错报成「关」。未知值兜底 `"Indeterminate"` —— 宁可说「不确定」，
/// 也不能凭空断言「开」或「关」。
pub fn toggle_state_name(state: ToggleState) -> String {
    // ⚠️ 不能用 `match state { ToggleState_On => ... }`：这些是 `const`（不是 enum 变体），
    // 放进 match 会被编译器当成**绑定模式**，永远命中第一条（并触发 non_upper_case_globals 警告）。
    if state == ToggleState_On {
        "On".to_string()
    } else if state == ToggleState_Off {
        "Off".to_string()
    } else {
        // Indeterminate 与任何非标准值（provider 越界）都按「不确定」处理，绝不猜。
        "Indeterminate".to_string()
    }
}

/// 该 role 是否属于「**未选中也要显式给 false**」的四类（compact 模式）。
///
/// ## 为什么这四类必须例外（实测依据，会话 f965d107）
/// 三档策略按钮 `role=radio`：若「未选中 → 省略字段」，模型看到的还是三条完全一样的
/// 记录（选中项有 `is_selected: true`，其余两条什么都没有），它只会更困惑 ——
/// 因为「缺字段」在别处语义是「不支持选中」。radio/tab/menuitem/checkbox 是
/// **互斥选择组**的语义，组内成员天然全部支持选中，`false` 是有效且必要的信息。
///
/// 其余 role（`text` / `pane` / `edit` …）绝大多数不支持选中，`Some(false)` 只会是
/// 体积噪声与噪声源，故省略。
pub fn role_reports_unselected(role: &str) -> bool {
    matches!(role, "radio" | "tab" | "menuitem" | "checkbox")
}

/// 元素是否满足「可进入快照」的基本条件（纯函数，可单测）。
///
/// 三条硬过滤（每条都有实测依据）：
/// 1. **空矩形必须丢弃** —— 430 节点里 20 个空矩形，其 (0,0) 会被误当屏幕左上角；
/// 2. **零/负尺寸必须丢弃** —— 与 1 同源，但某些 provider 会返回 left<right 而 top==bottom；
/// 3. **caption 按钮默认丢弃** —— 实测该区域的最小化/最大化/关闭被误点导致目标窗口
///    100% 黑屏。注意第 3 条判定的是**元素身份**（见 [`is_caption_button`]），
///    **不再是「y < 条带高度」一刀切**：自绘标题栏应用的工具栏按钮与 caption 按钮
///    共享同一条带，整条剔除会导致模型完全拿不到顶栏功能按钮的 label。
///
/// 注意 `offscreen` **不参与**过滤：跨屏与滚动列表里的元素本就 offscreen，
/// 丢掉它们会让模型看不到「列表里还有哪些项」。正确做法是保留并打标记。
pub fn should_keep_uia_element(rect: &RectI32, is_caption: bool, include_title_bar: bool) -> bool {
    if rect.is_empty() {
        return false;
    }
    if rect.width() <= 0 || rect.height() <= 0 {
        return false;
    }
    if is_caption && !include_title_bar {
        return false;
    }
    true
}

/// 判定元素是否为窗口 **caption 按钮**（最小化 / 最大化 / 还原 / 关闭 / 系统菜单）。
///
/// ## 为什么不能按「y < 60 整条剔除」（2026-12-18 实测修正）
/// `mygo_chat_agent.exe`（窗口类 `MyGoWindow`，**无原生 caption**）把设置齿轮、定时任务、
/// token 用量环全部画在 y=45。旧规则整条剔除后 `desktop_snapshot` 帧内 y<60 元素为空集，
/// 模型只能目测坐标，label 使用率从 9:1 崩塌到 **3.7%**（会话 `cb6fcc1d`）。
/// 黑屏事故命中的是**系统 caption 按钮**本身，因此正确做法是**按元素属性判定**：
///
/// - **条件 A（强证据）**：`automation_id` ∈ {Minimize, Maximize, Restore, Close, SystemMenu}
///   —— 系统 caption 按钮的 AutomationId 稳定且跨语言不变，与位置无关即可判定；
/// - **条件 B（弱证据 + 位置约束）**：`name` ∈ {最小化,最大化,还原,关闭,Minimize,Maximize,
///   Restore,Close} **且** 位于窗口右上角（`frame_bounds.right >= root_rect.right - 200`
///   且 `frame_bounds.top < 60`）—— 位置约束用于防误杀：对话框左下角也常有名为「关闭」的按钮。
///
/// `control_type` 必须是 Button（`ControlType.Button` 与 `Button` 两种写法都接受，
/// 因为扫描阶段存的是 `format!("ControlType.{ct_name}")`，单测里可能直接写 `Button`）。
pub fn is_caption_button(el: &UiaElement, root_rect: RectI32) -> bool {
    let ct = el.control_type.trim();
    let is_button =
        ct.eq_ignore_ascii_case("button") || ct.eq_ignore_ascii_case("ControlType.Button");
    if !is_button {
        return false;
    }

    // 条件 A：AutomationId 白名单（最强证据，不看位置）
    let aid = el.automation_id.trim().to_ascii_lowercase();
    if matches!(
        aid.as_str(),
        "minimize" | "maximize" | "restore" | "close" | "systemmenu"
    ) {
        return true;
    }

    // 条件 B：name 白名单 + 右上角位置约束（双条件缺一不可）
    let name = el.name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    let name_hit = matches!(
        name.as_str(),
        "最小化" | "最大化" | "还原" | "关闭" | "minimize" | "maximize" | "restore" | "close"
    );
    if !name_hit {
        return false;
    }
    let near_right_edge =
        el.frame_bounds.right >= caption_right_edge_baseline(root_rect);
    let in_top_band = el.frame_bounds.top < UIA_TITLE_BAR_BAND_PX;
    near_right_edge && in_top_band
}

/// `is_caption_button` 条件 B 的右边缘基准（**坐标量纲归一**）。
///
/// `el.frame_bounds` 是**帧内相对坐标**（扫描阶段按 `bounds - root_rect.left/top` 算出的），
/// 其 `right` 的最大值就是 `root_rect.width()`；而 `root_rect.right` 是**屏幕坐标**右边缘。
/// 逐字照搬「`frame_bounds.right >= root_rect.right - 200`」会在根窗不在屏幕原点时永远为假
/// （典型 `root_rect.left=300` → `root_rect.right-200 = width+100 > width`），
/// 使「name 命中但 automation_id 为空」的 caption 按钮漏判 → 黑屏事故防护被实质削弱。
///
/// 因此基准取 `min(root_rect.right, root_rect.width())`：
/// - 根窗在屏幕原点（`left == 0`）时两者相等 → 与蓝图公式完全一致；
/// - 根窗偏移到屏幕内部时自动落到帧内宽度语义 → 判定仍然有效；
/// - 根窗跨越左侧屏幕外（`left < 0`）时基准更小 → 判定更宽松（更多元素被判 caption），
///   即**偏保守方向**，绝不会削弱防护。
fn caption_right_edge_baseline(root_rect: RectI32) -> i32 {
    root_rect
        .right
        .min(root_rect.width())
        .saturating_sub(UIA_CAPTION_NAME_RIGHT_MARGIN_PX)
}

/// [`finalize_uia_elements`] 的返回体（列表 + 被剔除的 caption 按钮数）。
///
/// 为什么要单独回报计数：过滤规则从「整条剔除」改成「按身份剔除」后，
/// 调用方（模型 / 桌面面板）需要能看出「这次到底压掉了几个 caption 按钮」，
/// 否则无法区分「窗口确实没有 caption 按钮」与「规则把它压掉了」。
#[derive(Clone, Debug, Default)]
pub struct FinalizeOutcome {
    /// 已分配连续 label（1..N）的元素列表
    pub elements: Vec<UiaElement>,
    /// 因 `is_caption_button` 命中且 `include_title_bar == false` 而被丢弃的元素数
    pub excluded_caption_count: usize,
}

/// 把扫描得到的原始元素列表整理成**对外发布的快照**（纯函数，可单测）。
///
/// 职责：
/// 1. 丢掉经 [`is_caption_button`] 判定的 caption 按钮（`include_title_bar == true`
///    时连它们也保留，用于排障）；**条带内其它元素一律保留**并置 `in_title_bar = true`；
/// 2. 按 `max_elements` 截断（上限 [`UIA_ELEMENT_LIMIT`]）；
/// 3. **重新分配 label 1..N**，保证模型看到的 label 是连续、无洞、与本次返回严格对应。
///
/// 为什么 label 在这里分配而不是扫描时：label 是「本次返回列表内的序号」，
/// 若在扫描阶段分配而输出时又过滤掉一批，模型会看到 1,2,5,7... 这种空洞，
/// 既难引用也容易误以为是丢数据。
///
/// `root_rect` 是根窗口矩形（屏幕坐标，也即帧坐标系原点所在窗口的矩形），
/// [`is_caption_button`] 的条件 B 需要它的 `right` 来判断「是否贴右上角」。
pub fn finalize_uia_elements(
    raw: Vec<UiaElement>,
    root_rect: RectI32,
    include_title_bar: bool,
    max_elements: usize,
) -> FinalizeOutcome {
    let limit = max_elements.clamp(1, UIA_ELEMENT_LIMIT);
    let mut out: Vec<UiaElement> = Vec::with_capacity(limit.min(raw.len()));
    let mut excluded_caption_count = 0usize;
    for mut el in raw {
        if out.len() >= limit {
            break;
        }
        let is_caption = is_caption_button(&el, root_rect);
        if !should_keep_uia_element(&el.frame_bounds, is_caption, include_title_bar) {
            if is_caption && !include_title_bar {
                excluded_caption_count += 1;
            }
            continue;
        }
        // 条带标记按帧内 y 重算（不信任扫描阶段的旧值）：
        // 保留的元素若仍在 y < UIA_TITLE_BAR_BAND_PX，必须让模型看到它就在标题栏里。
        el.in_title_bar = el.frame_bounds.top < UIA_TITLE_BAR_BAND_PX;
        el.label = out.len() as u32 + 1;
        out.push(el);
    }
    FinalizeOutcome {
        elements: out,
        excluded_caption_count,
    }
}

/// 一次元素扫描的原始结果（未分配 label）。
#[derive(Clone, Debug, Default)]
pub struct UiaElementScan {
    /// 已通过 rect 级过滤的元素（含标题栏条带的，由 `in_title_bar` 标记区分）
    pub elements: Vec<UiaElement>,
    /// descendant 总数（UIA 报的原始值，未截断）
    pub descendant_count: usize,
    /// 拿到非空 name 的元素数
    pub named_count: usize,
    /// 根窗口矩形（屏幕坐标，= 帧坐标系原点）
    pub root_rect: RectI32,
    /// 扫描错误（None = 成功）；即使有错也可能带回了部分元素
    pub error: Option<String>,
}

/// `desktop_snapshot` 生成的元素快照缓存（供 `click(label)` 引用）。
#[derive(Clone, Debug)]
pub struct UiaSnapshotCache {
    /// 已分配 label 的元素列表（与模型看到的完全一致）
    pub elements: Vec<UiaElement>,
    /// 生成时刻
    pub captured_at: std::time::Instant,
    /// 生成时的根窗口矩形（屏幕坐标）
    pub root_rect: RectI32,
    /// 生成时的根窗口句柄
    pub root_hwnd: usize,
    /// 生成时的注入靶点句柄
    pub inject_target_hwnd: usize,
    /// descendant 总数（用于「a11y 是否启用」的提示）
    pub descendant_count: usize,
    /// 非空 name 元素数
    pub named_count: usize,
    /// 生成时本次会话是否附加了 a11y flag
    pub a11y_forced: bool,
}

impl UiaSnapshotCache {
    /// 校验快照是否仍然可信（stale 检测，**必须在用 label 点之前调用**）。
    ///
    /// 三条校验缺一不可，理由见 [`super::session::DesktopSession::uia_snapshot`]。
    /// 报错文案必须直接给出补救动作（重新调用 `desktop_snapshot`），
    /// 否则模型会反复重试同一个 label。
    pub fn validate_now(
        &self,
        current_root: Option<HWND>,
        current_target: Option<HWND>,
    ) -> Result<Self, String> {
        let age = self.captured_at.elapsed();
        if age > UIA_SNAPSHOT_MAX_AGE {
            return Err(format!(
                "UIA 元素快照已过期（{:.1}s > {}s）：界面可能已变化，请重新调用 desktop_snapshot 后再用 label 点击",
                age.as_secs_f64(),
                UIA_SNAPSHOT_MAX_AGE.as_secs()
            ));
        }

        let Some(root) = current_root else {
            return Err(
                "UIA 元素快照不可用：当前会话没有活动窗口句柄，请重新调用 desktop_snapshot"
                    .to_string(),
            );
        };
        if root.0 as usize != self.root_hwnd {
            return Err(format!(
                "UIA 元素快照不可用：根窗口句柄已变化（快照时 0x{:X}，当前 0x{:X}），\
                 窗口可能已重建，请重新调用 desktop_snapshot",
                self.root_hwnd, root.0 as usize
            ));
        }
        if let Some(t) = current_target {
            if t.0 as usize != self.inject_target_hwnd {
                return Err(format!(
                    "UIA 元素快照不可用：注入靶点句柄已变化（快照时 0x{:X}，当前 0x{:X}），\
                     渲染子窗口可能已重建，请重新调用 desktop_snapshot",
                    self.inject_target_hwnd, t.0 as usize
                ));
            }
        }

        // 根窗口矩形校验：窗口被移动/缩放后，屏幕坐标与帧内坐标的映射全部失效
        let mut rect = RECT::default();
        // SAFETY: rect 是栈上有效 RECT；root 已通过会话层校验为活着的窗口。
        match unsafe { GetWindowRect(root, &mut rect) } {
            Ok(()) => {
                let cur = RectI32::from_win32(&rect);
                if cur != self.root_rect {
                    return Err(format!(
                        "UIA 元素快照不可用：根窗口矩形已变化（快照时 {}x{}@{},{}, 当前 {}x{}@{},{}），\
                         窗口被移动或缩放后旧坐标不再可信，请重新调用 desktop_snapshot",
                        self.root_rect.width(),
                        self.root_rect.height(),
                        self.root_rect.left,
                        self.root_rect.top,
                        cur.width(),
                        cur.height(),
                        cur.left,
                        cur.top
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "UIA 元素快照不可用：GetWindowRect(根窗口) 失败: {e}；请重新调用 desktop_snapshot"
                ))
            }
        }

        Ok(self.clone())
    }

    /// 按 label 查元素。
    pub fn find(&self, label: u32) -> Option<&UiaElement> {
        self.elements.iter().find(|e| e.label == label)
    }

    /// 可用 label 的区间说明（用于「label 越界」时的报错文案）。
    pub fn label_range_hint(&self) -> String {
        match (self.elements.first(), self.elements.last()) {
            (Some(a), Some(b)) => format!("本次快照可用 label 范围：{}..={}", a.label, b.label),
            _ => "本次快照没有任何元素".to_string(),
        }
    }
}

/// 「最近一次返回给模型的元素列表」的来源。
///
/// ## 为什么必须区分来源（真实会话 `0e7c27ad` 的静默打偏）
/// `label` 是**本次返回列表内的连续序号**，不是稳定 ID；而绑定缓存只有
/// `desktop_snapshot` / 不带 region 的 `desktop_screenshot` 才写入。
/// 于是出现这种致命错配：
/// - 09:45:25 `desktop_snapshot(max_elements=40)` → label 8 = "选择图片"（写了缓存）
/// - 09:45:43 `desktop_screenshot(region=[0,0,300,300], max_elements=12)` → label 8 = "新建会话"（不写缓存）
/// - 09:45:48 `click(label=8)` → 按缓存点到 "选择图片" → `no_widget_at_point`
///
/// 模型看到的是 region 列表里的「新建会话」，实际点的是「选择图片」，而返回体里
/// 一个字都没提这层错配 —— 它只能自己猜。所以要把「最近返回的列表是哪种」记下来，
/// 在 click 时主动告警。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelSource {
    /// `desktop_snapshot`（全量，写绑定缓存）
    Snapshot,
    /// `desktop_screenshot` 未传 region（全量，写绑定缓存）
    ScreenshotFull,
    /// `desktop_screenshot` 传了 region（**缩窄后重新编号，不写绑定缓存**）
    ScreenshotRegion,
}

impl LabelSource {
    /// 该来源的列表 label 是否可用于 `click(label)` 绑定。
    pub fn labels_are_bound(&self) -> bool {
        !matches!(self, LabelSource::ScreenshotRegion)
    }

    /// 给模型看的来源说明（只在需要提醒时使用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            LabelSource::Snapshot => "desktop_snapshot",
            LabelSource::ScreenshotFull => "desktop_screenshot(无 region)",
            LabelSource::ScreenshotRegion => "desktop_screenshot(带 region)",
        }
    }
}

/// 最近一次**返回给模型**的元素列表元信息（不复制元素，只记边界与来源）。
///
/// 与 [`UiaSnapshotCache`] 的区别很重要：
/// - `UiaSnapshotCache` 回答「label N 现在应该点到哪儿」（绑定事实来源）；
/// - `LabelListing` 回答「模型手上的 label N 是从哪次调用里读到的」（认知事实来源）。
///
/// 两者在正常路径上同源；一旦模型先看了 region 列表再点击，二者就会分叉 ——
/// 这正是需要告警的那一刻。
#[derive(Clone, Debug)]
pub struct LabelListing {
    /// 来源
    pub source: LabelSource,
    /// 本次返回列表的 label 数量（1..=count 连续）
    pub count: usize,
    /// 产生该列表的时刻
    pub at: std::time::Instant,
}

impl LabelListing {
    pub fn new(source: LabelSource, count: usize) -> Self {
        Self { source, count, at: std::time::Instant::now() }
    }

    /// 该 label 是否落在本次返回列表的编号范围内。
    pub fn covers(&self, label: u32) -> bool {
        label >= 1 && (label as usize) <= self.count
    }

    /// 年龄（毫秒）。
    pub fn age_ms(&self) -> u64 {
        self.at.elapsed().as_millis() as u64
    }

    /// 该来源的列表是否**未参与** click 绑定（即：模型看到这个 label 也不能直接点）。
    pub fn unbound(&self) -> bool {
        !self.source.labels_are_bound()
    }

    /// 生成「label 未绑定」的告警文案；`hit_name` 是缓存里实际命中的元素名。
    ///
    /// 文案必须自带补救动作，理由见模块顶部与 [`UiaSnapshotCache::validate_now`]：
    /// 只说「stale」会让模型反复重试同一个 label。
    pub fn unbound_warning(&self, label: u32, hit_name: &str) -> String {
        format!(
            "label={label} 来自 {src} 返回的列表（共 {n} 条），该列表的 label 只是本次缩窄/重排后的序号，\
             **没有**登记为 click(label) 的绑定来源；本次实际命中的是缓存里的元素 \"{hit}\"。\
             若你要点的是刚才 region 列表里的那条，请先调用 desktop_snapshot（不带 region）重新绑定后再用 label 点击，\
             或改用 click(x, y) 帧内坐标。",
            src = self.source.as_str(),
            n = self.count,
            hit = hit_name
        )
    }
}

/// `label` 语义的统一文案（`desktop_snapshot` / `desktop_screenshot` 返回体共用）。
///
/// 为什么必须写进返回体而不是只写在工具描述里：模型不会反复读工具描述，
/// 它只看**上一次调用的返回体**。会话 `0e7c27ad` 里模型把 label 当成稳定 ID 使用，
/// 正是因为在返回体里找不到任何「这是本列表序号」的字样。
pub fn label_semantics_text(scoped: bool) -> &'static str {
    if scoped {
        "label 是**本次返回列表内**的连续序号，不是稳定 ID，且本次带了 region 缩窄 —— \
         这个 label **不能**直接用于 click.label（绑定缓存来自其它列表）。\
         界面上任何变化（弹窗/滚动/切页签）都会重新编号；点击前请调用 desktop_snapshot（不带 region）重新绑定。"
    } else {
        "label 是**本次返回列表内**的连续序号，不是稳定 ID；已经登记为 click.label 的绑定来源，\
         但界面上任何变化（弹窗/滚动/切页签）都会让它重新编号。\
         若距本次快照已过一段时间，点击前请重新调用 desktop_snapshot。"
    }
}

/// 在专用线程里枚举 UIA 元素（与 [`scan_uia`] 同样的 COM 线程约束）。
///
/// 为什么不复用 `scan_uia`：统计只要读 Name，而枚举要读 10 项属性 + 爬父链，
/// 成本高一个数量级。把它绑在每次 `probe` 上会让所有工具调用都变慢，
/// 因此只在 `desktop_snapshot` 这条按需路径上枚举。
pub fn scan_uia_elements(hwnd: HWND) -> UiaElementScan {
    let raw = hwnd.0 as usize;
    let handle = std::thread::Builder::new()
        .name("desktop-uia-elements".to_string())
        .spawn(move || {
            let h = HWND(raw as *mut core::ffi::c_void);
            // SAFETY: 本线程独占初始化/反初始化 COM，所有 COM 对象不逃出闭包。
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let initialized = hr.is_ok();
                let out = scan_uia_elements_inner(h);
                if initialized {
                    CoUninitialize();
                }
                out
            }
        });

    match handle {
        Ok(h) => match h.join() {
            Ok(s) => s,
            Err(_) => UiaElementScan {
                error: Some("UIA 元素枚举线程 panic".to_string()),
                ..Default::default()
            },
        },
        Err(e) => UiaElementScan {
            error: Some(format!("启动 UIA 元素枚举线程失败: {e}")),
            ..Default::default()
        },
    }
}

/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用。
unsafe fn scan_uia_elements_inner(hwnd: HWND) -> UiaElementScan {
    // SAFETY: 调用方保证本线程已初始化 COM（MTA）。
    let auto: IUIAutomation = match unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    } {
        Ok(a) => a,
        Err(e) => {
            return UiaElementScan {
                error: Some(format!("CoCreateInstance(CUIAutomation) 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: hwnd 由调用方给出；失效时返回 Err。
    let root = match unsafe { auto.ElementFromHandle(hwnd) } {
        Ok(el) => el,
        Err(e) => {
            return UiaElementScan {
                error: Some(format!("ElementFromHandle 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: COM 方法调用，无裸指针。
    let cond = match unsafe { auto.CreateTrueCondition() } {
        Ok(c) => c,
        Err(e) => {
            return UiaElementScan {
                error: Some(format!("CreateTrueCondition 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: 只读查询子树。
    let arr = match unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
        Ok(a) => a,
        Err(e) => {
            return UiaElementScan {
                error: Some(format!("FindAll(Descendants) 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // SAFETY: 只读长度。
    let total = match unsafe { arr.Length() } {
        Ok(n) => n.max(0) as usize,
        Err(e) => {
            return UiaElementScan {
                error: Some(format!("IUIAutomationElementArray::Length 失败: {e}")),
                ..Default::default()
            }
        }
    };

    // 帧坐标系原点 = 根窗口 GetWindowRect 左上角。
    // 实测：UIA 的 BoundingRectangle 与之**完全同一坐标系**（虚拟屏幕物理坐标，逐值相同），
    // 因此 frame = screen - root_rect.left/top 是 0 误差换算。
    let mut root_win_rect = RECT::default();
    // SAFETY: root_win_rect 是栈上有效 RECT；hwnd 由调用方保证是活着的窗口。
    if let Err(e) = unsafe { GetWindowRect(hwnd, &mut root_win_rect) } {
        return UiaElementScan {
            error: Some(format!("GetWindowRect(根窗口) 失败: {e}（无法换算帧坐标）")),
            ..Default::default()
        };
    }
    let root_rect = RectI32::from_win32(&root_win_rect);

    let sampled = total.min(UIA_ELEMENT_LIMIT);
    let mut named = 0usize;
    let mut elements: Vec<UiaElement> = Vec::with_capacity(sampled.min(256));
    let mut depth_memo: HashMap<usize, u32> = HashMap::new();
    let mut depth_budget = UIA_DEPTH_CALL_BUDGET;

    for i in 0..sampled {
        // SAFETY: 索引在 [0, total) 内。
        let Ok(el) = (unsafe { arr.GetElement(i as i32) }) else {
            continue;
        };

        // SAFETY: 只读属性；单个元素失败必须容错跳过，绝不能让整个扫描失败。
        let Ok(rect_raw) = (unsafe { el.CurrentBoundingRectangle() }) else {
            continue;
        };
        let bounds = RectI32::from_win32(&rect_raw);

        // 过滤 1/2：空矩形与零/负尺寸必须丢（20/430 个空矩形实测）。
        // 这里不做标题栏过滤 —— in_title_bar 需要先算出帧坐标才能判定。
        if bounds.is_empty() || bounds.width() <= 0 || bounds.height() <= 0 {
            continue;
        }

        // 过滤 4：name 为空时降级（保留元素，name 留空），不丢元素 ——
        // 430 节点仅 189 个有 name，丢掉无名元素会让模型看不到大量可点控件。
        // SAFETY: 只读属性，失败按「无名」计。
        let name = unsafe { el.CurrentName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        if !name.trim().is_empty() {
            named += 1;
        }

        // SAFETY: 以下均为只读属性读取，逐项容错（某些 provider 不支持某些属性）。
        let control_type_id = unsafe { el.CurrentControlType() }
            .map(|t| t.0)
            .unwrap_or(0);
        let ct_name = control_type_name(control_type_id);
        let automation_id = unsafe { el.CurrentAutomationId() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let class_name = unsafe { el.CurrentClassName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let enabled = unsafe { el.CurrentIsEnabled() }
            .map(|b| b.as_bool())
            .unwrap_or(true);
        let offscreen = unsafe { el.CurrentIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let keyboard_focusable = unsafe { el.CurrentHasKeyboardFocus() }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        // InvokePattern 探测：GetCurrentPattern 失败即视为不支持（不重试、不猜）
        let is_invokable =
            unsafe { el.GetCurrentPattern(UIA_InvokePatternId) }.is_ok();
        // ── 选中状态采集（会话 f965d107 的能力缺口：radio 三档策略按钮字段完全一样）──
        // 与 `is_invokable` 同一路数：`GetCurrentPatternAs` 失败即视为「不支持该 Pattern」，
        // 返回 `None`（**绝不 panic、绝不报错**）—— 绝大多数控件不支持这两个 Pattern。
        //
        // ## 性能取舍（为什么不做 role 白名单预筛）
        // 每个元素多 2 次 COM 调用（178 元素 ≈ 350 次）。本可以只对
        // `role ∈ {radio, tab, menuitem, checkbox}` 查询来省掉大部分开销（`ct_name` /
        // `normalize_role` 在此处已可用，技术上可行），但**故意不做**：
        // 1. UIA 里真正承载选中语义的角色远不止这四类 —— `listitem`（列表/树选中）、
        //    `button`（自绘 toggle 按钮）、甚至 `pane`（某些 Electron 组件的自定义 radio）
        //    都常见 `SelectionItemPattern`，白名单会把它们变成「字段缺失 = 不支持」，
        //    反而重现本次要修的误读问题；
        // 2. 开销量级可控：既有链路单元素已读 8 个属性（name/controlType/automationId/
        //    className/isEnabled/isOffscreen/hasKeyboardFocus + InvokePattern），
        //    再加 2 次是 ~25% 增量，扫描仍在同一数量级的百毫秒内；
        // 3. 失败路径极快：不支持的 Pattern 直接返回 `E_INVALIDARG`，无跨进程往返的
        //    主线程切换成本（provider 侧一次查表即拒）。
        // 若将来实测到明显拖慢（比如 >500 元素的页面），再按 role 预筛即可 —— 这里
        // 只需改这一处，序列化侧无需变动。
        let is_selected = unsafe {
            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        }
        .ok()
        .and_then(|p| unsafe { p.CurrentIsSelected() }.ok())
        .map(|b| b.as_bool());
        let toggle_state = unsafe {
            el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        }
        .ok()
        .and_then(|p| unsafe { p.CurrentToggleState() }.ok())
        .map(toggle_state_name);

        let frame_bounds = RectI32 {
            left: bounds.left.saturating_sub(root_rect.left),
            top: bounds.top.saturating_sub(root_rect.top),
            right: bounds.right.saturating_sub(root_rect.left),
            bottom: bounds.bottom.saturating_sub(root_rect.top),
        };

        // 过滤 5：标题栏条带标记（默认在输出阶段剔出可点候选）
        let in_title_bar = frame_bounds.top < UIA_TITLE_BAR_BAND_PX;

        let depth = unsafe {
            element_depth(&auto, &root, &el, &mut depth_memo, &mut depth_budget)
        };

        elements.push(UiaElement {
            label: 0, // 由 finalize_uia_elements 统一分配
            name,
            control_type: format!("ControlType.{ct_name}"),
            role: normalize_role(ct_name).to_string(),
            automation_id,
            class_name,
            bounds,
            frame_bounds,
            center: frame_bounds.center(),
            enabled,
            offscreen,
            is_invokable,
            is_keyboard_focusable: keyboard_focusable,
            depth,
            in_title_bar,
            is_selected,
            toggle_state,
        });
    }

    UiaElementScan {
        elements,
        descendant_count: total,
        named_count: named,
        root_rect,
        error: None,
    }
}

/// 计算元素在树中的深度（根的**子节点为 1**）。
///
/// 实现要点：
/// - 用 [`HashMap`] 以 COM 接口裸指针为键做记忆化：同一 provider 通常对同一节点返回
///   同一接口指针，因此兄弟/父子重复出现时可以直接命中，避免 O(n·depth) 爆炸；
/// - 用 `CompareElements` 判断「是否已到根」而不是比较指针 —— UIA 不保证同一节点
///   在两次调用返回同一接口实例，`CompareElements` 才是权威判定；
/// - 预算耗尽时返回已算出的深度（可能偏小但不会错到离谱），绝不无限爬链。
///
/// 注意：`GetParentElement` 属于 `IUIAutomationTreeWalker`（不是 `IUIAutomation`），
/// 必须从 `ControlViewWalker()` 取。用 Control View 而不是 Raw View：
/// 前者会跳过纯布局包装节点，与模型看到的「视觉层级」更接近。
///
/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用，且 `root`/`el` 属于同一 automation 实例。
unsafe fn element_depth(
    auto: &IUIAutomation,
    root: &IUIAutomationElement,
    el: &IUIAutomationElement,
    memo: &mut HashMap<usize, u32>,
    budget: &mut u32,
) -> u32 {
    use windows::core::Interface;
    let self_key = el.as_raw() as usize;
    if let Some(d) = memo.get(&self_key) {
        return *d;
    }

    // SAFETY: COM 只读调用；取不到 walker 时按「深度未知」返回 0（不阻断枚举）。
    let Ok(walker) = (unsafe { auto.ControlViewWalker() }) else {
        return 0;
    };

    // chain[k] = (节点指针, 其父元素)：逆序回溯时先给最靠近根的节点赋值
    let mut chain: Vec<(usize, IUIAutomationElement)> = Vec::new();
    let mut cursor: Option<IUIAutomationElement> = Some(el.clone());
    let mut base: Option<u32> = None;

    while let Some(node) = cursor {
        let key = node.as_raw() as usize;
        if let Some(d) = memo.get(&key) {
            base = Some(*d);
            break;
        }
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        // SAFETY: COM 只读调用；失败（含根节点无父）即停止上爬。
        let Ok(parent) = (unsafe { walker.GetParentElement(&node) }) else {
            break;
        };
        // SAFETY: 同一 automation 实例内的元素比较。
        let is_root = unsafe { auto.CompareElements(&parent, root) }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        chain.push((key, parent));
        if is_root {
            base = Some(0);
            break;
        }
        cursor = chain.last().map(|(_, p)| p.clone());
    }

    let mut d = base.unwrap_or(0);
    for (key, _) in chain.iter().rev() {
        d = d.saturating_add(1);
        memo.insert(*key, d);
    }
    memo.get(&self_key).copied().unwrap_or(0)
}

// ─────────────────────── 落点取证（click 失败回执四档） ───────────────────────

/// 屏幕坐标落点命中的元素事实（**只保留判断 verdict 所必需的三项**）。
///
/// 为什么不做成完整 [`UiaElement`]：本结构只服务于「点空了 / 点了个禁用控件」
/// 这类**诊断回执**，全部字段都会直接进模型上下文。多点属性 = 多点 token，
/// 而 `name` 已足够让模型确认「它就是我看到的那个按钮」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitElement {
    /// 元素 `Name`（可能为空字符串：自绘应用的按钮常常没有名字）
    pub name: String,
    /// 归一化后的角色（`button` / `edit` / `text` …，见 [`normalize_role`]）
    pub role: String,
    /// `IsEnabled`：**这是「控件存在但禁用」判定的唯一依据**
    pub enabled: bool,
}

impl HitElement {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "role": self.role,
            "enabled": self.enabled,
        })
    }
}

/// 屏幕坐标 (`screen_x`, `screen_y`) 下的元素取证（UIA `ElementFromPoint`）。
///
/// ## 返回值语义（三层，勿混淆）
/// - `Some(HitElement)`：**该点位确实有元素**（含禁用态，靠 `enabled` 区分）；
/// - `None`：该点位没有可归属的元素 —— 可能是空白、桌面根元素、或 UIA 本身不可用。
///   调用方**不得**把 `None` 当成异常重试，它在本模块的统一语义里就是
///   「无控件」（`no_widget_at_point` 的取证依据）；
/// - 不 panic：本模块既有风格是「吞错降级」，取证失败不该让整次点击变成错误。
///
/// ## 为什么必须开独立线程做 COM
/// 与 [`scan_uia_elements`] 完全同一理由：`CoInitializeEx(MTA)` 是**线程级**状态，
/// 调用本函数的线程（tokio worker / Win32 消息线程）可能已经是 STA 或未初始化，
/// 就地 `CoInitializeEx` 会污染该线程的套间模型（后续 CDP/COM 调用会拿到
/// `RPC_E_CHANGED_MODE`）。因此这里照抄 scan 的线程封装：新建线程 → 初始化 →
/// 查询 → 反初始化 → join 取结果。**COM 对象绝不逃出闭包**。
pub fn element_from_point(screen_x: i32, screen_y: i32) -> Option<HitElement> {
    let handle = std::thread::Builder::new()
        .name("desktop-uia-hit-test".to_string())
        .spawn(move || {
            // SAFETY: 本线程独占初始化/反初始化 COM，所有 COM 对象不逃出闭包。
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let initialized = hr.is_ok();
                let out = element_from_point_inner(screen_x, screen_y);
                if initialized {
                    CoUninitialize();
                }
                out
            }
        });

    // 线程 panic / 启动失败一律降级成 None（= 无控件），绝不向上冒 panic。
    handle.ok()?.join().ok().flatten()
}

/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用（见 [`element_from_point`]）。
unsafe fn element_from_point_inner(screen_x: i32, screen_y: i32) -> Option<HitElement> {
    // SAFETY: 调用方保证本线程已初始化 COM（MTA）。
    let auto: IUIAutomation = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .ok()?;

    // SAFETY: 只读查询；点落在任何窗口外时返回 Err → None（正常信息）。
    let el = unsafe { auto.ElementFromPoint(POINT { x: screen_x, y: screen_y }) }.ok()?;

    // 点空白处时 UIA 往往返回**桌面根元素**而不是失败 —— 必须显式识别，
    // 否则「点了桌面」会被误报成「命中了一个控件」，四档判定直接错一档。
    if let Ok(root) = unsafe { auto.GetRootElement() } {
        // SAFETY: 同一 automation 实例内的元素比较。
        let is_root = unsafe { auto.CompareElements(&el, &root) }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        if is_root {
            return None;
        }
    }

    // SAFETY: 以下均为只读属性读取，逐项容错（与 scan 的降级策略一致）。
    let name = unsafe { el.CurrentName() }
        .map(|b| b.to_string())
        .unwrap_or_default();
    let control_type_id = unsafe { el.CurrentControlType() }
        .map(|t| t.0)
        .unwrap_or(0);
    let enabled = unsafe { el.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        // 读不到 `enabled` 时**按 true 处理**：宁可判成「存在且可用但画面没变」，
        // 也不要凭空给出「控件被禁用」这条强结论（假阳性会把模型引向错误补救）。
        .unwrap_or(true);

    Some(HitElement {
        name,
        role: normalize_role(control_type_name(control_type_id)).to_string(),
        enabled,
    })
}

// ───────────────────────────── 滚动：UIA ScrollPattern ─────────────────────────────

/// 百分比变化的判定阈值（UIA 返回 0.0~100.0 的百分比）。
///
/// 取 0.01 个百分点：`CurrentVerticalScrollPercent` 是浮点，同一位置重复读取可能有
/// 末位抖动；而真实一次翻页至少变化数个百分点。0.01 既能吞掉抖动，又不会把真实滚动
/// 误判成「没动」（后者会把正常滚动报成 `at_boundary`，是误导读模型的最坏方向）。
pub const SCROLL_PERCENT_EPSILON: f64 = 0.01;

/// 一个窗口（UIA 视角）的**可滚性**。
///
/// 为什么先探测再发消息：UIA 通道与 `PostMessage` 通道的代价完全不同 ——
/// 前者直接调 provider（可能跨进程同步），后者只是投递消息。先探测能把
/// 「这个控件根本不支持滚动」与「支持但已到边界」两种语义分开，
/// 避免上层把 `at_boundary` 与「通道选错」混为一谈。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scrollability {
    /// 可垂直滚动（`ScrollPattern::CurrentVerticallyScrollable`）
    pub vertical: bool,
    /// 可水平滚动（`ScrollPattern::CurrentHorizontallyScrollable`）
    pub horizontal: bool,
    /// 是否成功拿到 `ScrollPattern`（false = 该控件根本不支持滚动）
    pub supported: bool,
}

impl Scrollability {
    /// 该方向上是否可滚（非法 direction 一律 false）。
    pub fn can_scroll(self, direction: &str) -> bool {
        if !self.supported {
            return false;
        }
        match direction {
            "up" | "down" => self.vertical,
            "left" | "right" => self.horizontal,
            _ => false,
        }
    }

    /// 该方向需要的滚动方式：`true` = 水平。
    pub fn is_horizontal_direction(direction: &str) -> bool {
        matches!(direction, "left" | "right")
    }
}

/// 一次 UIA `ScrollPattern::Scroll()` 的结果。
///
/// 为什么必须带 before/after 百分比：`Scroll()` 的 `HRESULT` 只说明「调用被接受」，
/// 到顶/底时它**同样返回 S_OK**（provider 侧不动而已）。要区分
/// 「滚了但画面没变（如纯文本重绘慢）」与「已经到边界」，只能看百分比有没有变。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollOutcome {
    /// 是否真的拿到 `ScrollPattern` 并调用了 `Scroll()`
    pub supported: bool,
    /// 滚动前的（垂直, 水平）百分比（0.0~100.0）；取不到时为 None
    pub percent_before: (Option<f64>, Option<f64>),
    /// 滚动后的（垂直, 水平）百分比；取不到时为 None
    pub percent_after: (Option<f64>, Option<f64>),
}

impl ScrollOutcome {
    /// 百分比前后是否真的变了。`None` = 两轴都拿不到百分比（**不可判定**，不是「没变」）。
    ///
    /// 注意语义：这里返回 `Some(false)` 才是「确认到边界」的证据；
    /// `None` 必须让上层退回纯像素判定（`no_visual_change`），不能冒领 `at_boundary`。
    pub fn percent_changed(&self) -> Option<bool> {
        let axis = |b: Option<f64>, a: Option<f64>| -> Option<bool> {
            match (b, a) {
                (Some(x), Some(y)) => Some((x - y).abs() > SCROLL_PERCENT_EPSILON),
                _ => None,
            }
        };
        let v = axis(self.percent_before.0, self.percent_after.0);
        let h = axis(self.percent_before.1, self.percent_after.1);
        match (v, h) {
            (Some(x), Some(y)) => Some(x || y),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        }
    }
}

/// 「direction + line/page」→ `(horizontal, vertical)` 的 `ScrollAmount` 对。
///
/// 为什么返回一对而不是单个：UIA 的 `Scroll()` 要求两个轴都给值，
/// 不走的那一轴必须显式传 `ScrollAmount_NoAmount`（**不能省略**）。
/// 非法 direction 返回 None（由调用方报错并列合法取值）。
pub fn scroll_amounts_for(direction: &str, page: bool) -> Option<(ScrollAmount, ScrollAmount)> {
    let inc = if page {
        ScrollAmount_LargeIncrement
    } else {
        ScrollAmount_SmallIncrement
    };
    let dec = if page {
        ScrollAmount_LargeDecrement
    } else {
        ScrollAmount_SmallDecrement
    };
    let no = ScrollAmount_NoAmount;
    match direction {
        // verticalamount 在前还是 horizontalamount 在前：见 `Scroll()` 的签名
        // `Scroll(horizontalamount, verticalamount)` —— 这里按 **(h, v)** 返回。
        "up" => Some((no, dec)),
        "down" => Some((no, inc)),
        "left" => Some((dec, no)),
        "right" => Some((inc, no)),
        _ => None,
    }
}

/// 探测某窗口的**可滚性**（UIA `ScrollPattern`）。
///
/// 任何失败（无 COM、无 `ScrollPattern`、属性读取失败）→ `supported: false` 且两轴 false，
/// **绝不 panic**：这是「取证」而非「断言」，探测失败只应让上层降级到 `PostMessage`。
///
/// 与 [`element_from_point`] 同一线程模型：COM 初始化是线程级状态，
/// 必须新建线程 → `CoInitializeEx(MTA)` → 查询 → `CoUninitialize`，COM 对象不逃出闭包。
pub fn probe_scrollable(hwnd: HWND) -> Scrollability {
    let raw = hwnd.0 as usize;
    let handle = std::thread::Builder::new()
        .name("desktop-uia-scroll-probe".to_string())
        .spawn(move || {
            let h = HWND(raw as *mut core::ffi::c_void);
            // SAFETY: 本线程独占初始化/反初始化 COM，所有 COM 对象不逃出闭包。
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let initialized = hr.is_ok();
                let out = probe_scrollable_inner(h);
                if initialized {
                    CoUninitialize();
                }
                out
            }
        });

    // 线程 panic / 启动失败一律降级成「不支持」，绝不向上冒 panic。
    handle
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_default()
}

/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用。
unsafe fn probe_scrollable_inner(hwnd: HWND) -> Scrollability {
    // SAFETY: 调用方保证本线程已初始化 COM（MTA）。
    let auto: IUIAutomation = match unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    } {
        Ok(a) => a,
        Err(_) => return Scrollability::default(),
    };

    // SAFETY: 只读查询；句柄失效时返回 Err → 默认（不支持）。
    let el = match unsafe { auto.ElementFromHandle(hwnd) } {
        Ok(e) => e,
        Err(_) => return Scrollability::default(),
    };

    // SAFETY: 只读查询 Pattern，不支持时返回 E_INVALIDARG。
    let pattern: IUIAutomationScrollPattern =
        match unsafe { el.GetCurrentPatternAs(UIA_ScrollPatternId) } {
            Ok(p) => p,
            Err(_) => return Scrollability::default(),
        };

    // SAFETY: 只读属性读取，逐项容错（读不到按「不可滚」处理）。
    let vertical = unsafe { pattern.CurrentVerticallyScrollable() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let horizontal = unsafe { pattern.CurrentHorizontallyScrollable() }
        .map(|b| b.as_bool())
        .unwrap_or(false);

    Scrollability {
        vertical,
        horizontal,
        supported: true,
    }
}

/// 读一次 `(垂直百分比, 水平百分比)`（失败为 None，不 panic）。
///
/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用，且 `pattern` 属于同一 automation 实例。
unsafe fn read_scroll_percent(
    pattern: &IUIAutomationScrollPattern,
) -> (Option<f64>, Option<f64>) {
    // SAFETY: 只读属性；不支持时返回 UIA_E_NOTSUPPORTED（→ None）。
    let v = unsafe { pattern.CurrentVerticalScrollPercent() }
        .ok()
        // UIA 在「不可滚」时可能返回 -1 或 101 这类哨兵值：只接受合法区间
        .filter(|p| (0.0..=100.0).contains(p));
    // SAFETY: 同上。
    let h = unsafe { pattern.CurrentHorizontalScrollPercent() }
        .ok()
        .filter(|p| (0.0..=100.0).contains(p));
    (v, h)
}

/// 通过 UIA `ScrollPattern::Scroll()` 滚动一次，并带回前后百分比。
///
/// 返回 `None` 表示「根本没拿到 `ScrollPattern`/调用失败」→ 上层必须降级到
/// `PostMessage` 通道。返回 `Some(ScrollOutcome { supported: true, .. })` 表示
/// 调用真的发出去了（但**不保证画面变了** —— 到边界时 provider 静默不动）。
pub fn scroll_via_pattern(
    hwnd: HWND,
    h_amount: ScrollAmount,
    v_amount: ScrollAmount,
) -> Option<ScrollOutcome> {
    let raw = hwnd.0 as usize;
    let handle = std::thread::Builder::new()
        .name("desktop-uia-scroll".to_string())
        .spawn(move || {
            let h = HWND(raw as *mut core::ffi::c_void);
            // SAFETY: 本线程独占初始化/反初始化 COM，所有 COM 对象不逃出闭包。
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let initialized = hr.is_ok();
                let out = scroll_via_pattern_inner(h, h_amount, v_amount);
                if initialized {
                    CoUninitialize();
                }
                out
            }
        });

    handle.ok()?.join().ok().flatten()
}

/// SAFETY: 必须在已 `CoInitializeEx` 的线程内调用。
unsafe fn scroll_via_pattern_inner(
    hwnd: HWND,
    h_amount: ScrollAmount,
    v_amount: ScrollAmount,
) -> Option<ScrollOutcome> {
    // SAFETY: 调用方保证本线程已初始化 COM（MTA）。
    let auto: IUIAutomation = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .ok()?;

    // SAFETY: 只读查询。
    let el = unsafe { auto.ElementFromHandle(hwnd) }.ok()?;
    // SAFETY: 只读查询；不支持时返回 E_INVALIDARG → None（降级到 PostMessage）。
    let pattern: IUIAutomationScrollPattern =
        unsafe { el.GetCurrentPatternAs(UIA_ScrollPatternId) }.ok()?;

    let percent_before = unsafe { read_scroll_percent(&pattern) };
    // SAFETY: 传入的两个 amount 均来自本模块的 `scroll_amounts_for`（含 NoAmount 占位）。
    unsafe { pattern.Scroll(h_amount, v_amount) }.ok()?;
    // provider 的滚动可能是异步提交的：给一帧时间再读百分比，
    // 否则前后百分比恒等 → 误判成 at_boundary（把正常滚动说成到边界）。
    std::thread::sleep(Duration::from_millis(120));
    let percent_after = unsafe { read_scroll_percent(&pattern) };

    Some(ScrollOutcome {
        supported: true,
        percent_before,
        percent_after,
    })
}

/// 由窗口类名 + exe 文件名推断框架指纹（纯逻辑，可单测）。
pub fn infer_framework(window_class: &str, exe_path: Option<&str>) -> String {
    let c = window_class.to_ascii_lowercase();
    let e = exe_path
        .map(|p| p.to_ascii_lowercase())
        .unwrap_or_default();

    // Chromium 系（Electron / CEF / Chrome）：这两个类名是渲染表面与顶层宿主，
    // P0-A 的全部 CDP 结论均在该族上验证。
    if c.contains("chrome_widgetwin") || c.contains("chrome_renderwidgethost") {
        return "chromium".to_string();
    }
    if c.contains("applicationframewindow") || c.contains("windows.ui.core.corewindow") {
        return "winui_or_uwp".to_string();
    }
    if c.starts_with("qt") || c.contains("qwindow") {
        return "qt".to_string();
    }
    if c.contains("msctls") || c.contains("shelldocview") || c.contains("internet explorer") {
        return "legacy_win32".to_string();
    }
    if e.ends_with("code.exe") || e.ends_with("electron.exe") || e.contains("chrome") {
        return "chromium".to_string();
    }
    if e.ends_with("mygo.exe") {
        // P0-B 的自绘 fixture：仅供排障识别，不代表可用任何通用加速通道
        return "custom_self_drawn".to_string();
    }
    if c.is_empty() && e.is_empty() {
        return "unknown".to_string();
    }
    "unknown".to_string()
}

// ───────────────────────────── 端口连通性 ─────────────────────────────

/// 探测 `127.0.0.1:<port>` 是否可建立 TCP 连接（= DevTools 端点活着）。
fn devtools_port_alive(port: u16) -> bool {
    let addr = ("127.0.0.1", port);
    let Ok(mut iter) = addr.to_socket_addrs() else {
        return false;
    };
    let Some(sock) = iter.next() else {
        return false;
    };
    TcpStream::connect_timeout(&sock, CDP_CONNECT_TIMEOUT).is_ok()
}

// ───────────────────────────── 主探测入口 ─────────────────────────────

/// 读进程可执行文件路径（失败返回 None，不视为错误）。
fn process_exe_path(pid: u32) -> Option<String> {
    // SAFETY: 只读查询；句柄成对关闭。
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let res = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size);
        let _ = CloseHandle(h);
        res.ok()?;
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    }
}

/// 读窗口类名（空串表示失败）。
fn window_class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buf 有效可写；GetClassNameW 只写入至多 len 个宽字符。
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize])
    } else {
        String::new()
    }
}

/// 探测目标窗口的完整能力矩阵。
///
/// - `pid`：目标进程 id（由会话启动时记录，不用 `GetWindowThreadProcessId` 反查兜底，
///   因为隐藏桌面上的窗口句柄可能属于子进程/辅助进程）
/// - `hwnd`：**根窗口**句柄（`inject_target` 会从它的子窗口里选）
///
/// 只做只读查询（`mod.rs` 分层约定第 1 条），**不改变目标任何状态**。
pub fn probe(pid: u32, hwnd: HWND, opts: &ProbeOpts) -> Result<Capability, String> {
    // SAFETY: IsWindow 只读内核对象状态。
    let alive = unsafe { IsWindow(Some(hwnd)).as_bool() };
    if !alive {
        return Err(format!(
            "探测失败：窗口句柄 0x{:X} 无效（可能已关闭）",
            hwnd.0 as usize
        ));
    }

    let window_class = window_class_of(hwnd);
    let exe_path = process_exe_path(pid);

    // ── 缓存查找 ──
    let cache_key: Option<CacheKey> = exe_path.as_ref().map(|p| {
        let mtime = std::fs::metadata(Path::new(p))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        (p.to_ascii_lowercase(), mtime, window_class.clone())
    });
    if !opts.skip_cache {
        if let Some(key) = &cache_key {
            if let Some(hit) = cache().lock().get(key) {
                diag::log(
                    "probe",
                    format!("[probe] 命中缓存 pid={pid} class={window_class}"),
                );
                let mut cap = hit.clone();
                // 句柄可能已失效（窗口重建）——命中缓存时也必须做一次活性校验，
                // 否则会把过期 hwnd 交给注入层（表现为 NoTarget，难排障）。
                // SAFETY: 只读状态查询。
                if unsafe { IsWindow(Some(cap.inject_target.hwnd())).as_bool() } {
                    // 回填实时回执率（缓存里的是静态能力，回执率是动态量）
                    let (rate, samples) = inject_echo_of(cap.inject_target.hwnd());
                    cap.inject_echo_rate = rate;
                    cap.inject_echo_samples = samples;
                    return Ok(cap);
                }
            }
        }
    }

    // ── 标准 HWND ──
    let mut pid_of_window: u32 = 0;
    // SAFETY: 传 Option<*mut u32> 写回 pid；不修改窗口状态。
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid_of_window));
    }
    let is_standard_hwnd = !window_class.is_empty() && pid_of_window != 0;

    // ── 完整性级别（UIPI） ──
    let self_rid = process_integrity_rid(std::process::id());
    let target_rid = process_integrity_rid(pid);
    let (integrity_match, integrity_note) = match (self_rid, target_rid) {
        (Some(a), Some(b)) => (a >= b, None),
        _ => (
            true,
            Some("完整性级别无法判定（目标可能是受保护进程），按乐观处理"),
        ),
    };
    if let Some(note) = integrity_note {
        diag::log("probe", format!("[probe] {note}"));
    }

    // ── UIA ──
    let uia = scan_uia(hwnd);
    let (uia_available, uia_names_usable) = judge_uia(&uia);
    if let Some(e) = &uia.error {
        diag::log("probe", format!("[probe] UIA 扫描异常: {e}"));
    }

    // ── 注入靶点（核心） ──
    let inject_target = resolve_inject_target(hwnd);

    // ── CDP ──
    // 设计取舍（真实实现，非占位）：只看「启动策略给出的端口 + TCP 连通」。
    // 为什么不做命令行解析：`--remote-debugging-port` **必须在启动时附加**，
    // 端口本就是启动策略的产物；反过来从命令行字符串里猜端口，一旦解析错就会
    // 连到别的进程的 DevTools（甚至无鉴权的用户浏览器），是安全与正确性双重风险。
    let cdp_available = opts.cdp_port.map(devtools_port_alive).unwrap_or(false);
    let keyboard_channel = if cdp_available {
        KeyboardChannel::Cdp
    } else {
        // 无 CDP → 明确不支持。绝不返回 Unknown 让上层「试试看」：
        // P0-A 已证明原生 6 通道全灭，试了只会得到假成功。
        KeyboardChannel::Unsupported
    };

    // ── 回执率 / 光标防伪 ──
    let (echo_rate, echo_samples) = inject_echo_of(inject_target.hwnd());
    let cursor_pos_guarded = infer_cursor_guarded(echo_rate, echo_samples);

    let framework_hint = infer_framework(&window_class, exe_path.as_deref());

    let cap = Capability {
        is_standard_hwnd,
        integrity_match,
        uia_available,
        uia_names_usable,
        capture_channel: "print_window_full_content".to_string(),
        inject_target,
        cursor_pos_guarded,
        cdp_available,
        keyboard_channel,
        framework_hint,
        inject_echo_rate: echo_rate,
        inject_echo_samples: echo_samples,
        uia_descendant_count: uia.descendant_count,
        uia_named_count: uia.named_count,
        exe_path,
        window_class,
        pid,
    };

    diag::log(
        "probe",
        format!(
            "[probe] pid={pid} class={} framework={} uia(avail={} names={} desc={} named={}) \
             target={}(0x{:X} area={}) cdp={} integrity={} echo={:.3}(n={})",
            cap.window_class,
            cap.framework_hint,
            cap.uia_available,
            cap.uia_names_usable,
            cap.uia_descendant_count,
            cap.uia_named_count,
            cap.inject_target.channel_label(),
            cap.inject_target.hwnd().0 as usize,
            cap.inject_target.area(),
            cap.cdp_available,
            cap.integrity_match,
            cap.inject_echo_rate,
            cap.inject_echo_samples
        ),
    );

    if let Some(key) = cache_key {
        if !opts.skip_cache {
            cache().lock().insert(key, cap.clone());
        }
    }

    Ok(cap)
}

/// 便捷入口：不带 CDP 端口探测（等价 `probe(pid, hwnd, &ProbeOpts::default())`）。
pub fn probe_plain(pid: u32, hwnd: HWND) -> Result<Capability, String> {
    probe(pid, hwnd, &ProbeOpts::default())
}

// ───────────────────────────── 单测 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(hwnd: usize, class: &str, area: u64) -> ChildCandidate {
        ChildCandidate {
            hwnd,
            class: class.to_string(),
            area,
        }
    }

    // ── 靶点选区（P0-B 核心逻辑，穷举覆盖） ──────────────────────

    #[test]
    fn test_pick_target_largest_client_area() {
        // 复刻 mygo 实测形态：根窗口下多个子窗口，渲染表面客户区最大
        let v = vec![
            cand(1, "Chrome_SystemMessageWindow", 100),
            cand(2, "Chrome_RenderWidgetHostHWND", 1_440 * 900),
            cand(3, "Intermediate D3D Window", 1_000 * 600),
        ];
        assert_eq!(pick_inject_target(&v), Some(1));
        assert_eq!(v[pick_inject_target(&v).unwrap()].class, "Chrome_RenderWidgetHostHWND");
    }

    #[test]
    fn test_pick_target_excludes_d3d_compositor_f04() {
        // F-04 回归测试（2026-12-17 端到端实测发现的阻断级缺陷）：
        // Chromium 的 `Intermediate D3D Window` 客户区(1280x1024=1310720) 比
        // 真正的渲染表面 `Chrome_RenderWidgetHostHWND`(1024x768=786432) **更大**，
        // 纯按面积选会选中 D3D 合成层；而 D3D 合成层不消费 WM_LBUTTONDOWN
        // （实测打它 diff≈0.0000165，打根窗 diff=0.3220）→ 点击完全失效。
        // 修复要求：排除合成层后按面积择大。
        let v = vec![
            cand(1, "Chrome_RenderWidgetHostHWND", 1024 * 768),      // 786432
            cand(2, "Intermediate D3D Window", 1280 * 1024),         // 1310720（更大但无效）
        ];
        assert_eq!(
            pick_inject_target(&v),
            Some(0),
            "必须跳过 D3D 合成层，选真正消费输入的渲染表面"
        );
    }

    #[test]
    fn test_is_non_consuming_class_detects_compositor() {
        assert!(is_non_consuming_class("Intermediate D3D Window"));
        assert!(is_non_consuming_class("intermediate d3d window")); // 大小写不敏感
        assert!(is_non_consuming_class("Intermediate DXGI Window"));
        assert!(is_non_consuming_class("Chrome_CompositorWin"));
        // 正常的渲染表面不得被误判
        assert!(!is_non_consuming_class("Chrome_RenderWidgetHostHWND"));
        assert!(!is_non_consuming_class("MyGoSurface"));
        assert!(!is_non_consuming_class(""));
    }

    #[test]
    fn test_pick_target_skips_zero_area() {
        // 面积为 0 的窗口不可能绘制任何东西，打它必然 diff=0 → 必须排除
        let v = vec![
            cand(1, "Chrome_SystemMessageWindow", 0),
            cand(2, "", 0),
            cand(3, "Chrome_RenderWidgetHostHWND", 500),
        ];
        assert_eq!(pick_inject_target(&v), Some(2));
    }

    #[test]
    fn test_pick_target_all_zero_returns_none() {
        let v = vec![cand(1, "A", 0), cand(2, "B", 0)];
        assert_eq!(pick_inject_target(&v), None, "全为 0 → 必须回退根窗口而非瞎选");
        assert_eq!(pick_inject_target(&[]), None);
    }

    #[test]
    fn test_pick_target_tie_keeps_first_by_z_order() {
        let v = vec![cand(1, "first", 800), cand(2, "second", 800)];
        assert_eq!(pick_inject_target(&v), Some(0), "面积相同保留先枚举（Z 序靠前）");
    }

    // ── UIA 判定 ────────────────────────────────────────────────

    #[test]
    fn test_judge_uia_self_drawn_has_tree_but_no_names() {
        // P0-B 实测 mygo：descendant 79，命名元素 0 → 有树但名字不可用
        let snap = UiaSnapshot {
            descendant_count: 79,
            named_count: 0,
            sampled: 79,
            error: None,
        };
        assert_eq!(judge_uia(&snap), (true, false));
    }

    #[test]
    fn test_judge_uia_empty_tree() {
        let snap = UiaSnapshot {
            descendant_count: 0,
            named_count: 0,
            sampled: 0,
            error: None,
        };
        assert_eq!(judge_uia(&snap), (false, false));
    }

    #[test]
    fn test_judge_uia_error_with_zero_is_unavailable() {
        let snap = UiaSnapshot {
            descendant_count: 0,
            named_count: 0,
            sampled: 0,
            error: Some("ElementFromHandle 失败".into()),
        };
        assert_eq!(judge_uia(&snap), (false, false));
    }

    #[test]
    fn test_judge_uia_single_name_is_not_usable() {
        // 只有窗口标题一个名字 → 不能用于定位控件
        let snap = UiaSnapshot {
            descendant_count: 200,
            named_count: 1,
            sampled: 200,
            error: None,
        };
        assert_eq!(judge_uia(&snap), (true, false));
    }

    #[test]
    fn test_judge_uia_real_names_usable() {
        let snap = UiaSnapshot {
            descendant_count: 200,
            named_count: 60,
            sampled: 200,
            error: None,
        };
        assert_eq!(judge_uia(&snap), (true, true));
    }

    #[test]
    fn test_judge_uia_ratio_boundary() {
        // 2/100 = 恰好 2% → 达到阈值（>=）；1/100 → 不达
        let ok = UiaSnapshot {
            descendant_count: 100,
            named_count: 2,
            sampled: 100,
            error: None,
        };
        assert_eq!(judge_uia(&ok), (true, true));
        let not_ok = UiaSnapshot {
            descendant_count: 1000,
            named_count: 2,
            sampled: 1000,
            error: None,
        };
        assert_eq!(judge_uia(&not_ok), (true, false));
    }

    // ── 光标防伪启发式 ──────────────────────────────────────────

    #[test]
    fn test_cursor_guard_needs_samples() {
        // 样本不足 → 即便回执率为 0 也不得判防伪（可能只是连续点空白）
        assert!(!infer_cursor_guarded(0.0, 0));
        assert!(!infer_cursor_guarded(0.0, 2));
        assert!(infer_cursor_guarded(0.0, 3));
    }

    #[test]
    fn test_cursor_guard_rate_threshold() {
        assert!(infer_cursor_guarded(0.10, 10));
        assert!(!infer_cursor_guarded(0.20, 10), "恰好 20% 不算「几乎无回执」");
        assert!(!infer_cursor_guarded(0.50, 10));
    }

    // ── 框架指纹 ────────────────────────────────────────────────

    #[test]
    fn test_infer_framework_chromium() {
        assert_eq!(
            infer_framework("Chrome_WidgetWin_1", None),
            "chromium"
        );
        assert_eq!(
            infer_framework("Chrome_RenderWidgetHostHWND", None),
            "chromium"
        );
        assert_eq!(
            infer_framework("", Some("C:\\App\\Code.exe")),
            "chromium"
        );
    }

    #[test]
    fn test_infer_framework_others() {
        assert_eq!(infer_framework("Qt5QWindowIcon", None), "qt");
        assert_eq!(infer_framework("ApplicationFrameWindow", None), "winui_or_uwp");
        assert_eq!(infer_framework("", Some("D:\\mygo\\mygo.exe")), "custom_self_drawn");
        assert_eq!(infer_framework("SomeCustomClass", None), "unknown");
        assert_eq!(infer_framework("", None), "unknown");
    }

    // ── 策略推荐 ────────────────────────────────────────────────

    fn base_cap() -> Capability {
        Capability {
            is_standard_hwnd: true,
            integrity_match: true,
            uia_available: true,
            uia_names_usable: true,
            capture_channel: "print_window_full_content".to_string(),
            inject_target: InjectTarget::Child {
                hwnd: HWND(1 as *mut core::ffi::c_void),
                class: "Chrome_RenderWidgetHostHWND",
                area: 1000,
            },
            cursor_pos_guarded: false,
            cdp_available: true,
            keyboard_channel: KeyboardChannel::Cdp,
            framework_hint: "chromium".to_string(),
            inject_echo_rate: 0.5,
            inject_echo_samples: 4,
            uia_descendant_count: 100,
            uia_named_count: 50,
            exe_path: None,
            window_class: "Chrome_WidgetWin_1".to_string(),
            pid: 1234,
        }
    }

    #[test]
    fn test_strategy_healthy_chromium() {
        let s = recommend_strategy(&base_cap());
        assert!(s.mouse_enabled);
        assert!(s.can_type_text);
        assert!(!s.coordinate_only);
        assert!(s.warnings.is_empty(), "健康场景不应有硬约束: {:?}", s.warnings);
    }

    #[test]
    fn test_strategy_self_drawn_no_keyboard() {
        // P0-B 的自绘 fixture：有 UIA 树但无 Name、无 CDP
        let mut cap = base_cap();
        cap.uia_names_usable = false;
        cap.cdp_available = false;
        cap.keyboard_channel = KeyboardChannel::Unsupported;
        cap.framework_hint = "custom_self_drawn".to_string();
        let s = recommend_strategy(&cap);
        assert!(s.mouse_enabled, "鼠标仍然可用（P0-B 实测确实有效）");
        assert!(!s.can_type_text, "无 CDP → 必须明确不支持文本输入");
        assert!(s.coordinate_only);
        assert!(s
            .warnings
            .iter()
            .any(|w| w.contains("不支持键盘与文本输入")));
        assert!(s.warnings.iter().any(|w| w.contains("Name 全为空")));
    }

    #[test]
    fn test_strategy_integrity_mismatch_disables_mouse() {
        let mut cap = base_cap();
        cap.integrity_match = false;
        let s = recommend_strategy(&cap);
        assert!(!s.mouse_enabled, "UIPI 拦截下鼠标必须判不可用");
        assert!(s.warnings.iter().any(|w| w.contains("UIPI")));
    }

    #[test]
    fn test_strategy_root_target_warns() {
        let mut cap = base_cap();
        cap.inject_target = InjectTarget::Root {
            hwnd: HWND(2 as *mut core::ffi::c_void),
        };
        let s = recommend_strategy(&cap);
        assert!(s.warnings.iter().any(|w| w.contains("回退到根窗口")));
    }

    #[test]
    fn test_strategy_cursor_guarded_warns() {
        let mut cap = base_cap();
        cap.cursor_pos_guarded = true;
        let s = recommend_strategy(&cap);
        assert!(s.warnings.iter().any(|w| w.contains("GetCursorPos")));
    }

    #[test]
    fn test_strategy_unknown_keyboard_without_cdp_warns() {
        let mut cap = base_cap();
        cap.cdp_available = false;
        cap.keyboard_channel = KeyboardChannel::Unknown;
        let s = recommend_strategy(&cap);
        assert!(!s.can_type_text);
        assert!(s.warnings.iter().any(|w| w.contains("不支持键盘")));
    }

    // ── 序列化（工具面契约） ────────────────────────────────────

    #[test]
    fn test_capability_json_contract() {
        let j = base_cap().to_json();
        for key in [
            "is_standard_hwnd",
            "integrity_match",
            "uia_available",
            "uia_names_usable",
            "capture_channel",
            "inject_target",
            "cursor_pos_guarded",
            "cdp_available",
            "keyboard_channel",
            "framework_hint",
            "inject_echo_rate",
        ] {
            assert!(j.get(key).is_some(), "缺少契约字段 {key}");
        }
        assert_eq!(j["inject_target"]["kind"], "child");
        assert_eq!(j["inject_target"]["class"], "Chrome_RenderWidgetHostHWND");
        assert_eq!(j["keyboard_channel"], "cdp");
    }

    #[test]
    fn test_inject_target_accessors() {
        let c = InjectTarget::Child {
            hwnd: HWND(9 as *mut core::ffi::c_void),
            class: "X",
            area: 42,
        };
        assert_eq!(c.hwnd().0 as usize, 9);
        assert_eq!(c.class(), "X");
        assert_eq!(c.area(), 42);
        assert!(!c.is_root());
        let r = InjectTarget::Root {
            hwnd: HWND(1 as *mut core::ffi::c_void),
        };
        assert!(r.is_root());
        assert_eq!(r.class(), "(root)");
        assert_eq!(r.channel_label(), "root");
    }

    // ── UIA 元素枚举：过滤规则（纯函数，每条都有实测依据） ────────

    fn el(name: &str, left: i32, top: i32, right: i32, bottom: i32) -> UiaElement {
        UiaElement {
            label: 0,
            name: name.to_string(),
            control_type: "ControlType.Button".to_string(),
            role: "button".to_string(),
            automation_id: String::new(),
            class_name: String::new(),
            bounds: RectI32 {
                left,
                top,
                right,
                bottom,
            },
            frame_bounds: RectI32 {
                left,
                top,
                right,
                bottom,
            },
            center: RectI32 {
                left,
                top,
                right,
                bottom,
            }
            .center(),
            enabled: true,
            offscreen: false,
            is_invokable: true,
            is_keyboard_focusable: false,
            depth: 3,
            in_title_bar: top < UIA_TITLE_BAR_BAND_PX,
            is_selected: None,
            toggle_state: None,
        }
    }

    #[test]
    fn test_rect_is_empty_semantics() {
        // Win32 IsRectEmpty 语义：任一边相等即为空
        let zero = RectI32::default();
        assert!(zero.is_empty(), "全 0 矩形必须判空（20/430 个元素属于此类）");
        assert!(RectI32 { left: 0, top: 0, right: 100, bottom: 0 }.is_empty());
        assert!(RectI32 { left: 50, top: 10, right: 50, bottom: 40 }.is_empty());
        assert!(!RectI32 { left: 0, top: 65, right: 100, bottom: 90 }.is_empty());
    }

    #[test]
    fn test_rect_center_is_midpoint() {
        let r = RectI32 {
            left: 10,
            top: 20,
            right: 110,
            bottom: 60,
        };
        assert_eq!(r.width(), 100);
        assert_eq!(r.height(), 40);
        assert_eq!(r.center(), PointI32 { x: 60, y: 40 });
    }

    #[test]
    fn test_should_keep_drops_empty_rect_f1() {
        // 过滤 1：空矩形必须丢 —— 其 (0,0) 会被误当屏幕左上角
        let empty = RectI32::default();
        assert!(!should_keep_uia_element(&empty, false, true));
    }

    #[test]
    fn test_should_keep_drops_zero_or_negative_size_f2() {
        // 过滤 2：零/负尺寸必须丢（某些 provider 返回 top==bottom 或倒挂矩形）
        let zero_h = RectI32 {
            left: 10,
            top: 10,
            right: 50,
            bottom: 10,
        };
        assert!(!should_keep_uia_element(&zero_h, false, true));
        let inverted = RectI32 {
            left: 50,
            top: 50,
            right: 10,
            bottom: 10,
        };
        assert!(!should_keep_uia_element(&inverted, false, true));
    }

    #[test]
    fn test_should_keep_title_bar_band_default_excluded_f5() {
        // 过滤 5：**caption 按钮**默认剔除 —— 实测该区域是 最小化/最大化/关闭，
        // 首轮误点导致目标窗口 100% 黑屏。
        // 注意语义已从「y<60 整条剔除」改为「按元素身份剔除」，见 is_caption_button。
        let band = RectI32 {
            left: 10,
            top: 8,
            right: 40,
            bottom: 40,
        };
        assert!(!should_keep_uia_element(&band, true, false), "caption 默认必须剔出");
        assert!(
            should_keep_uia_element(&band, true, true),
            "显式 include_title_bar=true 时才放开 caption"
        );
        // 条带内**非 caption** 元素必须保留（本轮核心修正：自绘标题栏不再被整条误杀）
        assert!(
            should_keep_uia_element(&band, false, false),
            "标题栏条带内的非 caption 元素（自绘功能按钮）默认必须保留"
        );
    }

    /// 测试用根窗矩形：1200x800，帧坐标系原点左上角。
    fn root_rect_1200() -> RectI32 {
        RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        }
    }

    /// 构造带 automation_id 的元素（caption 判定的强证据路径）。
    fn el_with_aid(
        name: &str,
        aid: &str,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) -> UiaElement {
        let mut e = el(name, left, top, right, bottom);
        e.automation_id = aid.to_string();
        e
    }

    #[test]
    fn test_is_caption_button_system_close_true() {
        // 用例 1：系统 Close（automation_id="Close"，右上角）→ 必须识别为 caption
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let close = el_with_aid("关闭", "Close", 1160, 8, 1190, 38);
        assert!(
            is_caption_button(&close, root),
            "系统 caption 关闭按钮必须命中（黑屏事故的防护底线）"
        );
        // automation_id 判定与位置无关（强证据）
        let minimize = el_with_aid("", "Minimize", 1100, 8, 1130, 38);
        assert!(is_caption_button(&minimize, root));
        let systemmenu = el_with_aid("", "SystemMenu", 10, 8, 40, 38);
        assert!(
            is_caption_button(&systemmenu, root),
            "SystemMenu 属于 caption 按钮组，即使位于左侧也应命中"
        );
    }

    #[test]
    fn test_is_caption_button_self_drawn_toolbar_false() {
        // 用例 2（本轮核心回归）：自绘「设置」齿轮按钮，y=45，居中 → **绝不能**判成 caption
        // 实测坐标来自 mygo_chat_agent.exe：设置齿轮 (1148,45)、定时任务 (1075,45)
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let settings = el("设置", 1134, 31, 1162, 59);
        assert!(
            !is_caption_button(&settings, root),
            "自绘标题栏的「设置」按钮不得被判为 caption（否则 label 会再次崩塌）"
        );
        let timer = el("定时任务", 1061, 31, 1089, 59);
        assert!(!is_caption_button(&timer, root));
        // 贴近右边缘但名字不是 caption 白名单 → 仍然保留
        let token_ring = el("token 用量", 1074, 31, 1102, 59);
        assert!(!is_caption_button(&token_ring, root));
    }

    #[test]
    fn test_is_caption_button_named_close_but_bottom_left_false() {
        // 用例 3：名为「关闭」但位于弹窗左下角 → 必须不判成 caption（防误杀）
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let bottom_left = el("关闭", 20, 720, 100, 760);
        assert!(
            !is_caption_button(&bottom_left, root),
            "位置约束（右上角）缺失时，仅凭 name 不得判为 caption"
        );
        // 同样的名字贴右上角 → 才判 caption
        let top_right = el("关闭", 1160, 8, 1190, 38);
        assert!(is_caption_button(&top_right, root));
        // 非 Button 类型（如 Text 标签写着"关闭"）不参与判定
        let mut text_close = el("关闭", 1160, 8, 1190, 38);
        text_close.control_type = "ControlType.Text".to_string();
        assert!(!is_caption_button(&text_close, root));
    }

    #[test]
    fn test_is_caption_button_window_offset_from_screen_origin() {
        // 坐标量纲回归：根窗不在屏幕原点（left=300）时，frame_bounds 是**帧内相对坐标**
        // （right 上限 = width = 1200），而 root_rect.right = 1500 是**屏幕坐标**。
        // 若直接相减（1500-200=1300 > 1200），name 命中的 caption 会永远漏判 → 防护失效。
        let root = RectI32 {
            left: 300,
            top: 100,
            right: 1500,
            bottom: 900,
        };
        // automation_id 为空的系统关闭按钮（只能靠 name + 位置判定）
        let close_by_name = el("关闭", 1160, 8, 1190, 38);
        assert!(
            is_caption_button(&close_by_name, root),
            "根窗偏移屏幕原点时必须仍能识别 name 命中的 caption 按钮"
        );
        // 自绘「设置」在偏移窗口下同样不得误判
        let settings = el("设置", 1134, 31, 1162, 59);
        assert!(!is_caption_button(&settings, root));
        // 基准函数本身：min(right, width) - 200
        assert_eq!(caption_right_edge_baseline(root), 1000);
        assert_eq!(caption_right_edge_baseline(root_rect_1200()), 1000);
    }

    #[test]
    fn test_finalize_keeps_title_bar_toolbar_drops_only_caption() {
        // 用例 4：include_title_bar=false 时 —— 1 caption + 1 个 y=45 自绘按钮 + 1 个普通按钮
        // 断言：结果含后两者（共 2 个）、不含 caption、剔除计数 = 1
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let raw = vec![
            el_with_aid("关闭", "Close", 1160, 8, 1190, 38), // caption → 丢
            el("设置", 1134, 31, 1162, 59),                 // y=45 自绘 → 必须保留
            el("发送", 100, 700, 160, 740),                 // 普通按钮 → 保留
        ];
        let out = finalize_uia_elements(raw, root, false, 80);
        assert_eq!(out.elements.len(), 2, "条带内自绘按钮与普通按钮都必须保留");
        assert_eq!(out.excluded_caption_count, 1, "被剔除的 caption 数量必须回报");
        assert!(
            out.elements.iter().all(|e| e.automation_id != "Close"),
            "caption 按钮不得出现在结果里（黑屏防护）"
        );
        assert_eq!(out.elements[0].name, "设置");
        assert_eq!(out.elements[1].name, "发送");
    }

    #[test]
    fn test_finalize_kept_title_bar_element_flags_in_title_bar() {
        // 用例 5：保留下来的 y<60 元素其 in_title_bar 必须为 true
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let raw = vec![
            el("设置", 1134, 31, 1162, 59), // 帧内 y=31 < 60
            el("发送", 100, 700, 160, 740),
        ];
        let out = finalize_uia_elements(raw, root, false, 80);
        assert!(out.elements[0].in_title_bar, "条带内保留元素必须打 in_title_bar 标记");
        assert!(!out.elements[1].in_title_bar, "普通区域元素不得被误标");
    }

    #[test]
    fn test_finalize_labels_contiguous_after_caption_filter() {
        // 用例 6：过滤掉 caption 后 label 必须 1..N 连续无洞
        let root = RectI32 {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        let raw = vec![
            el_with_aid("最小化", "Minimize", 1100, 8, 1130, 38), // 丢
            el("设置", 1134, 31, 1162, 59),                       // 1
            el_with_aid("关闭", "Close", 1160, 8, 1190, 38),      // 丢
            el("发送", 100, 700, 160, 740),                       // 2
            el("附件", 170, 700, 230, 740),                       // 3
        ];
        let out = finalize_uia_elements(raw, root, false, 80);
        let labels: Vec<u32> = out.elements.iter().map(|e| e.label).collect();
        assert_eq!(labels, vec![1, 2, 3], "label 必须连续无洞");
        assert_eq!(out.excluded_caption_count, 2);
        // include_title_bar=true 时 caption 也返回（排障语义），且计数为 0
        let raw2 = vec![
            el_with_aid("关闭", "Close", 1160, 8, 1190, 38),
            el("设置", 1134, 31, 1162, 59),
        ];
        let out2 = finalize_uia_elements(raw2, root, true, 80);
        assert_eq!(out2.elements.len(), 2, "include_title_bar=true 时 caption 也要返回");
        assert_eq!(out2.excluded_caption_count, 0);
        let labels2: Vec<u32> = out2.elements.iter().map(|e| e.label).collect();
        assert_eq!(labels2, vec![1, 2]);
    }

    #[test]
    fn test_should_keep_offscreen_is_kept_f3() {
        // 过滤 3：offscreen 的元素必须保留（跨屏/滚动列表）—— 只是标记，不丢
        let off = RectI32 {
            left: 10,
            top: 200,
            right: 100,
            bottom: 240,
        };
        assert!(should_keep_uia_element(&off, false, false));
    }

    #[test]
    fn test_finalize_assigns_contiguous_labels() {
        // label 必须是 1..N 连续无洞：模型据此引用元素
        let raw = vec![
            el("A", 10, 100, 60, 130),
            el("B", 70, 100, 120, 130),
            el("C", 130, 100, 180, 130),
        ];
        let out = finalize_uia_elements(raw, root_rect_1200(), false, 80);
        let labels: Vec<u32> = out.elements.iter().map(|e| e.label).collect();
        assert_eq!(labels, vec![1, 2, 3]);
        assert_eq!(out.elements[0].name, "A");
        assert_eq!(out.excluded_caption_count, 0);
    }

    #[test]
    fn test_finalize_skips_title_bar_without_holes() {
        // caption 按钮被剔除后，剩余元素的 label 必须重新连续（不能出现 1,3,4）。
        // 注意：第一个元素现在必须是**真正的 caption 按钮**（旧用例靠 y<60 一刀切，
        // 规则已改为按元素身份判定，故这里显式给 automation_id="Close"）。
        let raw = vec![
            el_with_aid("关闭", "Close", 1160, 10, 1190, 40), // caption → 剔除
            el("tab_explorer", 10, 100, 180, 130),
            el("tab_search", 190, 100, 360, 130),
        ];
        let out = finalize_uia_elements(raw, root_rect_1200(), false, 80);
        assert_eq!(out.elements.len(), 2);
        assert_eq!(out.excluded_caption_count, 1);
        assert_eq!(out.elements[0].label, 1);
        assert_eq!(out.elements[0].name, "tab_explorer");
        assert_eq!(out.elements[1].label, 2);
        assert_eq!(out.elements[1].name, "tab_search");
    }

    #[test]
    fn test_finalize_respects_max_elements_and_clamps() {
        let raw: Vec<UiaElement> = (0..50)
            .map(|i| el("x", 10, 100 + i * 30, 60, 120 + i * 30))
            .collect();
        assert_eq!(
            finalize_uia_elements(raw.clone(), root_rect_1200(), false, 10)
                .elements
                .len(),
            10
        );
        // 上限钳到 UIA_ELEMENT_LIMIT
        assert_eq!(
            finalize_uia_elements(raw, root_rect_1200(), false, 999_999)
                .elements
                .len(),
            50,
            "钳制上限但不得凭空造元素"
        );
        // 0 会被钳成 1（不允许返回空列表装作没有控件）
        let raw2 = vec![el("a", 10, 100, 60, 130), el("b", 70, 100, 120, 130)];
        assert_eq!(
            finalize_uia_elements(raw2, root_rect_1200(), false, 0)
                .elements
                .len(),
            1
        );
    }

    #[test]
    fn test_control_type_name_and_role_mapping() {
        assert_eq!(control_type_name(50000), "Button");
        assert_eq!(control_type_name(50019), "TabItem");
        assert_eq!(control_type_name(50004), "Edit");
        assert_eq!(control_type_name(12345), "Unknown");
        // 归一化角色：模型关心「能不能点」，不关心 40 种细分类
        assert_eq!(normalize_role("Button"), "button");
        assert_eq!(normalize_role("SplitButton"), "button");
        assert_eq!(normalize_role("TabItem"), "tab");
        assert_eq!(normalize_role("MenuItem"), "menuitem");
        assert_eq!(normalize_role("Edit"), "edit");
        assert_eq!(normalize_role("Pane"), "pane");
        assert_eq!(normalize_role("Unknown"), "unknown");
    }

    #[test]
    fn test_name_is_usable_filters_icon_glyph_noise_f4() {
        // 过滤 4：name 为空/字形噪声时降级判为不可用（但不丢元素）
        let mut e = el("", 10, 100, 60, 130);
        assert!(!e.name_is_usable(), "空名不可用于定位");
        e.name = "   ".to_string();
        assert!(!e.name_is_usable());
        e.name = "?".to_string();
        assert!(!e.name_is_usable(), "单个 ? 是图标字形噪声");
        e.name = "????".to_string();
        assert!(!e.name_is_usable());
        e.name = "Search (Ctrl+Shift+F)".to_string();
        assert!(e.name_is_usable());
    }

    #[test]
    fn test_element_json_field_contract() {
        // 字段名即前端/模型契约，改动即破坏性变更
        let e = el("Explorer", 10, 100, 180, 130);
        let v = e.to_json();
        for key in [
            "label",
            "name",
            "control_type",
            "role",
            "automation_id",
            "class_name",
            "bounds",
            "frame_bounds",
            "center",
            "enabled",
            "offscreen",
            "is_invokable",
            "is_keyboard_focusable",
            "depth",
            "in_title_bar",
        ] {
            assert!(v.get(key).is_some(), "缺少字段 {key}");
        }
        assert!(v["bounds"].get("width").is_some());
        assert!(v["center"].get("x").is_some());
    }

    /// 用真实会话里那种「典型 VS Code 元素」构造数据（含长的 name / 空 automation_id）
    fn realistic_el() -> UiaElement {
        let mut e = el("Search (Ctrl+Shift+F)", 448, 239, 496, 287);
        e.label = 42;
        e.control_type = "ControlType.TabItem".to_string();
        e.role = "tab".to_string();
        e.automation_id = String::new();
        e.class_name = String::new();
        e.is_invokable = false; // 真实会话里绝大多数是 false
        e
    }

    #[test]
    fn test_compact_json_is_much_smaller_than_full() {
        // 实测依据：会话 0e7c27ad 中 desktop_snapshot 单次 40,773 字符 / 90 条元素
        // → 单元素 453~561 字符。compact 必须显著更小，否则这个优化没有意义。
        let e = realistic_el();
        let full = serde_json::to_string(&e.to_json()).unwrap();
        let compact = serde_json::to_string(&e.to_json_compact()).unwrap();
        println!(
            "[token] UIA 单元素：full={} 字符, compact={} 字符, 省 {:.1}%",
            full.chars().count(),
            compact.chars().count(),
            (1.0 - compact.chars().count() as f64 / full.chars().count() as f64) * 100.0
        );
        assert!(
            compact.len() < full.len(),
            "compact({}) 必须比 full({}) 小",
            compact.len(),
            full.len()
        );
        assert!(
            compact.len() * 2 < full.len(),
            "compact 至少要省掉一半体积（实际 {} vs {}）",
            compact.len(),
            full.len()
        );
    }

    #[test]
    fn test_compact_json_keeps_model_critical_fields() {
        // label/name/role/center/enabled 是「能选目标 + 能点击 + 知道能不能点」的最小集，
        // 少任何一个模型就得回头再调一次工具。
        let e = realistic_el();
        let v = e.to_json_compact();
        for key in ["label", "name", "role", "center", "enabled"] {
            assert!(v.get(key).is_some(), "compact 缺少必需字段 {key}");
        }
        assert_eq!(v["label"], serde_json::json!(42));
        assert_eq!(v["role"], serde_json::json!("tab"));
        // center 必须与完整版**完全一致** —— 这是 click(label) 的坐标事实来源
        assert_eq!(v["center"], e.to_json()["center"]);
        assert_eq!(v["center"]["x"], serde_json::json!(e.center.x));
        assert_eq!(v["center"]["y"], serde_json::json!(e.center.y));
    }

    #[test]
    fn test_compact_json_emits_flags_only_when_true() {
        // 默认态：三个「异常标记」都不输出（否则 90 条元素各刷 3 个 false）
        let plain = realistic_el();
        let pv = plain.to_json_compact();
        for key in ["offscreen", "is_invokable", "in_title_bar"] {
            assert!(pv.get(key).is_none(), "默认态不该输出 {key}");
        }

        // 异常态：置 true 后必须出现（否则模型会漏掉「坐标不可信 / 标题栏风险」）
        let mut weird = realistic_el();
        weird.offscreen = true;
        weird.is_invokable = true;
        weird.in_title_bar = true;
        let wv = weird.to_json_compact();
        assert_eq!(wv["offscreen"], serde_json::json!(true));
        assert_eq!(wv["is_invokable"], serde_json::json!(true));
        assert_eq!(wv["in_title_bar"], serde_json::json!(true));
    }

    #[test]
    fn test_compact_json_drops_empty_strings_and_full_rects() {
        // 空字符串字段是纯噪点（实测 VS Code/Electron 元素 automation_id 几乎全空）
        let e = realistic_el();
        let v = e.to_json_compact();
        assert!(v.get("automation_id").is_none(), "空 automation_id 不该输出");
        assert!(v.get("class_name").is_none(), "空 class_name 不该输出");
        // 两组 6 字段矩形全部丢掉，只留 center
        assert!(v.get("bounds").is_none(), "compact 不该有 bounds");
        assert!(v.get("frame_bounds").is_none(), "compact 不该有 frame_bounds");
        // 展示型字段（模型不用）也丢掉
        assert!(v.get("depth").is_none());
        assert!(v.get("is_keyboard_focusable").is_none());
        // control_type 与 role 语义重叠 → role 非空时不重复输出
        assert!(v.get("control_type").is_none(), "role 非空时不该重复给 control_type");

        // 非空时仍要保留（抗本地化的锚点）
        let mut with_ids = realistic_el();
        with_ids.automation_id = "workbench.parts.editor".to_string();
        with_ids.class_name = "Chrome_WidgetWin_1".to_string();
        let wv = with_ids.to_json_compact();
        assert_eq!(
            wv["automation_id"],
            serde_json::json!("workbench.parts.editor")
        );
        assert_eq!(wv["class_name"], serde_json::json!("Chrome_WidgetWin_1"));

        // role 为空时用 control_type 兜底
        let mut no_role = realistic_el();
        no_role.role = String::new();
        let nv = no_role.to_json_compact();
        assert_eq!(nv["control_type"], serde_json::json!("ControlType.TabItem"));
    }

    #[test]
    fn test_compact_json_90_elements_volume_estimate() {
        // 估算 90 条元素时的总体积（对应实测 desktop_snapshot 单次 40,773 字符）
        let e = realistic_el();
        let full = serde_json::to_string(&e.to_json()).unwrap();
        let compact = serde_json::to_string(&e.to_json_compact()).unwrap();
        println!(
            "[token] 90 条元素估算：full≈{} 字符, compact≈{} 字符, 省≈{} 字符",
            full.chars().count() * 90,
            compact.chars().count() * 90,
            (full.chars().count() - compact.chars().count()) * 90
        );
        assert!((compact.chars().count() * 90) < (full.chars().count() * 90));
    }

    // ── 选中状态采集与序列化（会话 f965d107：radio 三档按钮无法判断选中） ──
    //
    // 这一组测试锁死的是「三态语义」：键缺失 = 不支持选中；false = 支持但未选中；
    // true = 已选中。任何一条被破坏，模型就会退回「反复截图问哪个高亮」。

    /// 构造 radio 元素（真实场景：策略三档按钮「每次询问 / 允许 / 禁止」）
    fn radio_el(name: &str, label: u32, is_selected: bool) -> UiaElement {
        let mut e = el(name, 680, 320, 708, 356);
        e.label = label;
        e.control_type = "ControlType.RadioButton".to_string();
        e.role = "radio".to_string();
        e.is_selected = Some(is_selected);
        e
    }

    #[test]
    fn test_compact_json_is_selected_true_always_present() {
        // 用例 1：Some(true) → 任何 role 下都必须出现（选中项是决策关键）
        let e = radio_el("允许", 21, true);
        let v = e.to_json_compact();
        assert_eq!(v["is_selected"], serde_json::json!(true));
        // 即便 role 不是四类白名单，true 也必须给
        let mut other = el("Toggle", 10, 100, 60, 130);
        other.role = "listitem".to_string();
        other.is_selected = Some(true);
        assert_eq!(
            other.to_json_compact()["is_selected"],
            serde_json::json!(true),
            "Some(true) 必须无条件输出，否则模型看不出选中的是哪一条"
        );
    }

    #[test]
    fn test_compact_json_is_selected_false_kept_for_mutually_exclusive_roles() {
        // 用例 2（本轮核心）：radio + Some(false) → 仍必须输出 false。
        // 否则三条 radio 里只有选中那条有字段，另外两条「什么都没有」，
        // 模型会以为它们不支持选中 —— 正是 f965d107 的误读根源。
        for role in ["radio", "tab", "menuitem", "checkbox"] {
            let mut e = radio_el("每次询问", 20, false);
            e.role = role.to_string();
            let v = e.to_json_compact();
            assert_eq!(
                v["is_selected"],
                serde_json::json!(false),
                "role={role} 的 Some(false) 必须显式输出（互斥组内 false 是有效信息）"
            );
        }
        // 分组对比：同一组三条 radio，必须恰好一条 true、两条 false
        let group: Vec<UiaElement> = [("每次询问", 20, false), ("允许", 21, true), ("禁止", 22, false)]
            .into_iter()
            .map(|(n, l, sel)| radio_el(n, l, sel))
            .collect();
        let sel_count = group
            .iter()
            .filter(|e| e.to_json_compact()["is_selected"] == serde_json::json!(true))
            .count();
        assert_eq!(sel_count, 1, "三档策略按钮必须能唯一定位选中项");
        assert!(
            group.iter().all(|e| e.to_json_compact().get("is_selected").is_some()),
            "组内每条都必须带 is_selected 字段，否则模型无法对比"
        );
    }

    #[test]
    fn test_compact_json_is_selected_false_omitted_for_other_roles() {
        // 用例 3：text + Some(false) → 不含该键（非互斥选择类角色的 false 是纯噪声）
        let mut e = el("一些说明文字", 10, 100, 300, 130);
        e.role = "text".to_string();
        e.is_selected = Some(false);
        assert!(
            e.to_json_compact().get("is_selected").is_none(),
            "role=text 的 Some(false) 是噪声，不该占字节"
        );
        // pane / edit 同理
        for role in ["pane", "edit", "button", "listitem"] {
            let mut x = el("x", 10, 100, 60, 130);
            x.role = role.to_string();
            x.is_selected = Some(false);
            assert!(
                x.to_json_compact().get("is_selected").is_none(),
                "role={role} 的 Some(false) 应省略"
            );
        }
    }

    #[test]
    fn test_compact_json_is_selected_none_never_present() {
        // 用例 4：None → 任何 role 下都不得出现（缺失 = 不支持选中，不是「未选中」）
        for role in ["radio", "tab", "menuitem", "checkbox", "text", "pane", ""] {
            let mut e = radio_el("x", 1, false);
            e.role = role.to_string();
            e.is_selected = None;
            assert!(
                e.to_json_compact().get("is_selected").is_none(),
                "role=\"{role}\" 的 None 绝不能输出该键"
            );
        }
    }

    #[test]
    fn test_compact_json_toggle_state_three_states() {
        // 用例 5：toggle_state 的三种取值都要正确序列化；None 时不出现
        for s in ["On", "Off", "Indeterminate"] {
            let mut e = el("启用同步", 10, 100, 60, 130);
            e.toggle_state = Some(s.to_string());
            assert_eq!(
                e.to_json_compact()["toggle_state"],
                serde_json::json!(s),
                "toggle_state={s} 必须原样输出"
            );
        }
        let plain = el("普通按钮", 10, 100, 60, 130);
        assert!(
            plain.to_json_compact().get("toggle_state").is_none(),
            "None 时不得输出 toggle_state（零体积）"
        );
    }

    #[test]
    fn test_full_json_selection_fields_always_present_with_null() {
        // 用例 6：full 模式两个字段恒在，None → null（排查时要能区分「不支持」与「没采集」）
        let e = el("Explorer", 10, 100, 180, 130);
        assert_eq!(e.is_selected, None);
        let v = e.to_json();
        let sel = v.get("is_selected").expect("full 模式必须含 is_selected");
        assert!(sel.is_null(), "None 在 full 模式下必须是 null，实际 {sel}");
        let ts = v.get("toggle_state").expect("full 模式必须含 toggle_state");
        assert!(ts.is_null(), "None 在 full 模式下必须是 null，实际 {ts}");

        // Some 值在 full 模式下也正确
        let mut on = el("启用", 10, 100, 60, 130);
        on.is_selected = Some(true);
        on.toggle_state = Some("On".to_string());
        let ov = on.to_json();
        assert_eq!(ov["is_selected"], serde_json::json!(true));
        assert_eq!(ov["toggle_state"], serde_json::json!("On"));
    }

    #[test]
    fn test_toggle_state_name_maps_three_states() {
        // ToggleState 是 const（不是 enum），必须用 == 比较；用 match 会退化成绑定模式。
        use windows::Win32::UI::Accessibility::ToggleState;
        assert_eq!(toggle_state_name(ToggleState_On), "On");
        assert_eq!(toggle_state_name(ToggleState_Off), "Off");
        assert_eq!(
            toggle_state_name(ToggleState(2)),
            "Indeterminate",
            "ToggleState_Indeterminate = 2"
        );
        // 越界值绝不猜「开/关」，一律按不确定
        assert_eq!(toggle_state_name(ToggleState(99)), "Indeterminate");
    }

    #[test]
    fn test_compact_json_selection_fields_zero_volume_when_unsupported() {
        // 体积守护：不支持选中语义的普通元素，compact 输出与「没有这两个字段之前」完全一致
        let e = realistic_el(); // tab 但 is_selected=None
        let json = serde_json::to_string(&e.to_json_compact()).unwrap();
        assert!(!json.contains("is_selected"), "不支持选中的元素不得占字节: {json}");
        assert!(!json.contains("toggle_state"), "不支持 toggle 的元素不得占字节: {json}");
    }

    #[test]
    fn test_snapshot_cache_rejects_expired_without_touching_win32() {
        // 过期检查必须在触碰任何 Win32 之前就拒绝（不能先调用 GetWindowRect）
        let snap = UiaSnapshotCache {
            elements: vec![el("A", 10, 100, 60, 130)],
            // 用一个「很早以前」的时刻模拟过期
            captured_at: std::time::Instant::now()
                .checked_sub(UIA_SNAPSHOT_MAX_AGE + Duration::from_secs(5))
                .unwrap_or_else(std::time::Instant::now),
            root_rect: RectI32 {
                left: 100,
                top: 200,
                right: 1100,
                bottom: 900,
            },
            root_hwnd: 0x1234,
            inject_target_hwnd: 0x5678,
            descendant_count: 400,
            named_count: 189,
            a11y_forced: true,
        };
        let err = snap.validate_now(None, None).unwrap_err();
        assert!(
            err.contains("过期") || err.contains("不可用"),
            "过期快照必须被拒绝且给出补救动作: {err}"
        );
        assert!(
            err.contains("desktop_snapshot"),
            "报错必须指示「重新调用 desktop_snapshot」: {err}"
        );
    }

    #[test]
    fn test_snapshot_cache_find_and_label_range() {
        let mut a = el("A", 10, 100, 60, 130);
        a.label = 1;
        let mut b = el("B", 70, 100, 120, 130);
        b.label = 2;
        let snap = UiaSnapshotCache {
            elements: vec![a, b],
            captured_at: std::time::Instant::now(),
            root_rect: RectI32::default(),
            root_hwnd: 1,
            inject_target_hwnd: 2,
            descendant_count: 4,
            named_count: 2,
            a11y_forced: true,
        };
        assert_eq!(snap.find(1).map(|e| e.name.as_str()), Some("A"));
        assert_eq!(snap.find(2).map(|e| e.name.as_str()), Some("B"));
        assert!(snap.find(3).is_none());
        assert_eq!(snap.label_range_hint(), "本次快照可用 label 范围：1..=2");
    }

    // ── label 来源 / 绑定语义（真实会话 0e7c27ad 的静默打偏） ────────────

    #[test]
    fn test_label_source_binding_semantics() {
        // 只有 region 缩窄列表的 label 不可用于 click 绑定
        assert!(LabelSource::Snapshot.labels_are_bound());
        assert!(LabelSource::ScreenshotFull.labels_are_bound());
        assert!(!LabelSource::ScreenshotRegion.labels_are_bound());
        // 三种来源都要有可读名字（会进返回体，不能是空串）
        for s in [
            LabelSource::Snapshot,
            LabelSource::ScreenshotFull,
            LabelSource::ScreenshotRegion,
        ] {
            assert!(!s.as_str().is_empty());
        }
    }

    #[test]
    fn test_label_listing_covers_range_and_unbound() {
        let l = LabelListing::new(LabelSource::ScreenshotRegion, 12);
        // 1..=12 被覆盖，0 与 13 不覆盖
        assert!(l.covers(1));
        assert!(l.covers(12));
        assert!(!l.covers(0));
        assert!(!l.covers(13));
        // region 列表一律 unbound —— 这正是 0e7c27ad 里 label 8 静默打偏的原因
        assert!(l.unbound());
        assert_eq!(l.count, 12);

        let full = LabelListing::new(LabelSource::Snapshot, 40);
        assert!(!full.unbound());
    }

    #[test]
    fn test_unbound_warning_carries_action_and_hit_name() {
        // 告警必须同时给出：来源、列表规模、实际命中元素名、补救动作
        let l = LabelListing::new(LabelSource::ScreenshotRegion, 12);
        let w = l.unbound_warning(8, "选择图片");
        assert!(w.contains("label=8"), "必须回显 label: {w}");
        assert!(w.contains("12"), "必须给出列表条目数: {w}");
        assert!(w.contains("选择图片"), "必须给出实际命中的元素名: {w}");
        assert!(
            w.contains("desktop_snapshot"),
            "必须给出补救动作（重新 snapshot 绑定）: {w}"
        );
        assert!(
            w.contains("region"),
            "必须点明来源是带 region 的列表: {w}"
        );
    }

    #[test]
    fn test_label_semantics_text_differs_by_scope() {
        let scoped = label_semantics_text(true);
        let full = label_semantics_text(false);
        assert_ne!(scoped, full);
        // 两者都必须说清「不是稳定 ID」（这是模型误用的根因）
        assert!(scoped.contains("不是稳定 ID"), "scoped 文案缺语义说明: {scoped}");
        assert!(full.contains("不是稳定 ID"), "全量文案缺语义说明: {full}");
        // scoped 必须明确「不能直接用于 click」
        assert!(scoped.contains("不能") && scoped.contains("click"), "scoped 文案未禁止直接点: {scoped}");
        // 全量必须说明它已绑定
        assert!(full.contains("绑定"), "全量文案未说明已绑定: {full}");
    }

    #[test]
    fn test_snapshot_soft_age_is_half_ttl() {
        // 提醒阈值必须严格小于硬 TTL，否则等于没有提醒（0e7c27ad 里 23.5s 静默打偏）
        assert!(UIA_SNAPSHOT_SOFT_AGE < UIA_SNAPSHOT_MAX_AGE);
        assert_eq!(UIA_SNAPSHOT_SOFT_AGE.as_secs() * 2, UIA_SNAPSHOT_MAX_AGE.as_secs());
    }

    // ── 落点取证（element_from_point / HitElement） ─────────────────

    #[test]
    fn test_element_from_point_off_screen_returns_none_without_panic() {
        // 验收要求：拿不到元素必须返回 None（不是 Err、更不是 panic）。
        // (-10000,-10000) 落在虚拟屏幕之外，任何真实桌面上都不可能有元素。
        let hit = element_from_point(-10000, -10000);
        assert!(
            hit.is_none(),
            "屏幕外坐标必须返回 None（无控件是正常信息）；实际: {hit:?}"
        );
    }

    #[test]
    fn test_hit_element_json_contract() {
        // 回执字段名是模型依赖的契约，改名即破坏性变更
        let h = HitElement {
            name: "发送".to_string(),
            role: "button".to_string(),
            enabled: false,
        };
        let v = h.to_json();
        assert_eq!(v["name"], serde_json::json!("发送"));
        assert_eq!(v["role"], serde_json::json!("button"));
        assert_eq!(v["enabled"], serde_json::json!(false));
    }

    #[test]
    fn test_hit_element_equality_tracks_enabled() {
        // enabled 是四档判定里唯一的「禁用」证据，必须参与相等性（防止将来误删字段）
        let a = HitElement {
            name: "发送".to_string(),
            role: "button".to_string(),
            enabled: false,
        };
        let mut b = a.clone();
        assert_eq!(a, b);
        b.enabled = true;
        assert_ne!(a, b, "enabled 必须影响 HitElement 的相等性");
    }

    // ── 真实 Win32 集成测试骨架 ────────────────────────────────

    #[test]
    #[ignore = "需要真实隐藏桌面会话与目标进程，CI 不跑"]
    fn it_probe_real_window() {
        // 跑法：cargo test --lib desktop::probe -- --ignored --nocapture
        // 需要先把 HIDDEN_DESKTOP_PID / HWND 换成真实值
        let pid: u32 = std::env::var("DESKTOP_FIXTURE_PID")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let raw: usize = std::env::var("DESKTOP_FIXTURE_HWND")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if pid == 0 || raw == 0 {
            eprintln!("未提供 DESKTOP_FIXTURE_PID / DESKTOP_FIXTURE_HWND，跳过");
            return;
        }
        let cap = probe_plain(pid, HWND(raw as *mut core::ffi::c_void)).expect("探测失败");
        eprintln!("{:#?}", cap.to_json());
        let strat = recommend_strategy(&cap);
        eprintln!("{strat:#?}");
    }
}
