//! # Electron / Chromium 系适配器
//!
//! ## 为什么单独建模这一类
//! P0-A 用 6 条原生键盘通道（`PostMessage` / `SendMessageTimeout` / `SetKeyboardState` /
//! `AttachThreadInput+Focus` / 子窗口直发 / 字符直发）对 Chromium 渲染进程逐一试投，
//! **全部无效**；只有 CDP（`Input.insertText` / `Input.dispatchKeyEvent`）真正生效。
//! 因此这一类程序的「键盘通路」不是「更好的通道」，而是**唯一通道**。
//!
//! ## 为什么 CDP 端口必须在启动前决定（本适配器存在的根本原因）
//! `--remote-debugging-port=<port>` 是**进程启动参数**：一旦进程已经跑起来，
//! 没有任何 API 能把 DevTools 端点挂上去。这决定了：
//! - 「键盘是否可用」在 `launch` 那一刻就已经定死；
//! - 探测层拿到的 `cdp_available` 只能是对**启动策略**的事后验证，
//!   绝不可能是「探测后再开」；
//! - 所以 `plan_launch` 必须能追加参数，而 `detect` 只能在启动后判真伪。
//!
//! ## 关于 exe 指纹
//! `plan_launch` 里只做**框架级**指纹（可执行文件名），不涉及任何具体业务程序：
//! 判断「像不像 Chromium 系」的安全意义有限（加错参数只会让程序忽略它），
//! 真正的把关在探测层 —— `cdp_available` 必须靠 TCP 连通性实测，而不是靠名字猜。

#![cfg(windows)]

use std::path::Path;

use super::super::adapter::{DesktopAdapter, LaunchPlan};
use super::super::probe::Capability;

/// 普通用户进程可绑定的最小端口（<1024 为特权端口，非提权进程必然失败）。
const MIN_SAFE_CDP_PORT: u16 = 1024;

/// Chromium 系可执行文件名的通用后缀（框架指纹，非业务程序名）。
const CHROMIUM_EXE_HINTS: &[&str] = &[
    "electron.exe",
    "chrome.exe",
    "chromium.exe",
    "msedge.exe",
    "brave.exe",
    "code.exe",
];

pub struct ElectronAdapter;

impl DesktopAdapter for ElectronAdapter {
    fn name(&self) -> &'static str {
        "electron"
    }

    /// 命中条件：**实测**有 CDP 端点，或框架指纹判定为 Chromium 系。
    ///
    /// 两个条件都要：只看 `cdp_available` 会漏掉「启动时忘了加端口」的情形（此时它虽然
    /// 是 Chromium 系但键盘不用能用，仍应由本适配器出面解释而不是兜底成 generic）；
    /// 只看指纹会把「Chromium 系但端口没通」误报成可用 —— 后者由 `capability` 区块
    /// 里的 `cdp_available: false` 与 `keyboard_channel: "unsupported"` 如实呈现，
    /// 本适配器不重复判定（单一事实来源 = 探测层）。
    fn detect(&self, cap: &Capability) -> bool {
        cap.cdp_available || cap.framework_hint == "chromium"
    }

    fn plan_launch(
        &self,
        exe: &Path,
        args: &[String],
        requested_cdp_port: Option<u16>,
        want_a11y: bool,
    ) -> LaunchPlan {
        let mut out_args = args.to_vec();
        let mut notes: Vec<String> = Vec::new();

        // ── a11y 强制开关（必须是启动期决定，理由见 policy::should_force_accessibility）──
        // 实测：不带该 flag 时 Chromium 的 UIA 树只有 14 个外壳节点（最小化/最大化/关闭/文档根），
        // 重试 4 次、等 6 秒仍不变；带 flag 后 390~430 个节点、189 个有名元素。
        // 即「UIA 元素锚点点击」是否可用在启动这一刻就已定死，事后无法补挂。
        let mut a11y_forced = false;
        if want_a11y {
            if looks_like_chromium(exe) {
                if !out_args
                    .iter()
                    .any(|a| a == super::super::policy::FORCE_RENDERER_ACCESSIBILITY_FLAG)
                {
                    out_args.push(
                        super::super::policy::FORCE_RENDERER_ACCESSIBILITY_FLAG.to_string(),
                    );
                }
                a11y_forced = true;
            } else {
                // 不追加但**必须留痕**：否则模型看到「只有 14 个元素」会误判成
                // 「该程序没有控件」，而真实原因是「框架没被识别为 Chromium，故未强制开启 a11y」
                notes.push(format!(
                    "未追加 {}：目标可执行文件名不像 Chromium 系（{}）。\
                     若该程序其实是 Electron 应用，UIA 元素枚举将只能看到外壳节点 —— \
                     请改成显式传入 args 里的该 flag，或换用 desktop_screenshot 坐标点击",
                    super::super::policy::FORCE_RENDERER_ACCESSIBILITY_FLAG,
                    exe.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "(未知)".to_string())
                ));
            }
        } else {
            notes.push(
                "调用方显式传了 a11y:false → 本次启动不追加 \
                 --force-renderer-accessibility，UIA 元素枚举对 Chromium 系将只返回外壳节点"
                    .to_string(),
            );
        }

        let Some(port) = requested_cdp_port else {
            // 调用方没要 CDP：保持不变，并把后果说清楚（不要静默）
            notes.push(
                "调用方未请求 CDP 端口 → 本次启动不会附加 --remote-debugging-port，\
                 键盘与文本输入在本会话内不可用"
                    .to_string(),
            );
            return LaunchPlan {
                args: out_args,
                cdp_port: None,
                a11y_forced,
                notes,
            };
        };

        if port < MIN_SAFE_CDP_PORT {
            // 与其让程序启动后绑不上端口、再由探测层报「cdp 不可用」（现象与原因相隔很远），
            // 不如在启动前直接拒绝，并把原因写进 notes。
            notes.push(format!(
                "拒绝附加 CDP 端口 {port}：低于 {MIN_SAFE_CDP_PORT} 属特权端口，\
                 非提权进程无法绑定（请改用 1024~65535 的空闲端口）"
            ));
            return LaunchPlan {
                args: out_args,
                cdp_port: None,
                a11y_forced,
                notes,
            };
        }

        let flag = format!("--remote-debugging-port={port}");
        out_args.push(flag.clone());

        if !looks_like_chromium(exe) {
            // 加错参数通常只会被忽略（而不是启动失败），所以不阻断；但必须留痕，
            // 否则一旦探测报 cdp_available=false，排障会误以为是权限或防火墙问题。
            notes.push(format!(
                "目标可执行文件名不像 Chromium 系（{}），{} 可能被忽略；\
                 最终以探测到的 cdp_available 为准（TCP 连通性实测）",
                exe.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "(未知)".to_string()),
                flag
            ));
        }

        LaunchPlan {
            args: out_args,
            cdp_port: Some(port),
            a11y_forced,
            notes,
        }
    }
}

/// 可执行文件名是否像 Chromium 系（纯字符串匹配，不触碰文件系统）。
fn looks_like_chromium(exe: &Path) -> bool {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.is_empty() {
        return false;
    }
    CHROMIUM_EXE_HINTS.iter().any(|h| name == *h || name.contains("electron"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_looks_like_chromium() {
        assert!(looks_like_chromium(&PathBuf::from("C:/Apps/Code.exe")));
        assert!(looks_like_chromium(&PathBuf::from("C:/Apps/electron.exe")));
        assert!(looks_like_chromium(&PathBuf::from("C:/Apps/MyElectronApp.exe")));
        assert!(!looks_like_chromium(&PathBuf::from("C:/Apps/notepad.exe")));
        assert!(!looks_like_chromium(&PathBuf::from("")));
    }

    #[test]
    fn test_no_requested_port_keeps_args_untouched() {
        let a = ElectronAdapter;
        let args = vec!["--user-data-dir=C:/tmp/x".to_string()];
        // want_a11y=false：本用例只验证「未请求端口时不改 CDP 参数」
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &args, None, false);
        assert_eq!(plan.args, args);
        assert_eq!(plan.cdp_port, None);
        assert!(!plan.a11y_forced);
        assert!(plan.notes.iter().any(|n| n.contains("键盘与文本输入")));
    }

    #[test]
    fn test_valid_port_appended() {
        let a = ElectronAdapter;
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], Some(9333), false);
        assert_eq!(plan.cdp_port, Some(9333));
        assert_eq!(plan.args, vec!["--remote-debugging-port=9333".to_string()]);
        assert!(!plan.a11y_forced);
        assert!(
            !plan.notes.iter().any(|n| n.contains("可能被忽略")),
            "Chromium 系不应产生「参数可能被忽略」警告: {:?}",
            plan.notes
        );
    }

    #[test]
    fn test_a11y_flag_appended_for_chromium() {
        // 实测依据：不带该 flag 时 Chromium UIA 只有 14 个外壳节点
        let a = ElectronAdapter;
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], None, true);
        assert!(plan.a11y_forced);
        assert_eq!(
            plan.args,
            vec!["--force-renderer-accessibility".to_string()]
        );
    }

    #[test]
    fn test_a11y_flag_not_appended_when_disabled() {
        let a = ElectronAdapter;
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], None, false);
        assert!(!plan.a11y_forced);
        assert!(plan.args.is_empty(), "a11y:false 时必须真的不加参数");
        assert!(
            plan.notes.iter().any(|n| n.contains("a11y:false")),
            "必须留痕说明为何没加: {:?}",
            plan.notes
        );
    }

    #[test]
    fn test_a11y_flag_skipped_for_non_chromium_with_note() {
        // 负向边界：非 Chromium 不追加，但必须留痕（否则会被误判为「该程序没有控件」）
        let a = ElectronAdapter;
        let args = vec!["--open".to_string()];
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/notepad.exe"), &args, None, true);
        assert!(!plan.a11y_forced);
        assert_eq!(plan.args, args);
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("--force-renderer-accessibility")),
            "必须留痕说明未追加及其后果: {:?}",
            plan.notes
        );
    }

    #[test]
    fn test_a11y_flag_not_duplicated_when_caller_already_passed_it() {
        // 调用方可能自己在 args 里传了该 flag；不得重复追加
        let a = ElectronAdapter;
        let args = vec!["--force-renderer-accessibility".to_string()];
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &args, None, true);
        assert!(plan.a11y_forced);
        assert_eq!(plan.args, args, "不得重复追加同一 flag");
    }

    #[test]
    fn test_non_chromium_exe_gets_warning_but_still_appends() {
        let a = ElectronAdapter;
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/notepad.exe"), &[], Some(9333), false);
        assert_eq!(plan.cdp_port, Some(9333), "仍应附加（错参数通常被忽略）");
        assert!(
            plan.notes.iter().any(|n| n.contains("可能被忽略")),
            "非 Chromium 系必须留痕，否则排障会走错方向: {:?}",
            plan.notes
        );
    }

    #[test]
    fn test_privileged_port_rejected() {
        let a = ElectronAdapter;
        let plan = a.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], Some(922), false);
        assert_eq!(plan.cdp_port, None);
        assert!(plan.args.is_empty());
        assert!(plan.notes.iter().any(|n| n.contains("特权端口")));
    }
}
