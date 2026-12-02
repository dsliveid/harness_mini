# 浏览器登录态：不保留任何登录态（No-Auth-Persistence）规范

> ⚠️ **本文已取代 2026-12-02 早前的「Cache-Only Auth」方案**：原文主张「免登唯一通道 = 持久化
> profile 原生缓存」，该主张已按用户后续指令**整体废弃**。现行决策为「浏览器完全不保留登录态」，
> 详见下文。

| 项目 | 内容 |
| :--- | :--- |
| **创建时间** | 2026-12-02（初版 Cache-Only Auth）→ 2026-12-02 修订（No-Auth-Persistence） |
| **状态** | 生效（取代 StorageState 快照网关、过期凭据自愈、以及持久化 profile 缓存免登） |
| **取代关系** | 本文取代 [`BROWSER_STABILITY_GOVERNANCE_AND_DETERMINISTIC_AUTH_KNOWLEDGE.md`](BROWSER_STABILITY_GOVERNANCE_AND_DETERMINISTIC_AUTH_KNOWLEDGE.md) 中「确定性 StorageState 全状态网关」相关章节，以及 `docs/BROWSER_BATCH_AND_SNAPSHOT_DIFF_SPEC.md` 中登录态快照相关内容 |
| **涉及模块** | `src-tauri/src/browser/*`、`src-tauri/src/commands.rs`、`src-tauri/src/lib.rs`、`src/components/BrowserInspector.tsx`、`src/components/AuthCard.tsx`、`src/ipc.ts`、`src/types.ts`、`src/store.ts` |

---

## 1. 需求与决策演进

### 1.1 第一阶段（同日早前，已废弃）

> 「只保留缓存功能，和正常浏览器一样，登录后下次进入浏览器如果登录没有过期则无需再次登录；但是取消自动登录功能。」

按此实现了「有头模式下固定复用 `.harness/browser_profile`，靠浏览器原生缓存保持登录态」。

### 1.2 第二阶段（现行，2026-12-02 最终指令）

> 「取消当前 token 缓存的流程，也取消头部的登录提示。」

**该指令推翻了第一阶段的缓存免登方案。** 最终结论：

| 决策项 | 结论 |
| :--- | :--- |
| token / 登录态缓存 | **完全取消**。浏览器不保留任何登录态 |
| 持久化 profile 复用 | **删除**。有头窗口也改用一次性临时目录 `gui_{uuid}`，关闭即清理 |
| StorageState 快照机制 | **完全删除**（固化 / 注入 / 清除 / 摘要查询，前后端一并移除） |
| 过期凭据自愈 | **完全删除**（不再自动清 Cookies / WebStorage / IndexedDB / Cache） |
| 自动保存快照 | **完全删除**（导航后、批次登录成功后、关闭浏览器时均不再落盘） |
| 视窗未登录提示横幅 | **完全删除**。不再渲染「页面处于未登录态（理由: …）」 |

---

## 2. 终态行为

1. 每次启动浏览器都是**全新干净 profile**：无 Cookie、无 LocalStorage、无 IndexedDB、无磁盘缓存残留。
2. 关闭浏览器即删除临时 profile 目录，**不存在跨会话保留的 token**。
3. 视窗面板**不提示**登录状态；页面是否已登录由用户直接观察网页截图判断。
4. Agent 执行 `browser_navigate` 时只做纯导航，不注入任何凭据。
5. 不再存在幽灵 token 白屏问题（因为根本不会有残留 token）。

**代价（明确接受）**：同一站点的每次新会话都需要重新登录，没有免登能力。

---

## 3. 关键实现约束（禁止回退）

### 3.1 profile 必须是一次性临时目录

`BrowserSession::launch()` 有头分支：

```rust
let profile_dir = super::fs_probe::resolve_writable_dir(None, "harness_browser_gui")
    .join(format!("gui_{}", uuid::Uuid::new_v4().simple()));
```

- **严禁**改回复用 `<workspace>/.harness/browser_profile` 之类的固定目录。
- 无头 daemon 链路（`transport/daemon.rs`）本就按 `harness_browser_daemon_{PID}` 命名，
  且遇到 `ExitCode 21` 会切到全新临时目录，天然满足「每次全新」，无需改动。

### 3.2 关闭时必须清理

`BrowserSession::close()` 对 `profile_dir` **无条件** `remove_dir_all`。

早期曾用 `is_persistent_profile_dir()` 判定「持久化目录不删」，该函数已随缓存方案一并删除，
**不得重新引入**。

### 3.3 导航链路必须是纯导航

`navigate()` 只允许：`Page.navigate` → 等待 `readyState complete` → 缓冲 mount →
`Page.bringToFront` / 焦点模拟 → `get_debug_state()`。

**禁止**附加：凭据预注入、`addScriptToEvaluateOnNewDocument` 注入、过期凭据自愈、快照读写。

### 3.4 已删除的接口（勿再新增）

| 层 | 已删除符号 |
| :--- | :--- |
| Rust 模块 | `browser/storage.rs` 整个模块（`StorageState`、`save_storage_state`、`restore_storage_state`、`clear_storage_state`、`get_storage_state_summary`、`ensure_gitignore_entries`、`resolve_storage_workspace` 等） |
| Rust 会话 | `BrowserSession::purge_auth_state`、`navigate_raw`、`is_persistent_profile_dir` |
| Tauri 命令 | `save_browser_storage_state`、`restore_browser_storage_state`、`get_browser_storage_state_summary`、`clear_browser_storage_state` |
| 前端 IPC | `ipc.saveBrowserStorageState` / `restoreBrowserStorageState` / `getBrowserStorageStateSummary` / `clearBrowserStorageState` |
| 前端类型 | `types.ts` 的 `StorageStateSummary`；`store.ts` 中 `browserInspectorTab` 的 `"storage" \| "auth"` 取值 |

### 3.5 前端信息架构

- `BrowserInspector` 仅保留 5 个 Tab：`视窗与接管` / `交互元素` / `数据与表格` / `控制台异常` / `网络请求异常`。
- 视窗 Tab **不渲染** `Unauthenticated` 横幅（登录提示已取消）。
- 视窗 Tab 仍保留 `ActionBlocked`（机构/组织选择弹窗）与 `Error`（HTTP 异常）提示块——
  它们描述页面客观异常，与登录态无关。
- `AuthCard`（对话内卡片）只保留「打开浏览器视窗人工登录」一个动作。

> 注：后端 `evaluator.rs` 仍会计算 `PageHealthState::Unauthenticated`，用于 Agent 侧判断
> 是否需要登录 SOP；只是**前端不再渲染它**，两者不要混淆。

---

## 4. 历史遗留文件说明

- `.harness/browser_profile/`：旧持久化 profile 目录，机制删除后**不再被任何代码使用**，
  可按需手工清理，系统不会主动删除用户数据。
- `.harness/storage_states/*.json`：旧快照文件，同样不再被读取。

---

## 5. 验证清单

- [ ] 视窗面板不再出现「页面处于未登录态（理由: url_redirect）」黄条。
- [ ] 关闭浏览器后重新打开，登录态不保留（每次全新 profile）。
- [ ] 面板无「登录态」Tab，无 SOP/测试规范长文案。
- [ ] 全仓 grep 代码路径：`storage_state|StorageState|purge_auth_state|is_persistent_profile_dir|browser_profile` 零命中。
- [ ] `cargo check` 与 `npx tsc --noEmit` 均通过。

