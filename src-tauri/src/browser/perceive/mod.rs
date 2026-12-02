//! 感知层（Perception Layer）
//!
//! 职责边界：
//! - 负责「把浏览器内部状态转成 LLM 可理解的结构化事实」；
//! - **只读**：本层允许向页面注入只读采集脚本，但**不得派发任何输入事件**
//!   （点击/填写/按键属于 `act` 层）；
//! - 不含动作决策，不知道 Agent 想做什么。
//!
//! 子模块规划：
//! - `model`     统一元素模型（ElementDescriptor / ElementState / Rect / Lod）— 已完成
//! - `dom`       DOM 通道采集器（穿透 shadow / frame，全量采集 + 分页游标）
//! - `a11y_name` accessible name 级联计算
//! - `health`    页面健康态判定（原 evaluator.rs）
//! - `lod`       LOD 分级渲染 + 视觉预算
//! - `ax`        Accessibility 第二通道（阶段 6）

pub mod dom_tree;
pub mod dual_run;
pub mod model;

pub use dom_tree::{DomNodeSnapshot, DomTreeSnapshot, InteractiveKind};
pub use dual_run::{compare, summary_line, DualRunReport};
pub use model::{ElementDescriptor, ElementState, Lod, Obstruction, Rect};

/// P0 双跑开关（2026-12-01）
///
/// 控制是否在 `probe_page` 时额外跑一次 CDP DOM 域采集，并写双跑对比日志。
///
/// - **默认开启**：P0 阶段需要收集足够样本才能判断新方案价值
/// - **零风险**：只读采集 + 结果只进日志 + 异常静默，不影响任何现有行为
/// - **一键关闭**：若发现异常（如拖慢 probe_page），把此常量改为 `false` 即可立即停用
pub const DUAL_RUN_ENABLED: bool = true;
