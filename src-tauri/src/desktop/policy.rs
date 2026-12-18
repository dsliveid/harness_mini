//! # desktop 域策略常量与纯判定逻辑
//!
//! 本模块**刻意不含任何 Win32 调用**，只放「跨子模块共享的阈值」与「纯函数判定」。
//! 这样做的直接收益：注入回执判定这类最容易出错、也最需要反复调参的逻辑，
//! 可以脱离真实窗口做穷举单测；而 Win32 侧（`capture` / `hidden_desktop`）只负责取数。
//!
//! ## 为什么回执判定必须引入 sham 噪声底
//! P0-B 实测：点击真实控件 `diff = 2.67%`，而 sham（同位置连点两次、不做真实变化的
//! 噪声底）`max = 0.30%`。若直接用「diff > 0」判定，会把 0.05% 的输入框光标闪烁
//! 也算成「点击成功」→ 假 PASS。因此必须用 **相对倍数**（默认 3x）而不是绝对阈值。
//!
//! ## 为什么 0.00% 不等于「注入失败」
//! 点在空白区域本来就不该有画面变化。把它判成「注入失败」会诱导上层去换注入方式、
//! 换通道，最终在错误的路上越走越远。正确语义是「**该点位无控件**」——
//! 这是信息，不是错误。

/// 抓图门禁的权威常量在 [`super::capture`]（单一归属：抓图层自己说了算）。
/// 这里仅做转发，方便注入层/探测层不必同时 use 两个模块。
#[cfg(windows)]
pub use super::capture::{
    DEFAULT_MIN_DISTINCT_COLORS, DEFAULT_MIN_NON_BLACK_RATIO, TITLE_BAR_SKIP_PX,
};

/// 注入回执的相对倍数门禁：`diff > sham_baseline * 3` 才算「真的变了」。
///
/// 取 3 而不是 2 的理由：P0-B 实测真实点击是噪声底的 8.9 倍，
/// 3 倍门禁既能吸收偶发抖动，又远低于真实值，留足双向余量。
pub const RECEIPT_SHAM_MULTIPLIER: f64 = 3.0;

/// 低于该 diff 时视为「画面完全没动」（用于识别「点在空白处」）。
///
/// 取 0.05%：P0-B 实测点空白处是精确的 0.00%，而任何真实控件响应都在 0.5% 以上；
/// 0.05% 覆盖浮点抖动又不至于把真实响应吞掉。
pub const DIFF_NO_CHANGE_EPSILON: f64 = 0.0005;

/// 一次注入的能量回执判定结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickVerdict {
    /// diff 显著高于噪声底 → 画面确实变化（**仍未证明是「预期的那个变化」**，
    /// 语义正确性需上层用截图人工/AI 复核）
    Changed,
    /// 画面完全没动 → 该点位无控件（**不是注入失败**）
    NoWidgetAtPoint,
    /// 有微小变化但未达噪声底倍数 → 判为噪声，不可当作成功
    Inconclusive,
}

impl ClickVerdict {
    /// 是否可视为「注入产生了可见效果」。
    ///
    /// ⚠️ 注意：返回 true **不代表**点击命中了预期控件，只代表画面动了。
    /// 上层必须再做语义复核（截图内容比对），否则会把「点到了旁边一个别的控件」也算成功。
    pub fn is_effective(self) -> bool {
        matches!(self, ClickVerdict::Changed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ClickVerdict::Changed => "changed",
            ClickVerdict::NoWidgetAtPoint => "no_widget_at_point",
            ClickVerdict::Inconclusive => "inconclusive",
        }
    }
}

/// 判定一次点击的像素回执。
///
/// - `diff`：点击前后两帧的差异像素比例（`Frame::diff_ratio` 的返回值）
/// - `sham_baseline`：同一环境下「无实际变化」的噪声底（建议用同位置重复截图或空点击测得）
///
/// 判定顺序刻意如此：
/// 1. 先排除「完全没动」→ 语义是「无控件」，不能算失败；
/// 2. 再看相对倍数 → 抗环境噪声；
/// 3. 都不满足 → 不可判定（绝不猜成功）。
pub fn judge_click_receipt(diff: f64, sham_baseline: f64) -> ClickVerdict {
    if diff <= DIFF_NO_CHANGE_EPSILON {
        return ClickVerdict::NoWidgetAtPoint;
    }
    if diff > sham_baseline.max(0.0) * RECEIPT_SHAM_MULTIPLIER {
        return ClickVerdict::Changed;
    }
    ClickVerdict::Inconclusive
}

/// 键盘通道能力分级（框架相关，由探测层填充真实值）。
///
/// 为什么要在类型层面区分而不是一个 bool：P0-A 实测原生 6 通道投递对 Chromium **全灭**，
/// 只有 CDP 可行；而自绘框架无 CDP，**根本没有文本输入通路**。
/// 用一个三态表达，能强制调用方处理「不支持」分支，避免静默失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardChannel {
    /// 目标应用支持 CDP（Chromium 系），可发文本与按键
    Cdp,
    /// 目标应用无任何可用键盘通道（自绘等）→ 上层必须明确告知用户「不支持文本输入」
    Unsupported,
    /// 尚未探测
    Unknown,
}

impl KeyboardChannel {
    /// 默认值 = `Unknown`（尚未探测）。
    ///
    /// 为什么默认不是 `Unsupported`：`Unsupported` 是一个**已确认的结论**，
    /// 只有探测到「无 CDP 且非 Chromium」才配得上它。把未探测就当成不支持，
    /// 会让探测层尚未运行时的合法调用被无条件拒绝。
    pub fn default_channel() -> Self {
        KeyboardChannel::Unknown
    }

    /// 是否允许上层开放「文本输入」UI。
    pub fn allows_text_input(self) -> bool {
        matches!(self, KeyboardChannel::Cdp)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            KeyboardChannel::Cdp => "cdp",
            KeyboardChannel::Unsupported => "unsupported",
            KeyboardChannel::Unknown => "unknown",
        }
    }
}

// ──────────────────── a11y 强制开启策略（纯函数，可单测） ────────────────────

/// 是否该为目标框架追加 `--force-renderer-accessibility`。
///
/// ## 为什么这是「硬前提」而不是「优化」（实测证据，2026-12-17）
/// Chromium / Electron 的 a11y 树**不会惰性激活**：
/// - 不带该 flag：`FindAll(TreeScope_Descendants)` 只返回 **14 个**节点
///   （仅 最小化 / 最大化 / 关闭 / 文档根），且重试 4 次、等 6 秒仍不变；
/// - 带该 flag：**390~430 个**节点，其中 189 个有非空 Name。
///
/// 因此「UIA 元素锚点精确点击」能不能用，**在启动那一刻就已定死** —— 事后无法补挂
/// （与 `--remote-debugging-port` 同理）。这也意味着：不带 flag 时不能把「只有 14 个
/// 节点」解释成「该程序没有控件」，那是假结论。
///
/// ## 为什么只对 chromium 返回 true（负向边界）
/// 对非 Chromium 程序追加未知参数风险不对称：
/// - 好处为零（它没有 renderer 进程，flag 无意义）；
/// - 代价可能是**启动失败**（严格解析命令行的程序会直接拒绝），
///   而「启动失败」会把整个会话挡死，比「没有 UIA 元素」严重得多。
///
/// 归一化说明：不带 flag 时节点名是**中文**（`最小化`），带 flag 后是**英文**
/// （`Search (Ctrl+Shift+F)`）—— 两批节点来自不同 provider（OS 级 HWND provider
/// vs Chromium 内部 a11y），**不能用名称语言做任何断言**。
pub fn should_force_accessibility(framework_hint: &str) -> bool {
    framework_hint.trim().eq_ignore_ascii_case("chromium")
}

/// 追加到命令行的 a11y 强制开关（唯一拼写来源，避免多处字符串漂移）。
pub const FORCE_RENDERER_ACCESSIBILITY_FLAG: &str = "--force-renderer-accessibility";

// ──────────────────── 启动安全策略（硬拒绝清单 + 白名单） ────────────────────

/// 硬拒绝的可执行文件名（小写、含 .exe）。
///
/// ## 为什么必须硬拒绝而不是「提示风险」
/// 这些程序一旦被 agent 驱动，等价于把整台机器的控制权交出去：
/// - `cmd` / `powershell` / `wt`：可执行任意命令，绕过所有文件与命令审批；
/// - `regedit` / `reg`：可改系统配置；
/// - `mmc` / `gpedit`：可改组策略；
/// - `taskmgr`：可结束任意进程。
/// 计划 §8 与产品安全基线均要求「不自动化终端」，故此处直接拒绝启动请求，
/// **不提供覆盖开关**（覆盖开关等于没有这个限制，因为模型总能找到理由去开）。
pub const DENIED_EXECUTABLES: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wt.exe",
    "windowsterminal.exe",
    "reg.exe",
    "regedit.exe",
    "mmc.exe",
    "gpedit.msc",
    "taskmgr.exe",
    "cscript.exe",
    "wscript.exe",
    "mshta.exe",
    "rundll32.exe",
    "bitsadmin.exe",
    "certutil.exe",
];

/// 可取 exe 文件名的最后一个路径分量并小写化（含扩展名）。
///
/// Windows 路径分隔符可能是 `\` 或 `/`，两者都处理；尾部空白与引号一并去除，
/// 因为用户/模型传入的路径常带引号。
pub fn executable_basename(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"').trim();
    let last = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    last
}

/// 启动前的安全校验结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchDecision {
    /// 允许启动
    Allow,
    /// 硬拒绝（附原因，必须原样回给调用方，不得含糊）
    Deny(String),
}

impl LaunchDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, LaunchDecision::Allow)
    }
}

/// 校验「是否允许把这个程序启动到隐藏桌面」。
///
/// 参数 `allowlist`：可选的允许列表（小写 exe 名）。
/// - `Some(非空)` → **fail-closed**：只有名单内的可执行才放行；
/// - `None` 或 `Some(空)` → 不做白名单限制（仅受硬拒绝清单约束）。
///
/// ## 为什么白名单为空时按「不限制」而不是「全拒绝」
/// 用户没配置白名单是常态，若此时全拒绝会让功能默认不可用。
/// 但**一旦配置了非空白名单，就必须 fail-closed** —— 这是白名单的语义底线：
/// 任何拼写错误都应导致「拒绝」而不是「放行」。
pub fn check_launch_allowed(exe_path: &str, allowlist: Option<&[String]>) -> LaunchDecision {
    let base = executable_basename(exe_path);

    if base.is_empty() {
        return LaunchDecision::Deny("可执行文件路径为空，拒绝启动".to_string());
    }

    if DENIED_EXECUTABLES.iter().any(|d| *d == base) {
        return LaunchDecision::Deny(format!(
            "拒绝启动 `{base}`：该程序属于硬拒绝清单（终端/注册表/系统管理类），\
             驱动它会绕过全部命令与文件审批。desktop_* 工具不支持自动化此类程序。"
        ));
    }

    if let Some(list) = allowlist {
        if !list.is_empty() {
            let hit = list
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .any(|s| s == base);
            if !hit {
                return LaunchDecision::Deny(format!(
                    "拒绝启动 `{base}`：该程序不在 allowedApps 允许列表内（当前白名单 {} 项，fail-closed）。\
                     如需调试请先把可执行名加入白名单。",
                    list.len()
                ));
            }
        }
    }

    LaunchDecision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_denied_executable_blocks_terminal() {
        // F-02 回归：cmd.exe 必须被硬拒绝。
        // 端到端实测曾发现 desktop_launch(cmd.exe) 返回 ok=true 并真的启动了 cmd.exe。
        let d = check_launch_allowed(r"C:\Windows\System32\cmd.exe", None);
        assert!(!d.is_allowed(), "cmd.exe 必须被拒绝");
        assert!(matches!(d, LaunchDecision::Deny(_)));

        // 大小写与路径分隔符都不应绕过
        assert!(!check_launch_allowed("C:/Windows/System32/POWERSHELL.EXE", None).is_allowed());
        assert!(!check_launch_allowed("pwsh.exe", None).is_allowed());
    }

    #[test]
    fn test_allowlist_fail_closed() {
        // 白名单非空时必须 fail-closed：不在名单内一律拒绝
        let list = vec!["foo.exe".to_string(), "bar.exe".to_string()];
        assert!(check_launch_allowed(r"C:\Apps\foo.exe", Some(&list)).is_allowed());
        assert!(!check_launch_allowed(r"C:\Apps\baz.exe", Some(&list)).is_allowed());

        // 空名单 / None 表示不启用白名单（仅受硬拒绝清单约束）
        let empty: Vec<String> = Vec::new();
        assert!(check_launch_allowed(r"C:\Apps\baz.exe", Some(&empty)).is_allowed());
        assert!(check_launch_allowed(r"C:\Apps\baz.exe", None).is_allowed());
    }

    #[test]
    fn test_denied_takes_priority_over_allowlist() {
        // 即便把 cmd.exe 写进白名单，也仍然拒绝（硬拒绝不可被覆盖）
        let list = vec!["cmd.exe".to_string()];
        assert!(!check_launch_allowed("cmd.exe", Some(&list)).is_allowed());
    }

    #[test]
    fn test_executable_basename_handles_separators_and_quotes() {
        assert_eq!(executable_basename(r"C:\A\B\Foo.exe"), "foo.exe");
        assert_eq!(executable_basename("C:/A/B/Foo.exe"), "foo.exe");
        assert_eq!(executable_basename("\"C:\\A\\Foo.exe\""), "foo.exe");
        assert_eq!(executable_basename("  Foo.exe  "), "foo.exe");
        assert_eq!(executable_basename(""), "");
    }

    #[test]
    fn test_receipt_blank_point_is_not_widget() {
        // 点空白处：diff 精确 0 → 必须判为「无控件」，而不是失败
        assert_eq!(
            judge_click_receipt(0.0, 0.003),
            ClickVerdict::NoWidgetAtPoint
        );
        assert!(!judge_click_receipt(0.0, 0.003).is_effective());
    }

    #[test]
    fn test_receipt_real_click_detected() {
        // P0-B 实测值：真实点击 2.67%，噪声底 0.30%
        assert_eq!(
            judge_click_receipt(0.0267, 0.0030),
            ClickVerdict::Changed
        );
    }

    #[test]
    fn test_receipt_noise_is_inconclusive() {
        // 噪声级波动（如 0.3%）不得判成功
        assert_eq!(
            judge_click_receipt(0.0030, 0.0030),
            ClickVerdict::Inconclusive
        );
        assert_eq!(
            judge_click_receipt(0.0090, 0.0030),
            ClickVerdict::Inconclusive,
            "刚好 3 倍不满足「严格大于」，必须判不可判定"
        );
    }

    #[test]
    fn test_receipt_multiplier_boundary() {
        // 严格大于：正好等于 3x 不算 Changed
        assert_eq!(judge_click_receipt(0.009, 0.003), ClickVerdict::Inconclusive);
        assert_eq!(judge_click_receipt(0.0091, 0.003), ClickVerdict::Changed);
    }

    #[test]
    fn test_receipt_zero_baseline_still_works() {
        // 噪声底为 0（理论上不该发生，但要保证不 panic、且不误判噪声为成功）
        assert_eq!(judge_click_receipt(0.02, 0.0), ClickVerdict::Changed);
        assert_eq!(judge_click_receipt(0.0, 0.0), ClickVerdict::NoWidgetAtPoint);
    }

    #[test]
    fn test_verdict_strs_are_stable() {
        // 这些字符串会直接进入工具返回的 capability 区块，改动即为破坏性变更
        assert_eq!(ClickVerdict::Changed.as_str(), "changed");
        assert_eq!(ClickVerdict::NoWidgetAtPoint.as_str(), "no_widget_at_point");
        assert_eq!(ClickVerdict::Inconclusive.as_str(), "inconclusive");
    }

    #[test]
    fn test_keyboard_channel_gating() {
        assert!(KeyboardChannel::Cdp.allows_text_input());
        assert!(!KeyboardChannel::Unsupported.allows_text_input());
        assert!(!KeyboardChannel::Unknown.allows_text_input());
        assert_eq!(KeyboardChannel::Unsupported.as_str(), "unsupported");
    }

    #[test]
    fn test_should_force_accessibility_only_for_chromium() {
        // 实测依据：只有 Chromium/Electron 的 a11y 树需要显式激活（14 → 400+ 节点）
        assert!(should_force_accessibility("chromium"));
        // 大小写/空白容错（framework_hint 来自字符串指纹，可能被上层格式化过）
        assert!(should_force_accessibility("  Chromium  "));
        // 负向边界：其它框架一律不加，避免未知程序因未知参数启动失败
        assert!(!should_force_accessibility("qt"));
        assert!(!should_force_accessibility("winui_or_uwp"));
        assert!(!should_force_accessibility("custom_self_drawn"));
        assert!(!should_force_accessibility("legacy_win32"));
        assert!(!should_force_accessibility("unknown"));
        assert!(!should_force_accessibility(""));
        // 子串不算命中：「chromium_like」不是官方 hint，必须显式相等
        assert!(!should_force_accessibility("chromium_like"));
    }

    #[test]
    fn test_force_accessibility_flag_spelling_is_stable() {
        // 该字符串会进入真实命令行，拼错等于 a11y 完全不生效（且现象极难排障）
        assert_eq!(
            FORCE_RENDERER_ACCESSIBILITY_FLAG,
            "--force-renderer-accessibility"
        );
    }
}
