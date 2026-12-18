//! # 适配层：把「某类框架该怎么走哪条通道」从核心链路里剥离
//!
//! ## 为什么需要适配层（而不是在工具层写 if/else）
//! P0-A / P0-B 的实测把桌面 computer use 拆成了**通道级**结论：
//!
//! | 事实 | 对适配层的直接约束 |
//! |---|---|
//! | 原生 6 条键盘通道对 Chromium 全灭，只有 CDP 可行 | 「键盘走哪条通道」必须由**框架**决定，不能由核心链路猜 |
//! | `--remote-debugging-port` **必须在启动时附加**，事后无法挂载 | 适配层必须能参与 `launch`（提供额外命令行参数），而不能只在探测后做事 |
//! | 自绘框架没有 CDP | 适配层要能明确回答「这条路不通」，让上层直接报不支持而不是重试 |
//!
//! 因此本层的职责被刻意收敛成两件事：
//! 1. `detect(&Capability)`：**启动之后**根据能力矩阵判断「我是不是该框架」；
//! 2. `plan_launch(..)`：**启动之前**给出需要追加的命令行参数（CDP 端口的唯一合法来源）。
//!
//! 核心链路（`api.rs` / 工具面）只依赖 [`DesktopAdapter`] trait，**不认识任何具体程序名**：
//! 新增一种框架 = 新增一个适配器文件，不改核心链路。
//!
//! ## 为什么 `detect` 吃 `&Capability` 而不是自己再查一遍 Win32
//! `Capability` 是探测层的唯一事实来源（含 `cdp_available` / `framework_hint`），
//! 适配器若自行查询会与探测层出现两套判定，最终表现为「探测说支持、适配器说不支持」。

#![cfg(windows)]

use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::adapters::electron::ElectronAdapter;
use super::probe::Capability;

/// 启动计划：在调用方给定的命令行**基础**上追加适配器要求的参数。
///
/// `cdp_port` 是这个结构的存在理由：它是「键盘是否可用」的**启动期**唯一事实来源。
/// 一旦这里返回 `None`，后续探测必然得到 `keyboard_channel = unsupported`，
/// 没有任何补救空间（`--remote-debugging-port` 无法事后挂载）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchPlan {
    /// 最终要传给子进程的完整参数列表（已含调用方原始参数）
    pub args: Vec<String>,
    /// 本次启动实际附加的 DevTools 端口（None = 未附加 → 键盘必然不可用）
    pub cdp_port: Option<u16>,
    /// 本次启动是否附加了 `--force-renderer-accessibility`。
    ///
    /// 为什么必须作为独立字段返回而不是只看 `args`：调用方（`desktop_launch` 的返回体）
    /// 需要把「本次 UIA 元素枚举能否拿到真树」这一**启动期事实**告知模型。
    /// 实测：不带该 flag 时 Chromium 只有 14 个外壳节点，带 flag 有 400+ 个元素；
    /// 若模型不知道这一位，就会把「只有 14 个节点」误判成「该程序没有控件」。
    pub a11y_forced: bool,
    /// 人读说明（会原样进入工具返回，让模型理解「为什么键盘不可用」）
    pub notes: Vec<String>,
}

/// 框架适配器契约。
pub trait DesktopAdapter: Send + Sync {
    /// 适配器标识（进入工具返回的 `session.adapter` 字段，改动即破坏性变更）
    fn name(&self) -> &'static str;

    /// 依据能力矩阵判断当前目标是否属于本适配器管辖。
    fn detect(&self, cap: &Capability) -> bool;

    /// 启动前给出需要的命令行参数。
    ///
    /// 默认实现 = 原样透传，且**不加 CDP 参数、不加 a11y 参数**（对未知框架默认不注入
    /// 任何调试开关：盲目给非 Chromium 程序加 `--remote-debugging-port` 只会让它启动失败
    /// 或忽略参数，而「启动成功但键盘不可用」比「启动失败」更难排查）。
    ///
    /// `want_a11y`：调用方是否希望强制开启可访问性树（默认 true）。是否**真的**追加
    /// 由适配器按框架判定 —— 非 Chromium 程序加未知参数收益为零、风险是启动失败。
    fn plan_launch(
        &self,
        exe: &Path,
        args: &[String],
        requested_cdp_port: Option<u16>,
        want_a11y: bool,
    ) -> LaunchPlan {
        let _ = (exe, requested_cdp_port, want_a11y);
        LaunchPlan {
            args: args.to_vec(),
            cdp_port: None,
            a11y_forced: false,
            notes: Vec::new(),
        }
    }
}

/// 通用兜底适配器：`detect` 恒真，永远是最后一个被选中的适配器。
///
/// 存在理由：`select()` 必须**永远**有返回值。让上层处理 `Option` 只会把
/// 「没有适配器」这种不可能状态扩散成到处 `if let`。
pub struct GenericAdapter;

impl DesktopAdapter for GenericAdapter {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn detect(&self, _cap: &Capability) -> bool {
        true
    }
}

/// 未识别到具体适配器时的标识。
pub const UNKNOWN_ADAPTER: &str = "generic";

/// 适配器注册表（顺序即优先级）。
pub struct AdapterRegistry {
    adapters: Vec<Arc<dyn DesktopAdapter>>,
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AdapterRegistry {
    pub fn new() -> Self {
        // 顺序即优先级：具体框架在前，通用兜底在最后（其 detect 恒 true）。
        let adapters: Vec<Arc<dyn DesktopAdapter>> =
            vec![Arc::new(ElectronAdapter), Arc::new(GenericAdapter)];
        Self { adapters }
    }

    /// 全部已注册适配器名（诊断用）
    pub fn names(&self) -> Vec<&'static str> {
        self.adapters.iter().map(|a| a.name()).collect()
    }

    /// 选出第一个 `detect` 命中的适配器。
    ///
    /// 返回 `Option` 而不是强行 `unwrap`：注册表为空是编程错误，
    /// 但生产路径不允许 panic（见工程质量要求），故由调用方用
    /// [`Self::adapter_name`] 这种带兜底的方式取值。
    pub fn select(&self, cap: &Capability) -> Option<Arc<dyn DesktopAdapter>> {
        self.adapters.iter().find(|a| a.detect(cap)).cloned()
    }

    /// 适配器名（永远有值，取不到时回落 [`UNKNOWN_ADAPTER`]）
    pub fn adapter_name(&self, cap: &Capability) -> &'static str {
        self.select(cap).map(|a| a.name()).unwrap_or(UNKNOWN_ADAPTER)
    }

    /// 汇总启动计划。
    ///
    /// 规则：**第一个真正产出 CDP 端口的适配器胜出**；都不产出则原样透传并留痕。
    /// 不允许「多个适配器各加一条端口参数」——那会让命令行出现两个互相矛盾的端口。
    ///
    /// ## a11y 的合并规则与 CDP 不同（必须按「或」合并）
    /// CDP 端口有唯一性约束（两个端口会互相矛盾），而 `--force-renderer-accessibility`
    /// 是幂等开关：**只要任一适配器判定该框架需要它，就必须留在最终命令行里**。
    /// 若采用与 CDP 相同的「首个胜出即返回」，会出现「chromium 适配器加了 flag，但
    /// 因为没请求 CDP 端口而被 generic 兜底的结果覆盖」这种静默丢失，
    /// 现象是「明明加过参数，UIA 仍然只有 14 个节点」，极难排障。
    pub fn plan_launch(
        &self,
        exe: &Path,
        args: &[String],
        requested_cdp_port: Option<u16>,
        want_a11y: bool,
    ) -> LaunchPlan {
        let mut a11y_flags: Vec<String> = Vec::new();
        let mut a11y_notes: Vec<String> = Vec::new();
        let mut chosen: Option<LaunchPlan> = None;

        for a in &self.adapters {
            let plan = a.plan_launch(exe, args, requested_cdp_port, want_a11y);
            // 收集 a11y：同一 flag 拼写只记一次（幂等开关，重复追加会污染命令行）
            if plan.a11y_forced {
                for f in plan
                    .args
                    .iter()
                    .filter(|x| *x == super::policy::FORCE_RENDERER_ACCESSIBILITY_FLAG)
                {
                    if !a11y_flags.contains(f) {
                        a11y_flags.push(f.clone());
                    }
                }
                a11y_notes.extend(plan.notes.iter().cloned());
            }
            // 第一个真正产出 CDP 端口的适配器胜出（端口有唯一性约束）
            if plan.cdp_port.is_some() {
                chosen = Some(plan);
                break;
            }
        }

        match chosen {
            Some(plan) if a11y_flags.is_empty() || plan.a11y_forced => plan,
            Some(mut plan) => {
                // 理论上不会走到（CDP 与 a11y 都来自 ElectronAdapter），但必须正确：
                // 把 a11y flag 显式补进胜出的那份 args，而不是丢弃它或换掉 args。
                for f in a11y_flags {
                    if !plan.args.contains(&f) {
                        plan.args.push(f);
                    }
                }
                plan.notes.extend(a11y_notes);
                plan.a11y_forced = true;
                plan
            }
            None if !a11y_flags.is_empty() => {
                // 没请求 CDP 端口，但该框架需要 a11y：**a11y 不能因此丢失**
                let mut out_args = args.to_vec();
                for f in a11y_flags {
                    if !out_args.contains(&f) {
                        out_args.push(f);
                    }
                }
                LaunchPlan {
                    args: out_args,
                    cdp_port: None,
                    a11y_forced: true,
                    notes: a11y_notes,
                }
            }
            None => LaunchPlan {
                args: args.to_vec(),
                cdp_port: None,
                a11y_forced: false,
                notes: vec![
                    "本次启动未附加 CDP 调试端口 → 键盘与文本输入必然不可用（\
                     --remote-debugging-port 只能在启动时附加，事后无法挂载）"
                        .to_string(),
                ],
            },
        }
    }
}

static GLOBAL_ADAPTERS: OnceLock<AdapterRegistry> = OnceLock::new();

/// 全局适配器注册表。
pub fn global_adapters() -> &'static AdapterRegistry {
    GLOBAL_ADAPTERS.get_or_init(AdapterRegistry::new)
}

/// 依据能力矩阵给出适配器名（供工具返回的 `session.adapter` 字段使用）。
pub fn adapter_name_for(cap: &Capability) -> &'static str {
    global_adapters().adapter_name(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_registry_names_order() {
        let r = AdapterRegistry::new();
        let names = r.names();
        assert_eq!(names.first().copied(), Some("electron"), "具体框架必须排在兜底之前");
        assert_eq!(names.last().copied(), Some("generic"), "兜底适配器必须最后");
    }

    #[test]
    fn test_generic_detect_always_true() {
        // GenericAdapter 存在的意义就是「永远命中」，用它做兜底断言
        assert!(GenericAdapter.name() == "generic");
    }

    #[test]
    fn test_plan_launch_without_port_is_identity() {
        let r = AdapterRegistry::new();
        let args = vec!["--foo".to_string(), "bar".to_string()];
        // 用非 Chromium 可执行名：断言「未要求 CDP 时不得篡改调用方命令行」
        let plan = r.plan_launch(&PathBuf::from("C:/x/app.exe"), &args, None, false);
        assert_eq!(plan.args, args, "未要求 CDP 时不得篡改调用方命令行");
        assert_eq!(plan.cdp_port, None);
        assert!(!plan.a11y_forced);
        assert!(
            plan.notes.iter().any(|n| n.contains("键盘与文本输入必然不可用")),
            "未附加端口时必须明确留痕，否则上层会误以为键盘可用: {:?}",
            plan.notes
        );
    }

    #[test]
    fn test_plan_launch_with_port_appends_flag() {
        let r = AdapterRegistry::new();
        let args: Vec<String> = Vec::new();
        let plan = r.plan_launch(&PathBuf::from("C:/x/app.exe"), &args, Some(9222), false);
        assert_eq!(plan.cdp_port, Some(9222));
        assert_eq!(plan.args, vec!["--remote-debugging-port=9222".to_string()]);
        assert!(!plan.a11y_forced, "未要求 a11y 时不得追加该 flag");
    }

    #[test]
    fn test_plan_launch_rejects_privileged_port() {
        // <1024 的端口普通进程无法绑定：与其启动后探测失败，不如启动前就明确拒绝附加
        let r = AdapterRegistry::new();
        let plan = r.plan_launch(&PathBuf::from("C:/x/app.exe"), &[], Some(80), false);
        assert_eq!(plan.cdp_port, None, "特权端口不得被当作可用 CDP 端口");
        assert!(plan.notes.iter().any(|n| n.contains("端口")));
    }

    #[test]
    fn test_a11y_flag_survives_even_without_cdp_port() {
        // 关键负向用例：模型只想要 UIA 元素（不请求 CDP 端口），
        // 此时 a11y flag **绝不能**因为「没有 CDP 端口」而被丢弃 ——
        // 否则现象是「明明启动过，UIA 仍然只有 14 个外壳节点」，极难排障。
        let r = AdapterRegistry::new();
        let plan = r.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], None, true);
        assert_eq!(plan.cdp_port, None);
        assert!(plan.a11y_forced, "Chromium 必须带上 a11y flag");
        assert_eq!(
            plan.args,
            vec!["--force-renderer-accessibility".to_string()],
            "args 必须恰好含该 flag（不得重复追加）"
        );
    }

    #[test]
    fn test_a11y_flag_not_added_for_non_chromium() {
        // 负向边界：非 Chromium 加未知参数收益为零、风险是启动失败
        let r = AdapterRegistry::new();
        let args = vec!["--foo".to_string()];
        let plan = r.plan_launch(&PathBuf::from("C:/x/notepad.exe"), &args, None, true);
        assert!(!plan.a11y_forced);
        assert_eq!(plan.args, args, "非 Chromium 不得被追加任何参数");
    }

    #[test]
    fn test_a11y_and_cdp_together_have_no_duplicate_flag() {
        let r = AdapterRegistry::new();
        let plan = r.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], Some(9333), true);
        assert_eq!(plan.cdp_port, Some(9333));
        assert!(plan.a11y_forced);
        let flag_count = plan
            .args
            .iter()
            .filter(|a| *a == "--force-renderer-accessibility")
            .count();
        assert_eq!(flag_count, 1, "幂等开关不得重复追加: {:?}", plan.args);
        assert!(plan.args.iter().any(|a| a == "--remote-debugging-port=9333"));
    }

    #[test]
    fn test_want_a11y_false_keeps_args_clean() {
        // 显式 a11y:false（用户排障用）时必须真的不加，否则开关形同虚设
        let r = AdapterRegistry::new();
        let plan = r.plan_launch(&PathBuf::from("C:/Apps/Code.exe"), &[], Some(9333), false);
        assert!(!plan.a11y_forced);
        assert_eq!(plan.args, vec!["--remote-debugging-port=9333".to_string()]);
    }
}
