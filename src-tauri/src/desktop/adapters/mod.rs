//! # 适配器集合
//!
//! 每个子模块对应**一类框架**。新增框架只需在此处挂一行 `pub mod`，
//! 并在 [`super::adapter::AdapterRegistry::new`] 里按优先级注册，核心链路无需改动。

#![cfg(windows)]

pub mod electron;
