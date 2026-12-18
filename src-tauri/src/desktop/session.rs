//! # 会话层：`session_key → DesktopSession` 的注册与生命周期
//!
//! ## 为什么用 `parking_lot::Mutex<HashMap<..>>` 而不是 async RwLock
//! 本域的全部操作都是**同步 Win32 调用**（`CreateDesktopW` / `CreateProcessW` /
//! `PrintWindow` / `PostMessage`），没有一个可 await 的点。用 `tokio::sync` 的锁
//! 只会强迫所有调用方 await，而收益为零；`parking_lot` 的互斥锁没有 poisoned 语义，
//! 从类型层面根除「一次 panic 污染全局锁 → 后续全部闪退」的放大链（与 Cargo.toml 注释一致）。
//!
//! ## 为什么不把会话做成 `Arc<Mutex<..>>` 而是 `Arc<DesktopSession>`
//! `DesktopSession` 内部**可变的部分只有「能力矩阵/噪声底缓存」**（各自一把小锁），
//! 结构性字段（桌面句柄/进程/窗口）在生命周期内不变。把整对象放锁外可以让
//! 「读能力矩阵」与「抓图」并发进行，不必排队。
//!
//! ## SAFETY：为什么 `DesktopSession` 可以 `Send`/`Sync`
//! 与 `hidden_desktop` 模块文档给出的结论一致：`HDESK` / `HANDLE` / `HWND` 都是
//! **内核对象句柄值**，Win32 允许跨线程投递消息、查询状态与枚举；
//! 线程归属只影响「谁创建/销毁窗口」，不影响本域做的任何操作。
//! 可变操作（关闭）只在 [`DesktopManager::close`] 内发生，且 `HashMap::remove`
//! 保证同一会话不会被并发关闭两次。

#![cfg(windows)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowTextW, IsWindowVisible};

use super::adapter::{adapter_name_for, global_adapters};
use super::diag;
use super::hidden_desktop::{HiddenDesktop, SpawnedProcess};
use super::inject::measure_sham_baseline;
use super::probe::{self, Capability, ProbeOpts};

/// 默认会话键（与 browser 域同风格：所有工具都可在无 host 上下文时命中它）。
pub const DEFAULT_SESSION_KEY: &str = "default_desktop_session";

/// 「本次说明是否需要全量返回」的**纯判定**（无锁、无 Win32，可穷举单测）。
///
/// 语义：`prev` 为上次返回过的指纹（`None` = 首次），`cur` 为本次指纹。
/// 只有「与上次完全相同」才返回 `false`（发短文）——其余一律发全量长文。
/// 这条不对称是刻意的：**多花一次长文的 token，远好于模型读不到新语义**。
pub fn note_sig_changed(prev: Option<&str>, cur: &str) -> bool {
    prev != Some(cur)
}

/// 「本次 `desktop_snapshot` 的元素说明（detail_note / coordinate_note）是否需要全量返回」的**纯判定**。
///
/// 与 [`note_sig_changed`] 完全同构（同一把尺子，避免两条路径各自漂移）：
/// `prev` 为上次返回过的说明指纹（`None` = 首次），`cur` 为本次指纹；
/// 只有「与上次完全相同」才返回 `false`（省略说明）——其余一律发全量。
///
/// ## 为什么按指纹而不是「发过一次就永远省」
/// 模型在两个模式间来回切换（`compact` → `full` → `compact`）时，
/// 每次切换都必须重新拿到对应模式的说明（compact 说「没有 bounds」、
/// full 说「bounds 是屏幕坐标」），否则它会拿上一模式的语义去解读本模式的字段 —— 那正是
/// 「坐标静默打偏」的成因。指纹随模式变化，因此切换必然重新发全量。
///
/// 注意：**`label_semantics` 不走这条去重**（见 api.rs 的护栏注释）。
pub fn element_detail_sig_changed(prev: Option<&str>, cur: &str) -> bool {
    prev != Some(cur)
}

/// 一个隐藏桌面会话。
pub struct DesktopSession {
    /// 会话键（工具入参与前端面板都以它为准）
    pub key: String,
    /// 隐藏桌面对象（Drop 时 CloseDesktop；**必须先杀进程再关桌面**，顺序由本结构的字段声明顺序保证）
    desktop: HiddenDesktop,
    /// 跑在该桌面上的进程（Drop 时关 Job → KILL_ON_JOB_CLOSE → 进程树被终止）
    spawned: SpawnedProcess,
    /// 启动时实际附加的 CDP 端口（**键盘可用性的唯一事实来源**）
    cdp_port: Option<u16>,
    /// 启动的可执行文件（诊断用）
    exe: PathBuf,
    /// 启动时间（用于报告会话年龄）
    created_at: Instant,
    /// 目标根窗口句柄（启动后探测得到；`None` = 启动完成但没有窗口）
    hwnd: Option<HWND>,
    /// 能力矩阵缓存（探测结果；可变）
    capability: Mutex<Option<Capability>>,
    /// 噪声底缓存（`measure_sham_baseline` 的结果；按需测得，不预跑）
    sham_baseline: Mutex<Option<f64>>,
    /// 最近一次 UIA 元素快照（供 `click(label)` 引用；可变）
    uia_snapshot: Mutex<Option<probe::UiaSnapshotCache>>,
    /// 最近一次**返回给模型**的元素列表元信息（来源 + 条目数；用于识别
    /// 「label 来自 region 缩窄列表」这类未绑定点击；可变）
    last_listing: Mutex<Option<probe::LabelListing>>,
    /// 最近一次 `desktop_snapshot` 返回给模型的**元素说明指纹**（`element_detail` 模式）。
    ///
    /// 用途：`detail_note`(230 字符) + `coordinate_note`(159 字符) 是**逐次完全相同**的
    /// 样板长文，实测每次调用固定 389 字符。指纹没变（模式没变）时只回一行短提示。
    /// **`label_semantics` 不走此去重**（护栏）。
    last_element_detail: Mutex<Option<String>>,
    /// 最近一次 `desktop_batch` 实际返回过的说明指纹（verdict 集合；可变）。
    ///
    /// 用途：那段「click 的 effective=true 只代表画面变了…」的固定长文实测累计
    /// 9,509 字符/会话（cb6fcc1d），是当前最大的 token 黑洞。指纹没变时只回一行短提示。
    last_batch_note_sig: Mutex<Option<String>>,
    /// 本次启动是否附加了 `--force-renderer-accessibility`（启动期事实，之后不变）
    a11y_forced: bool,
}

// SAFETY: 见模块文档 —— 句柄值跨线程使用是 Win32 允许的；可变字段均由 Mutex 保护。
unsafe impl Send for DesktopSession {}
// SAFETY: 同上。共享引用只用于读取结构字段与加锁读取缓存，不含数据竞争。
unsafe impl Sync for DesktopSession {}

// ──────────────────── 根窗口选取（纯逻辑，可穷举单测） ────────────────────

/// 候选顶层窗口的**可度量事实**（纯数据，便于脱离 Win32 单测选窗算法）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootCandidate {
    pub hwnd: usize,
    pub pid: u32,
    /// 窗口矩形宽（像素）
    pub width: i32,
    /// 窗口矩形高（像素）
    pub height: i32,
    /// 窗口标题长度（字符数；0 = 无标题）
    pub title_chars: usize,
    /// 是否 `IsWindowVisible`（见 [`pick_root_window`] 的可见性优先规则）
    pub visible: bool,
}

/// 可作为「根窗口」的最小边长。
///
/// 依据（**真实踩坑，不是估算**）：隐藏桌面上会先冒出 `Touch Tooltip Window`
/// 这类 0×0 的辅助窗口。若把「枚举到的第一个窗口」当根窗口，
/// 后续 `PrintWindow` 会因尺寸 0 直接失败，表现为「启动成功但一张图都抓不到」，
/// 而错误信息（窗口尺寸为 0）与真实原因（选错窗口）相隔很远，极难排障。
/// 取 100px 是因为工具提示/IME 候选框/阴影窗口都远小于此，而任何真实应用主窗都远大于此。
pub const MIN_ROOT_WINDOW_EDGE: i32 = 100;

/// 从隐藏桌面的顶层窗口里选出**真正的应用主窗**（纯逻辑，可单测）。
///
/// 规则（按优先级）：
/// 1. 排除任一维 ≤0 的窗口（tooltip / 阴影 / 尚未布局的窗口）；
/// 2. 排除边长小于 [`MIN_ROOT_WINDOW_EDGE`] 的窗口（工具提示、IME 候选框）；
/// 3. **优先可见窗口**（`visible == true`），仅当无任何可见候选时才考虑不可见窗口；
/// 4. 在**目标进程自己的**窗口里取面积最大者（主窗通常最大）；
/// 5. 若目标进程没有合格窗口（启动器/子进程建窗），在其余窗口里取面积最大者；
/// 6. 全都不合格 → `None`（调用方必须如实报错，**不能退回第一个窗口**）。
///
/// ## ⚠️ 为什么必须看 `visible`（真实阻断级缺陷，2026-12-16 端到端实测发现）
/// Chromium/Electron 进程常驻一个 **不可见** 的 `Chrome_WidgetWin_0`（1440×759，从不绘制），
/// 它的面积**大于**真正在渲染的 `Chrome_WidgetWin_1`（1024×768）。
/// 旧规则「只看面积」会选中这个不绘制的窗口，于是：
/// - `PrintWindow` 整帧保持 sentinel → 抓图门禁判 `Blank`；
/// - `sham_baseline()` 失败 → 任何 `do_click()` 直接 Err；
/// - 结果：**所有鼠标点击功能与截图全链不可用**，且报错信息（抓图空白）与真实原因（选错窗口）相隔极远。
/// 因此可见性优先级必须高于面积。
pub fn pick_root_window(cands: &[RootCandidate], target_pid: u32) -> Option<usize> {
    let usable = |c: &RootCandidate| {
        c.width >= MIN_ROOT_WINDOW_EDGE
            && c.height >= MIN_ROOT_WINDOW_EDGE
            && c.hwnd != 0
    };
    let area = |c: &RootCandidate| (c.width as i64) * (c.height as i64);

    // 面积最大者（同面积时按 hwnd 稳定排序，避免枚举顺序抖动导致选窗不稳定）
    let best_of = |iter: &mut dyn Iterator<Item = &RootCandidate>| -> Option<usize> {
        let mut best: Option<&RootCandidate> = None;
        for c in iter {
            if !usable(c) {
                continue;
            }
            match best {
                None => best = Some(c),
                Some(b) => {
                    let (ca, ba) = (area(c), area(b));
                    if ca > ba || (ca == ba && c.hwnd < b.hwnd) {
                        best = Some(c);
                    }
                }
            }
        }
        best.map(|c| c.hwnd)
    };

    // 逐级放宽：①目标进程的可见窗口 → ②任意可见窗口 → ③目标进程的不可见窗口 → ④任意不可见窗口。
    // 「可见优先」是硬规则：不可见窗口即便面积最大也排在最后，见函数文档的 F-01 说明。
    if let Some(h) = best_of(&mut cands.iter().filter(|c| c.pid == target_pid && c.visible)) {
        return Some(h);
    }
    if let Some(h) = best_of(&mut cands.iter().filter(|c| c.visible)) {
        return Some(h);
    }
    if let Some(h) = best_of(&mut cands.iter().filter(|c| c.pid == target_pid)) {
        return Some(h);
    }
    best_of(&mut cands.iter())
}

/// 把隐藏桌面枚举结果转成可度量的候选（含真实窗口矩形）。
fn to_root_candidates(
    wins: &[super::hidden_desktop::WindowInfo],
) -> Vec<RootCandidate> {
    wins.iter()
        .map(|w| {
            let mut rect = RECT::default();
            // SAFETY: rect 是栈上有效 RECT；句柄失效时返回 Err，按 0 尺寸处理。
            let ok = unsafe { GetWindowRect(w.hwnd, &mut rect) }.is_ok();
            let (width, height) = if ok {
                (rect.right - rect.left, rect.bottom - rect.top)
            } else {
                (0, 0)
            };
            let mut buf = [0u16; 256];
            // SAFETY: buf 有效可写；GetWindowTextW 只写入不超过 len 个宽字符。
            let n = unsafe { GetWindowTextW(w.hwnd, &mut buf) };
            // 可见性必须取真实值：Chromium 系常驻不可见的 Chrome_WidgetWin_0 且面积更大，
            // 只看面积会选中它，导致抓图恒 Blank、点击全链失效（F-01）。
            // SAFETY: IsWindowVisible 只读查询，句柄失效时返回 FALSE，无副作用。
            let visible = unsafe { IsWindowVisible(w.hwnd) }.as_bool();
            RootCandidate {
                hwnd: w.hwnd.0 as usize,
                pid: w.pid,
                width,
                height,
                title_chars: n.max(0) as usize,
                visible,
            }
        })
        .collect()
}

/// 启动参数（`desktop_launch` 工具解析后传入）。
pub struct LaunchSpec {
    /// 会话键
    pub key: String,
    /// 可执行文件完整路径
    pub exe: PathBuf,
    /// 基础命令行参数（**不含** CDP 参数；CDP 由适配层的 plan_launch 统一追加）
    pub args: Vec<String>,
    /// 工作目录
    pub cwd: Option<PathBuf>,
    /// 额外环境变量
    pub env: Vec<(String, String)>,
    /// 期望附加的 CDP 端口（None = 不附加 → 键盘必然不可用）
    pub cdp_port: Option<u16>,
    /// 是否希望强制开启目标的可访问性树（默认 true；仅对 Chromium 系真正生效）
    pub want_a11y: bool,
    /// 等待首个窗口出现的超时
    pub window_timeout_ms: u64,
}

impl DesktopSession {
    /// 在隐藏桌面上启动一个会话。
    ///
    /// 顺序**不可调整**，每一步都是防假 PASS 的一环：
    /// 1. `create` 唯一名桌面 —— 避免 `CreateDesktopW` 同名「打开」别人的脏桌面；
    /// 2. `assert_clean` 启动前污染断言 —— 桌面必须 0 窗口（否则后续「无泄漏」结论不成立）；
    /// 3. `plan_launch`（适配层）决定命令行 —— CDP 端口只能在此刻确定；
    /// 4. `spawn_on_desktop` —— CreateProcessW(lpDesktop) + Job Object；
    /// 5. `assert_no_leak_to_main_desktop` 启动后反向断言 —— 窗口**不得**出现在主桌面；
    /// 6. `wait_for_any_window` 轮询等首窗 —— 不能用 WaitForInputIdle（自绘应用会提前返回）。
    pub fn launch(spec: LaunchSpec) -> Result<Self, String> {
        if spec.exe.as_os_str().is_empty() {
            return Err("启动失败：exe 路径为空（请传目标程序的完整路径）".to_string());
        }
        if !spec.exe.is_file() {
            return Err(format!(
                "启动失败：exe 不存在或不是文件 —— {}",
                spec.exe.display()
            ));
        }

        // 1. 唯一桌面名：时间戳 + pid 已足以避免碰撞（同名会「打开」而非新建）
        let desktop_name = format!(
            "harness-desk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let desktop = HiddenDesktop::create(&desktop_name)?;

        // 2. 启动前污染断言
        desktop.assert_clean()?;

        // 3. 适配层决定命令行
        let plan = global_adapters().plan_launch(
            &spec.exe,
            &spec.args,
            spec.cdp_port,
            spec.want_a11y,
        );
        for note in &plan.notes {
            diag::log("desktop.launch", format!("适配层提示: {note}"));
        }

        // 4. 启动（CreateProcessW + Job Object）
        let env = if spec.env.is_empty() {
            None
        } else {
            Some(spec.env.as_slice())
        };
        let spawned = desktop.spawn_on_desktop(
            &spec.exe,
            &plan.args,
            spec.cwd.as_deref(),
            env,
        )?;

        // 5. 启动后反向断言（泄漏到主桌面 = lpDesktop 未生效，必须立即失败）
        if let Err(e) = HiddenDesktop::assert_no_leak_to_main_desktop(spawned.pid) {
            let _ = spawned.terminate();
            return Err(e);
        }

        // 6. 等首窗（`wait_for_any_window` 只要「有窗口」就返回，因此**不能**直接取
        //    第一个 —— 隐藏桌面会先冒出 0×0 的 Touch Tooltip Window，选错就抓不到图）。
        let windows = desktop.wait_for_any_window(spec.window_timeout_ms.max(500), 100)?;
        let cands = to_root_candidates(&windows);
        let hwnd = match pick_root_window(&cands, spawned.pid) {
            Some(h) => Some(HWND(h as *mut core::ffi::c_void)),
            None => {
                diag::log(
                    "desktop.launch",
                    format!(
                        "启动后 {}ms 内未出现**可用**顶层窗口（枚举到 {} 个窗口但都过小/无尺寸）。\
                         隐藏桌面常见的 0×0 tooltip 窗口不算主窗；窗口可能延迟创建，后续 resolve_hwnd 会再取。",
                        spec.window_timeout_ms,
                        windows.len()
                    ),
                );
                None
            }
        };

        Ok(Self {
            key: spec.key,
            desktop,
            spawned,
            cdp_port: plan.cdp_port,
            exe: spec.exe,
            created_at: Instant::now(),
            hwnd,
            capability: Mutex::new(None),
            sham_baseline: Mutex::new(None),
            uia_snapshot: Mutex::new(None),
            last_listing: Mutex::new(None),
            last_element_detail: Mutex::new(None),
            last_batch_note_sig: Mutex::new(None),
            a11y_forced: plan.a11y_forced,
        })
    }

    /// 进程是否仍在运行
    pub fn is_alive(&self) -> bool {
        self.spawned.is_alive()
    }

    /// 隐藏桌面上当前的全部顶层窗口（供 snapshot 与「等窗口出现」使用）
    pub fn list_windows(&self) -> Result<Vec<super::hidden_desktop::WindowInfo>, String> {
        self.desktop.list_windows()
    }

    /// 解析当前可用的根窗口句柄。
    ///
    /// 为什么是 `&self` 且**不缓存新值**：会话以 `Arc<DesktopSession>` 形式被多线程共享，
    /// 拿不到 `&mut self`；把 `hwnd` 塞进 Mutex 只为省一次 `EnumDesktopWindows` 不划算。
    /// 代价可接受：只有「启动时没等到窗口 / 原句柄失效」时才需要重新枚举，属于少数路径。
    ///
    /// ## ⚠️ 缓存命中也要复核可见性（F-01 残留时序竞争，2026-12-17 实测定位）
    /// 启动瞬间存在时序竞争：`launch()` 枚举时，真正的渲染窗 `Chrome_WidgetWin_1`
    /// 可能**尚未出现或尚未可见**，而不可见的 `Chrome_WidgetWin_0`（面积更大）已在。
    /// 此时选中的是 `_0` 并被缓存；后续 `resolve_hwnd()` 只校验 `is_window_alive` 就短路返回，
    /// 于是**整个会话生命周期都抓错窗** → `PrintWindow` 整帧 sentinel → 门禁 Blank
    /// → `sham_baseline()` 失败 → 所有点击 Err。
    ///
    /// 实测频率：3 次运行中 1 次命中（约 1/3），属间歇性阻断级缺陷。
    /// 因此缓存命中时追加一次可见性复核：若缓存窗**不可见**，而桌面上已存在**可见**候选，
    /// 则丢弃缓存重新选窗。这样既保留「缓存省枚举」的收益，又不会被启动瞬间的坏选择锁死。
    pub fn resolve_hwnd(&self) -> Option<HWND> {
        if let Some(h) = self.hwnd {
            if super::hidden_desktop::is_window_alive(h) {
                // 缓存句柄仍存活，但它可能是在「渲染窗还没出来」时选中的不可见辅助窗。
                // SAFETY: IsWindowVisible 只读查询，无副作用。
                let cached_visible = unsafe { IsWindowVisible(h) }.as_bool();
                if cached_visible {
                    return Some(h);
                }
                // 缓存窗不可见：只有当桌面上确实存在可见候选时才重选，
                // 否则「刚启动尚未首帧」的正常时序会被反复重选拖慢（且结果相同）。
                if let Ok(wins) = self.desktop.list_windows() {
                    let cands = to_root_candidates(&wins);
                    if cands.iter().any(|c| c.visible) {
                        if let Some(better) = pick_root_window(&cands, self.spawned.pid) {
                            if better != h.0 as usize {
                                diag::log(
                                    "desktop.session",
                                    format!(
                                        "会话 {} 缓存窗口 {} 不可见且存在可见候选，改用 {}（F-01 时序竞争修复）",
                                        self.key, h.0 as usize, better
                                    ),
                                );
                                return Some(HWND(better as *mut core::ffi::c_void));
                            }
                        }
                    }
                }
                return Some(h);
            }
            diag::log(
                "desktop.session",
                format!("会话 {} 的窗口句柄已失效，重新枚举隐藏桌面", self.key),
            );
        }
        // 复用同一套选窗规则：重新枚举时同样要排除 0×0 tooltip 之类窗口，
        // 否则「刷新一次就抓不到图」会成为间歇性故障（比稳定失败更难查）。
        let wins = self.desktop.list_windows().ok()?;
        let cands = to_root_candidates(&wins);
        pick_root_window(&cands, self.spawned.pid).map(|h| HWND(h as *mut core::ffi::c_void))
    }

    pub fn pid(&self) -> u32 {
        self.spawned.pid
    }

    pub fn desktop_name(&self) -> &str {
        self.desktop.name()
    }

    pub fn hwnd(&self) -> Option<HWND> {
        self.resolve_hwnd()
    }

    pub fn cdp_port(&self) -> Option<u16> {
        self.cdp_port
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// 取窗口标题（跨进程只能可靠拿到顶层窗口标题，控件文本拿不到 —— 这是 Win32 语义，不是缺陷）
    pub fn window_title(&self) -> String {
        let Some(hwnd) = self.resolve_hwnd() else {
            return "(无窗口)".to_string();
        };
        let mut buf = [0u16; 512];
        // SAFETY: buf 是有效可写缓冲，GetWindowTextW 只写入不超过 len 个宽字符。
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if n <= 0 {
            return "(无标题)".to_string();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }

    /// 重新探测能力矩阵并刷新缓存。
    ///
    /// `skip_cache=true` 用于「注入回执率变化后必须重算」的场景（探测层的缓存键
    /// 不含回执率，命中缓存时会回填实时回执率，但 `cursor_pos_guarded` 的推断
    /// 在缓存路径上不会被重新计算，故需要显式重探）。
    pub fn refresh_capability(&self, skip_cache: bool) -> Result<Capability, String> {
        let Some(hwnd) = self.resolve_hwnd() else {
            return Err(format!(
                "会话 {} 尚未取得目标窗口句柄（启动后可能没有建窗），无法探测能力矩阵",
                self.key
            ));
        };
        let opts = ProbeOpts {
            cdp_port: self.cdp_port,
            skip_cache,
        };
        let cap = probe::probe(self.pid(), hwnd, &opts)?;
        *self.capability.lock() = Some(cap.clone());
        Ok(cap)
    }

    /// 取能力矩阵（缓存优先；缺失时现场探测一次）。
    pub fn capability(&self) -> Result<Capability, String> {
        if let Some(c) = self.capability.lock().clone() {
            return Ok(c);
        }
        self.refresh_capability(false)
    }

    /// 注入靶点句柄（必须来自探测层，**绝不默认根窗口**）
    pub fn inject_target_hwnd(&self) -> Result<HWND, String> {
        Ok(self.capability()?.inject_target.hwnd())
    }

    /// 噪声底（首次调用时实测一次并缓存）。
    ///
    /// 为什么必须实测而不是用默认 0.30%：噪声底是**环境相关**量（分辨率/抗锯齿/动画），
    /// 用错了会让回执判定在 VM 上恒为 Inconclusive 或在真实机器上误报成功。
    pub fn sham_baseline(&self) -> Result<f64, String> {
        if let Some(v) = *self.sham_baseline.lock() {
            return Ok(v);
        }
        let target = self.inject_target_hwnd()?;
        let v = measure_sham_baseline(target, 2).map_err(|e| e.to_string())?;
        *self.sham_baseline.lock() = Some(v);
        Ok(v)
    }

    /// 覆盖噪声底（显式让上层用「已知的」噪声底，测试与验收时用）
    pub fn set_sham_baseline(&self, v: f64) {
        *self.sham_baseline.lock() = Some(v);
    }

    /// 清空噪声底缓存（下次点击会重新实测）。
    ///
    /// 为什么需要它：噪声底是**环境相关**量（DPI/动画/输入框光标），
    /// 界面状态变了以后旧值会失真；`desktop_abort` 负责在「判定可能被污染」时清掉它。
    pub fn reset_sham_baseline(&self) {
        *self.sham_baseline.lock() = None;
    }

    /// 清空能力矩阵缓存（下次读取会重新探测）。
    pub fn reset_capability(&self) {
        *self.capability.lock() = None;
    }

    /// 本次启动是否附加了 `--force-renderer-accessibility`。
    ///
    /// 这是**启动期事实**，之后不会变化（该 flag 无法事后挂载）：
    /// 返回 false 意味着 UIA 元素枚举大概率只能看到外壳节点，调用方必须据此
    /// 提示模型「重新用 a11y:true 启动」，而不是假装界面没有控件。
    pub fn a11y_forced(&self) -> bool {
        self.a11y_forced
    }

    /// 写入最近一次 UIA 元素快照（供 `click(label)` 引用）。
    pub fn set_uia_snapshot(&self, snap: probe::UiaSnapshotCache) {
        *self.uia_snapshot.lock() = Some(snap);
    }

    /// 读取 UIA 元素快照并校验是否仍然可信。
    ///
    /// ## 为什么必须做 stale 检测（而不是直接用缓存里的坐标）
    /// 快照只是一次**时间切片**：用户/模型在两次调用之间可能已经点开了菜单、
    /// 滚动了列表、切了标签页 —— 此时元素 rect 已经指向别处。拿旧 rect 去点，
    /// 命中率不可控，最坏情况会点到标题栏的关闭按钮（实测过：首轮误点导致 100% 黑屏）。
    ///
    /// 因此三条都要校验，任一条不满足即拒绝：
    /// 1. 快照年龄 ≤ [`probe::UIA_SNAPSHOT_MAX_AGE`]；
    /// 2. 根窗口矩形未变（窗口没被移动/缩放）；
    /// 3. 注入靶点 hwnd 未变（渲染子窗口没被重建）。
    ///
    /// 失败时报错信息必须明确指示「重新调用 desktop_snapshot」——
    /// 只报「stale」会让模型反复重试同一个 label。
    pub fn uia_snapshot(&self) -> Result<probe::UiaSnapshotCache, String> {
        let snap = self.uia_snapshot.lock().clone().ok_or_else(|| {
            "没有可用的 UIA 元素快照：请先调用 desktop_snapshot 获取元素列表（label 来自该快照）"
                .to_string()
        })?;
        snap.validate_now(self.resolve_hwnd(), self.inject_target_hwnd().ok())
    }

    /// 清空 UIA 元素快照（界面明显变化时由调用方主动失效）。
    pub fn reset_uia_snapshot(&self) {
        *self.uia_snapshot.lock() = None;
    }

    /// 登记「最近一次返回给模型的元素列表」的来源与条目数。
    ///
    /// ## 为什么单独记一份（真实会话 `0e7c27ad`）
    /// `uia_snapshot` 只记录**绑定来源**（谁写谁生效），而模型读到 label 的列表
    /// 可能是另一份（`desktop_screenshot(region=...)` 缩窄重编号但不写绑定）。
    /// 两份不一致时 click(label) 会静默打偏，因此必须额外记录「模型看到的是哪份」，
    /// 才能在点击时识别并告警。
    pub fn set_label_listing(&self, listing: probe::LabelListing) {
        *self.last_listing.lock() = Some(listing);
    }

    /// 读取最近一次返回给模型的元素列表元信息（可能没有：模型还没看过列表）。
    pub fn label_listing(&self) -> Option<probe::LabelListing> {
        self.last_listing.lock().clone()
    }

    /// 登记本次 `desktop_snapshot` 返回的元素说明指纹；
    /// 返回「是否与上次不同（=需要发完整 detail_note / coordinate_note）」。
    ///
    /// 首次（会话无记录）必然返回 `true` —— 即**首次调用返回完整说明**。
    pub fn element_detail_should_be_full(&self, sig: &str) -> bool {
        let mut slot = self.last_element_detail.lock();
        let changed = element_detail_sig_changed(slot.as_deref(), sig);
        if changed {
            *slot = Some(sig.to_string());
        }
        changed
    }

    /// 读取最近一次返回过的元素说明指纹（`None` = 尚未返回过）。
    pub fn last_element_detail(&self) -> Option<String> {
        self.last_element_detail.lock().clone()
    }

    /// 清空元素说明指纹（下次 snapshot 重新发完整说明）。
    pub fn reset_last_element_detail(&self) {
        *self.last_element_detail.lock() = None;
    }

    /// 登记本次 `desktop_batch` 返回的说明指纹；返回「是否与上次不同（=需要发完整长文）」。
    ///
    /// ## 为什么指纹而不是布尔
    /// 「发过一次就永远发短文」会导致 **verdict 组合变化时模型读不到新说明**：
    /// 例如上一次全是 `no_visual_change`，这一次冒出 `widget_disabled`，
    /// 那条「先满足使能条件再点」的建议必须重新出现，否则模型只知道失败不知道原因。
    /// 因此比较的是**指纹**（verdict 集合 + 是否有 label 告警），不是「第几次」。
    ///
    /// 返回 `true` = 应当返回完整长文（首次、或指纹变化）。
    pub fn note_should_be_full(&self, sig: &str) -> bool {
        let mut slot = self.last_batch_note_sig.lock();
        let changed = note_sig_changed(slot.as_deref(), sig);
        if changed {
            *slot = Some(sig.to_string());
        }
        changed
    }

    /// 终止本会话派生的整个进程树（精确到 Job Object，不按进程名通配）。
    pub fn terminate_process(&self) -> Result<(), String> {
        self.spawned.terminate()
    }

    /// 会话概要（进入工具返回的统一 `session` 区块；字段名改动即破坏性变更）
    pub fn to_json(&self) -> serde_json::Value {
        let cap_for_adapter = self.capability.lock().clone();
        let adapter = cap_for_adapter
            .as_ref()
            .map(adapter_name_for)
            .unwrap_or_else(|| global_adapters().names().first().copied().unwrap_or("generic"));
        serde_json::json!({
            "session_key": self.key,
            "pid": self.pid(),
            "alive": self.is_alive(),
            "exe": self.exe.to_string_lossy().replace('\\', "/"),
            "desktop_name": self.desktop_name(),
            "hwnd": self.resolve_hwnd().map(|h| h.0 as usize),
            "window_title": self.window_title(),
            "adapter": adapter,
            "cdp_port": self.cdp_port,
            "age_ms": self.created_at.elapsed().as_millis() as u64,
        })
    }
}

/// 全局会话管理器。
pub struct DesktopManager {
    sessions: Mutex<HashMap<String, Arc<DesktopSession>>>,
}

impl Default for DesktopManager {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_DESKTOP_MANAGER: OnceLock<DesktopManager> = OnceLock::new();

/// 全局桌面会话管理器
pub fn global_desktop_manager() -> &'static DesktopManager {
    GLOBAL_DESKTOP_MANAGER.get_or_init(DesktopManager::new)
}

impl DesktopManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// 插入会话；若同 key 已存在，**先收掉旧会话再插入新会话**。
    ///
    /// `close_session`（Drop 链）必须在释放锁之后执行：`SpawnedProcess::drop` 会关 Job
    /// 并触发 `TerminateJobObject`，`HiddenDesktop::drop` 会 `CloseDesktop`，
    /// 这些都是有实际耗时的内核调用，持锁执行会把全局操作串行化。
    pub fn insert(&self, session: Arc<DesktopSession>) -> Option<Arc<DesktopSession>> {
        let key = session.key.clone();
        let mut map = self.sessions.lock();
        map.insert(key, session)
    }

    /// 取会话（不做存活校验；存活状态由返回对象的 `is_alive()` 表达）
    pub fn get(&self, key: &str) -> Option<Arc<DesktopSession>> {
        self.sessions.lock().get(key).cloned()
    }

    /// 取活着的会话（死了返回 None，并顺带摘除 —— 避免「死会话被永久复用」）
    pub fn get_alive(&self, key: &str) -> Option<Arc<DesktopSession>> {
        let candidate = self.get(key)?;
        if candidate.is_alive() {
            return Some(candidate);
        }
        diag::log(
            "desktop.session",
            format!("会话 {} 的进程已退出，自动摘除", key),
        );
        // 从表里摘除（若已被别人换成新实例则不摘，避免误删）
        let removed = {
            let mut map = self.sessions.lock();
            match map.get(key) {
                Some(cur) if Arc::ptr_eq(cur, &candidate) => map.remove(key),
                _ => None,
            }
        };
        // removed 在此作用域结束时 Drop → 关 Job（进程已退出，无副作用）与桌面
        drop(removed);
        None
    }

    /// 摘除并收掉会话（返回是否真的收到了一个）
    pub fn close(&self, key: &str) -> bool {
        let removed = {
            let mut map = self.sessions.lock();
            map.remove(key)
        };
        match removed {
            Some(s) => {
                diag::log(
                    "desktop.session",
                    format!("关闭会话 {} pid={} desktop={}", key, s.pid(), s.desktop_name()),
                );
                // 显式先杀进程树，再让 Drop 关桌面 —— 顺序不可颠倒（桌面关掉后
                // 其上窗口不可枚举，无法再确认进程状态，见 hidden_desktop 模块文档）。
                if let Err(e) = s.spawned.terminate() {
                    diag::log(
                        "desktop.session",
                        format!("TerminateJobObject（pid={}）失败，可能已退出: {e}", s.pid()),
                    );
                }
                drop(s);
                true
            }
            None => false,
        }
    }

    /// 当前全部会话键（诊断用）
    pub fn keys(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }
}

/// 解析会话键：**宿主上下文优先**，其次入参，最后默认值。
///
/// 为什么宿主优先：与 browser 域同源的历史缺陷 —— 工具侧用 `ctx.host.session_id`，
/// 前端命令用传入的 `session_key`，两者不等时会各自建实例 → 「人看 A，Agent 动 B」。
pub fn resolve_session_key(host_session_id: Option<&str>, explicit: Option<&str>) -> String {
    if let Some(h) = host_session_id.filter(|s| !s.is_empty()) {
        return h.to_string();
    }
    if let Some(e) = explicit.filter(|s| !s.is_empty()) {
        return e.to_string();
    }
    DEFAULT_SESSION_KEY.to_string()
}

/// 从工具入参里取会话键（容错：兼容 `session_key` / `sessionKey` / `session`）
pub fn session_key_from_args(
    args: &serde_json::Value,
    host_session_id: Option<&str>,
) -> String {
    let explicit = args
        .get("session_key")
        .or_else(|| args.get("sessionKey"))
        .or_else(|| args.get("session"))
        .and_then(|v| v.as_str());
    resolve_session_key(host_session_id, explicit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_note_sig_changed_first_then_short_then_refresh_on_change() {
        // 首次（无历史）必须发长文
        assert!(note_sig_changed(None, "changed"));
        // 与上次相同 → 发短文（token 回收的核心路径）
        assert!(!note_sig_changed(Some("changed"), "changed"));
        // verdict 集合变化 → 必须重新发长文（否则模型读不到新语义）
        assert!(note_sig_changed(Some("changed"), "widget_disabled"));
        assert!(note_sig_changed(Some("a,b"), "a,b,c"));
        // 空指纹也参与比较，不会与 None 混同
        assert!(note_sig_changed(None, ""));
        assert!(!note_sig_changed(Some(""), ""));
    }

    #[test]
    fn test_resolve_session_key_priority() {
        // 宿主上下文优先于显式入参（防止「人看 A、Agent 动 B」）
        assert_eq!(resolve_session_key(Some("host-1"), Some("explicit")), "host-1");
        assert_eq!(resolve_session_key(None, Some("explicit")), "explicit");
        assert_eq!(resolve_session_key(Some(""), Some("explicit")), "explicit");
        assert_eq!(resolve_session_key(None, None), DEFAULT_SESSION_KEY);
        assert_eq!(resolve_session_key(Some(""), None), DEFAULT_SESSION_KEY);
    }

    #[test]
    fn test_session_key_from_args_aliases() {
        let a = serde_json::json!({ "session_key": "s1" });
        assert_eq!(session_key_from_args(&a, None), "s1");
        let b = serde_json::json!({ "sessionKey": "s2" });
        assert_eq!(session_key_from_args(&b, None), "s2");
        let c = serde_json::json!({ "session": "s3" });
        assert_eq!(session_key_from_args(&c, None), "s3");
        let d = serde_json::json!({});
        assert_eq!(session_key_from_args(&d, None), DEFAULT_SESSION_KEY);
        // 非法类型不得 panic，回落默认值
        let e = serde_json::json!({ "session_key": 123 });
        assert_eq!(session_key_from_args(&e, None), DEFAULT_SESSION_KEY);
    }

    #[test]
    fn test_manager_get_missing_returns_none() {
        let m = DesktopManager::new();
        assert!(m.get("nope").is_none());
        assert!(m.keys().is_empty());
        assert!(!m.close("nope"));
    }

    fn cand(hwnd: usize, pid: u32, w: i32, h: i32) -> RootCandidate {
        // 默认可见：绝大多数用例讨论的是「正常主窗」，可见性不参与比较。
        // 需要覆盖 F-01（不可见窗口面积更大时仍须让位）的用例请用 cand_vis。
        RootCandidate {
            hwnd,
            pid,
            width: w,
            height: h,
            title_chars: 0,
            visible: true,
        }
    }

    fn cand_vis(hwnd: usize, pid: u32, w: i32, h: i32, visible: bool) -> RootCandidate {
        RootCandidate {
            hwnd,
            pid,
            width: w,
            height: h,
            title_chars: 0,
            visible,
        }
    }

    #[test]
    fn test_pick_root_skips_invisible_larger_window_f01() {
        // F-01 回归测试（2026-12-16 端到端实测发现的阻断级缺陷）：
        // Chromium/Electron 常驻不可见的 Chrome_WidgetWin_0（1440×759，从不绘制），
        // 面积大于真正渲染的 Chrome_WidgetWin_1（1024×768）。
        // 旧规则只看面积 → 选中不可见窗口 → PrintWindow 整帧 sentinel → 门禁 Blank
        // → sham_baseline 失败 → 所有点击 Err（全链不可用）。
        // 修复要求：可见性优先级高于面积。
        let cands = vec![
            cand_vis(0xA0, 100, 1440, 759, false), // Chrome_WidgetWin_0 不可见且更大
            cand_vis(0xBB, 100, 1024, 768, true),  // Chrome_WidgetWin_1 真正在渲染
        ];
        assert_eq!(
            pick_root_window(&cands, 100),
            Some(0xBB),
            "必须优先选可见窗口，不能因为不可见窗口面积更大就选它"
        );
    }

    #[test]
    fn test_pick_root_falls_back_to_invisible_when_no_visible() {
        // 兜底语义：整桌面无任何可见窗口时，仍需返回一个候选（不能返回 None），
        // 否则「刚启动尚未首帧渲染」的正常时序会被误判成「找不到窗口」。
        let cands = vec![
            cand_vis(0xA0, 100, 1440, 759, false),
            cand_vis(0xBB, 100, 800, 600, false),
        ];
        assert_eq!(pick_root_window(&cands, 100), Some(0xA0));
    }

    #[test]
    fn test_pick_root_skips_zero_sized_tooltip() {
        // 真实踩坑复现：隐藏桌面上先出现 0×0 的 "Touch Tooltip Window"，
        // 若取第一个窗口，PrintWindow 会因尺寸 0 失败（表现为「启动成功但抓不到图」）。
        let cands = vec![
            cand(0xAA, 100, 0, 0),      // Touch Tooltip Window
            cand(0xBB, 100, 800, 600),  // 真正的主窗
        ];
        assert_eq!(
            pick_root_window(&cands, 100),
            Some(0xBB),
            "必须跳过 0×0 窗口，选中真正的主窗"
        );
    }

    #[test]
    fn test_pick_root_prefers_target_pid() {
        // 别的进程窗口更大，但必须优先选目标进程自己的窗口
        let cands = vec![
            cand(0xAA, 999, 1920, 1080),
            cand(0xBB, 100, 800, 600),
        ];
        assert_eq!(pick_root_window(&cands, 100), Some(0xBB));
    }

    #[test]
    fn test_pick_root_falls_back_to_other_pid() {
        // 目标进程没有合格窗口（启动器/子进程建窗）→ 放宽到任意窗口
        let cands = vec![
            cand(0xAA, 100, 0, 0),
            cand(0xBB, 999, 800, 600),
        ];
        assert_eq!(
            pick_root_window(&cands, 100),
            Some(0xBB),
            "目标进程无合格窗口时应放宽到其它窗口，避免把可用场景误判为启动失败"
        );
    }

    #[test]
    fn test_pick_root_returns_none_when_all_too_small() {
        // 全都过小 → 必须返回 None，绝不退回第一个（那会诱发「窗口尺寸为 0」的假故障）
        let cands = vec![cand(0xAA, 100, 0, 0), cand(0xBB, 100, 80, 80)];
        assert_eq!(pick_root_window(&cands, 100), None);
    }

    #[test]
    fn test_pick_root_picks_largest_among_target() {
        let cands = vec![
            cand(0xAA, 100, 400, 300),
            cand(0xBB, 100, 1280, 800),
            cand(0xCC, 100, 200, 200),
        ];
        assert_eq!(pick_root_window(&cands, 100), Some(0xBB));
    }

    #[test]
    fn test_pick_root_empty_list() {
        assert_eq!(pick_root_window(&[], 100), None);
    }
}
