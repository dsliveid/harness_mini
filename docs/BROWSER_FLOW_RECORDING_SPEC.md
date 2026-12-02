# 浏览器调试流程固化规范（browser_flow）

> 建立于 2026-12-02。本文档是 `save_browser_flow` / `load_browser_flow` / `list_browser_flows`
> 三个工具的**权威验收依据**。实现：`src-tauri/src/browser/flows.rs`。

## 1. 要解决的问题（痛点原话）

> 「目前模块调试让 Agent 调试太麻烦了，每次都需要去探查控件类型和操作方法，但是我发现在同一个对话里面，操作同一个模块，Agent 第二次操作就会变得很容易。」

根因定位（已核实）：

| 现象 | 真实原因 |
|---|---|
| 同会话第二次很容易 | `browser/session.rs` 的元素 ref 地图与页面状态缓存还热着，不需要重新 `probe_page` |
| 换会话/换模块就归零 | 上述缓存是**进程内会话级**的，没有任何持久化 |
| 只能反复试错 | `browser_batch` 的 `steps[]` 序列**从未被落盘过**——项目里没有任何「可回放操作序列」形态的存储 |

## 2. 现有持久化机制的维度审计（为何不能复用）

| 机制 | 落盘位置 | 维度 | 可回放 steps？ |
|---|---|---|---|
| `save_skill` / `run_skill` | `.harness/skills/<name>/SKILL.md` | 工作区 × 技能名（`sanitize_skill_name` 仅允许 ASCII，中文名直接报错） | ❌ 存的是可执行脚本/命令 |
| 登录 SOP | `.harness/login_sop.md` | 工作区 × **全局单文件**，无站点维度 | ⚠️ 半可回放，只覆盖登录，且无回写入口 |
| 凭据 | `.harness/browser_secrets.json` | 工作区 × 扁平 KEY | ❌ 只存值 |
| 调试日志 journal | `.harness/journal/*.jsonl` | 会话 × 时间序，8MB 轮转 | ❌ 流水日志，只给人看 |
| memory / plans | `.harness/memory/`、`.harness/plans/` | 工作区 × category/title | ❌ 技术事实，非操作序列 |

**结论：缺的正是「站点 × 业务模块」这一维，且存的必须是 `browser_batch` 原生 steps。**

## 3. 存储布局与格式

```text
.harness/browser_flows/<host_slug>/<flow_slug>.md
```

- `host_slug = host_dir_name(host)`：由 host 派生。**Windows 文件系统禁止目录名含 `:`，
  实测报 `os error 267 目录名称无效`**，故 `127.0.0.1:8080` → `127.0.0.1_8080`
  （踩坑记录：初版直接用 host 原文当目录名，全部落盘失败）。
- `flow_slug`：允许中文（业务模块名天然是「新增机构」这类），只禁 `/ \ : * ? " < > |` 与控制字符，
  空格转 `-`。
- frontmatter 保留**原始 host 原文**，索引展示用原文而非 slug。

文件结构：

```markdown
---
flow: login
host: 127.0.0.1:8080
goal: 登录系统
url: http://127.0.0.1:8080/#/login
created_at: 2026-12-02 15:55:09
updated_at: 2026-12-02 15:55:09
success_count: 3
steps_count: 7
---

# 浏览器调试流程：login

## 目标 / ## 入口 URL
## 回放（可直接交给 browser_batch）
```json
{ "steps": [...], "detail": "diff" }
```
## 关键避坑
- ...
## 选择器备忘
## 备注
```

> **关键契约**：`## 回放` 段落的 json 块与 `browser_batch` 入参**同构**，
> Agent 可零转换复制回放。`extract_steps_json()` 负责稳定提取。

## 4. 更新语义

同名同 host 再次保存即更新：

| 字段 | 行为 |
|---|---|
| `steps` | **整体覆盖**（以最新跑通的为准） |
| `pitfalls` | **合并去重**（历史踩坑永不丢失） |
| `success_count` | +1 |
| `created_at` | 保留首次时间 |
| `goal` / `url` / `selectors` / `notes` | 本次为空则沿用历史值 |

steps 数量变化时会追加一条 warning 回执，提醒「序列已整体覆盖」。

## 5. 硬性约束（禁回退条款）

1. **只在 Agent 显式调用时落盘**：`browser_batch` 成功路径上**不写任何文件**。
   用户明确要求「我主动调用工具才保存或者更新流程」，不得引入隐式自动保存。
2. **严禁跨 host 复用**：`read_flow` 未命中必须返回明确错误「该站点暂无流程 `X`（host）」，
   绝不静默 fallback。把 A 系统的选择器用在 B 系统上比不存更危险。
3. **严禁明文口令**：`save_flow` 会扫描 `fill`/`type` 步骤，若 value 不含 `${secret:`
   且 target/desc 含 password/pwd/密码/token/secret 等字样，追加告警。仅告警不阻断（避免误伤
   普通输入框），但必须在回执中显式提示。

## 6. 与登录流程的联动

`login_sop.rs::auth_required_message` 的处理步骤已改为：

1. **先调 `load_browser_flow(flow="login", host="<当前host>")`** —— 命中则直接按 steps 回放，不重探控件；
2. 未命中才读 `.harness/login_sop.md` 模板；
3. 登录跑通后**主动调用 `save_browser_flow(flow="login")`** 固化。

即：`login` 只是流程库里的一个内置 flow 名，与日常模块调试共用同一条链路，
`login_sop.md` 降级为「首次进入该系统时的兜底模板」。

## 7. 验证清单

- `cargo test --manifest-path src-tauri/Cargo.toml --lib flows`（7 项）
  - `test_host_from_url`：URL → host 派生（含端口、大小写、无 scheme）
  - `test_sanitize_names`：host/flow 名称清洗（中文放行、路径分隔符拒绝）
  - `test_plaintext_secret_warning`：明文口令告警
  - `test_save_then_read_roundtrip`：落盘→回读一致 + 回放 json 可解析
  - `test_update_overwrites_steps_and_merges_pitfalls`：更新语义
  - `test_cross_host_miss_is_explicit_error`：跨 host 未命中必须明确报错
  - `test_list_flows_index`：索引按站点分组 + 展示原始 host
- `cargo check --manifest-path src-tauri/Cargo.toml`

## 8. 典型使用序列

```text
首次调试：
  browser_navigate(url) → probe_page → browser_batch(试错) → 跑通
  → save_browser_flow(flow="新增机构", goal="...", steps=[<跑通的序列>], pitfalls=["..."])

下次调试（同一站点同一模块）：
  browser_navigate(url) → load_browser_flow(flow="新增机构")  ← 一步拿回 steps
  → browser_batch(返回的 steps)                              ← 零转换回放
  （若站点改版导致某步失效，只局部修正该步，再 save_browser_flow 覆盖更新）
```

## 9. 前端快捷指令（2026-12-02 追加）

三个工具已接入 `src/components/Composer.tsx` 的 `SLASH_COMMANDS` 斜杠指令注册表
（输入框输入 `/` 即弹出「快捷指令」菜单，Enter/Tab 选中后变为可 Backspace 删除的标签态）：

| 指令 | 对应工具 | 正文参数 | `requireBody` |
|---|---|---|---|
| `/flow:存` | `save_browser_flow` | 可选，流程名/模块名 | false（留空则固化「本会话刚跑通的流程」） |
| `/flow:读` | `load_browser_flow` | 可选，流程名（留空返回站点索引） | false |
| `/flow:列表` | `list_browser_flows` | 可选，站点 | false |

设计要点：

- 三条指令的 `buildMessage` 都会写入**强引导语**（如「直接回放，不要重新 probe_page」「步骤必须来自已验证跑通的序列」「务必填 pitfalls」），
  确保用户一点即触发正确行为，而不是把工具名丢给模型自由发挥。
- 均设 `requireBody: false`：这三个动作的最常见用法就是「无正文直接执行」，强制正文会白白拦住用户。
- 命名空间统一用 `/flow:` 前缀，与既有 `/jev:` 保持一致风格，且不与 `/goal`、`/best`、`/init`、`/compact` 的令牌前缀冲突
  （`SLASH_TOKEN_ALT` 按长度降序拼装，`/flow:列表` 等长令牌优先匹配）。
- 图标取自 `./Icons`（`Save` / `BookOpen` / `List`），配色分别为 cyan / indigo / slate，与既有指令的视觉区分度足够。
