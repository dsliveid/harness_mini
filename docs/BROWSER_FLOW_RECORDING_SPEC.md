# 浏览器调试流程固化规范（browser_flow）

> 建立于 2026-12-02。**2026-12-03 重大修订：存储维度由 `host` 改为 `app`**（见 §3、§4.4），
> 并新增体积治理契约（§4.2 pitfalls 上限、§4.3 load 返回瘦身）。
> 本章节口径已全面取代旧版「按站点分组」描述。
> 本文档是 `save_browser_flow` / `load_browser_flow` / `list_browser_flows` / `browser_set_secret`
> 四个工具的**权威验收依据**。实现：`src-tauri/src/browser/flows.rs`。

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
| ~~登录 SOP~~ | ~~`.harness/login_sop.md`~~ | **已于 2026-12-03 删除**，理由见 §6.1 | — |
| 凭据 | `.harness/browser_secrets.json` | 工作区 × KEY（推荐 `<app>.<KEY>`） | ❌ 只存值 |
| 调试日志 journal | `.harness/journal/*.jsonl` | 会话 × 时间序，8MB 轮转 | ❌ 流水日志，只给人看 |
| memory / plans | `.harness/memory/`、`.harness/plans/` | 工作区 × category/title | ❌ 技术事实，非操作序列 |

**结论：缺的正是「app × 业务模块」这一维，且存的必须是 `browser_batch` 原生 steps。**

## 3. 存储布局与格式

```text
.harness/browser_flows/<app_slug>/<flow_slug>.md
```

- `app_slug = sanitize_app_name(app)`：**默认取当前主对话所属项目的目录名**（如 `harness_go`），
  也允许显式命名细分（如 `harness_go-admin`）。允许中文，只禁 `/ \ : * ? " < > |` 与控制字符，
  空格转 `-`。
- `flow_slug`：允许中文（业务模块名天然是「新增机构」这类），禁字符同上。
- **`host` 不参与路径**（2026-12-03 修订）。同一 app 用 `127.0.0.1:5611` 或 `192.168.200.97:5611`
  访问，永远只有一份流程文件；访问过的地址累积进 frontmatter 的 `origins` 列表。
- frontmatter 额外记录 `app_path`（项目绝对路径，**app 的真正唯一键**，用于区分同名不同路径的项目）。

> ⚠️ 旧版曾用 `host_slug`（`127.0.0.1_8080`）当目录名，因为 Windows 禁止目录名含 `:`。
> 该方案已废弃：它不是「避免非法字符」的问题，而是把运行时地址误当成了资产主键，
> 导致同一站点裂成多个目录（事故复盘见 §4.4）。

文件结构：

```markdown
---
flow: 登录
app: harness_go
app_path: F:\WorkSpace\Other\harness_go
origins:
  - 192.168.200.97:5611
  - 127.0.0.1:5611
goal: 登录系统
url: http://192.168.200.97:5611/
created_at: 2026-12-03 10:39:42
updated_at: 2026-12-03 10:39:42
success_count: 3
steps_count: 7
---

# 浏览器调试流程：登录

## 所属 app
## 已验证的访问地址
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
>
> `origins` 是 **YAML 列表**，`parse_frontmatter` 已支持标量与列表两种形态——
> 旧解析器只认 `key: value` 单行，会把 `- x` 丢弃，改维度时必须同步改解析器。

## 4. 更新语义

同名同 app 再次保存即更新：

| 字段 | 行为 |
|---|---|
| `steps` | **整体覆盖**（以最新跑通的为准） |
| `pitfalls` | **合并去重 + 双上限淘汰**（详见 §4.2） |
| `origins` | **幂等追加**（同 app 换地址访问只累积，不重复、不分文件） |
| `success_count` | +1 |
| `created_at` | 保留首次时间 |
| `app_path` | 保留首次记录的项目路径（非空优先） |
| `goal` / `url` / `selectors` / `notes` | 本次为空则沿用历史值 |

steps 数量变化时会追加一条 warning 回执，提醒「序列已整体覆盖」。

## 4.2 体积治理：pitfalls 双上限（2026-12-03）

**问题定位**：三个可变字段的累积行为各不相同，只有 `pitfalls` 无界——

| 字段 | 语义 | 是否有界 |
|---|---|---|
| `steps` | 整体覆盖（`steps.len()` 直接替换） | ✅ 天然有界 |
| `origins` | 幂等追加 | ✅ 上限 = 该 app 的地址数（实践 2~3 条） |
| `pitfalls` | 合并去重，但**只增不减** | ❌ **会随调试次数无限增长** |

**治理**（`flows.rs::clamp_pitfalls`）：

| 常量 | 值 | 语义 |
|---|---|---|
| `MAX_PITFALLS` | 40 | 条数上限 |
| `MAX_PITFALLS_CHARS` | 8000 | 字符总量上限（含换行分隔） |

淘汰策略：**从头部丢最老的**。不做时间戳排序——frontmatter 无逐条时间，
但新条目一律 append 到尾部，因此「从头部丢」恒等于「丢最老」，保证最新写入必然存活。
两轮淘汰（先条数、后字符）都从头部丢。极端情形（单条自身超 8000 字符）用
`chars().take(n)` 截断，**保证字符边界安全**。

淘汰发生时回执追加 warning：「pitfalls 已达上限…已淘汰 N 条最早的避坑记录」。

## 4.3 `load_browser_flow` 返回体积契约（2026-12-03）

**问题定位**：旧实现返回末尾附「以下是完整流程文档：{content}」，导致
**steps JSON / pitfalls / frontmatter 各出现两次**。以实测 4496 字节的 `登录.md` 估算：
必要信息约 3200 字节，实际返回约 7700 字节，**冗余约 58%**。更糟的是该返回被判
`FoldKind::NonReFetchable`，超 12000 字符会额外落盘全量副本 —— 冗余再被写一遍盘。

**现行契约**（由纯函数 `flows::render_load_response` 单点负责，便于测试守护）：

```text
### 已载入调试流程：<flow> @ app <app>
- 目标 / 入口 URL / 已验证地址 / 步骤数 / 累计成功 / 更新于
[origin 未登记警告，条件输出]

⚠️ 回放须知：...若某步失效，只针对失败那一步局部修正后单独重发该步...

```json
{steps}          ← 唯一一份
```

### 关键避坑
{pitfalls}       ← 唯一一份

### 选择器备忘    ← 仅当存在
### 备注          ← 仅当存在
```

**明确的禁止项**：

- ❌ 不得附 frontmatter 原文
- ❌ 不得二次出现 steps JSON 或 pitfalls
- ❌ 不得输出空的「选择器备忘」/「备注」占位标题

**「只改失败那一步」的用意**：A 回放首步失败后模型常倾向整段重发全部 N 步，
流程越长冗余越重。回放须知显式要求只重发失败步。

### 4.3.1 为什么不把 `flow` 设为必填（2026-12-03 决策）

曾评估「强制 `flow` 必填以杜绝拉全索引」，**结论是不做**，理由：

1. **不传 flow 的降级是有价值行为**：Agent 刚进新模块时常不知道流程叫什么
   （可能叫「登录」也可能叫 `login`），一次 `load_browser_flow()` 同时完成
   「查索引 + 知道候选名」，比强制先调 `list_browser_flows` 再调 `load_browser_flow`
   **少一次工具往返**（每次往返都含一轮 LLM 上下文重算，代价高于索引本身）。
2. **索引已被瘦身**：`list_flows` 现在走 `read_flow_meta`（流式只读头部）、
   不含 pitfalls、不含正文，不存在「拉全索引撑爆上下文」的风险。
3. **报错体验更差**：改成必填后返回「缺少必需参数 flow」，Agent 还得再想一次。

**替代做法**：只在索引返回末尾追加一行轻量引导
「已知流程名时请直接传 `flow="<名称>"` 一步取回 steps，可省去先拉索引的往返」——
零破坏性，把优化选择权交给 Agent。

**索引侧的配套优化**：`list_flows` 改用 `read_flow_meta`（`BufReader` 逐行读，
**读到闭合的 `---` 立即 `break`**，后面再长的正文一个字节都不读），消除
「40 个 flow = 40 次全文读」的 N+1 放大。索引展示不需要 pitfalls，该路径下
`FlowMeta.pitfalls` 恒为空。

> 修正记录（2026-12-03）：首版 `read_flow_meta` 是 `read_to_string` 读全文后再截头部，
> 注释称「不读正文」但实际 IO 未省，只是省了 `body_pitfalls` 的 CPU 解析。
> 单 flow 文件完全可能涨到 20~30 KB（pitfalls 上限 8000 字符 + 长 steps），
> 已改为流式读取，用例 `test_read_flow_meta_streams_and_ignores_body_dashes`
> 用 20KB+ 正文（含正文内 `---` 分割线与伪造字段）锁死该行为。

## 4.4 为什么改为 app 维度（2026-12-03 事故复盘）

**事故现场**：会话 `ad6d577224824850a250fbf187e20e6a` 固化时 Agent 显式传了
`host=192.168.200.97`（漏端口），而 `url` 是 `http://192.168.200.97:5611/`，
落盘成 `.harness/browser_flows/192.168.200.97/登录.md`。后续会话
`732892756f244bfab688d8533d41bf86` 按 URL 派生 host = `192.168.200.97:5611`，
路径变成 `192.168.200.97_5611/登录.md`，连续三次 `load_browser_flow` 全部读取失败。
**在 `list_flows` 索引里明明能看到「192.168.200.97 登录」，load 却说不存在** —— 这就是分叉。

**修复路径（两阶段，第一阶段已被第二阶段取代）**：

| 阶段 | 做法 | 结论 |
|---|---|---|
| 一版（已废弃） | 在 host 维度内做「同站等价」兜底：`canonical_save_host` + `find_equivalent_host_dir` + `hosts_equivalent`，靠目录名/`_`→`:` 还原/frontmatter 反推三级启发式去猜「两个目录是不是同一个站」 | **治标不治本**：本质仍是「拿运行时地址当资产主键」，只是给错误设计打补丁；换 IP 段就又要重新固化 |
| **现行版（2026-12-03）** | **升维为 `app` 一级维度，host 彻底退出存储路径** | 从根上消灭分叉：同一 app 任何地址只有一份文件，地址只进 `origins` |

**核心洞察**：`host` 是**运行时入参**，流程库是**跨运行累积的资产**。把运行时变量放进资产主键，
就必然出现「同一份流程被反复固化」。用户的真实诉求是「测这个程序」，与「它在哪个 IP 上」是两件事。

**app 解析规则（用户 2026-12-03 明确）**：

1. **默认 app = 当前主对话所属项目的目录名**（经 `session.project_id` → `project.path` 派生）；
2. 显式传 `app` 时，先在「当前项目 + 关联项目（`project_links`）」范围内匹配，未命中则按名字直接用；
3. **不同 app 的 host 允许重复**，因此**绝不做任何跨 app 的 host 反查**——自动按当前 app 读写即可；
4. 默认只加载/使用当前 app 的流程，完全不在意其他 app 的流程（仅用一行提示告知「还存在其他 app」）。

**回放安全红线（升维自旧版「严禁跨 host 复用」）**：

- `load` 只在目标 app 目录内查找，**绝不跨 app 兜底**
- `load` 成功后若当前页面 host 不在该 flow 的 `origins` 内 → 追加**不阻断的风险提示**
  （同 app 换地址是合法场景，但要提醒 Agent 先用少量步骤试跑）
- 不同 app 即使 host 完全相同也互不可见（这是本次事故最关键的防护点）

## 5. 硬性约束（禁回退条款）

1. **只在 Agent 显式调用时落盘**：`browser_batch` 成功路径上**不写任何文件**。
   用户明确要求「我主动调用工具才保存或者更新流程」，不得引入隐式自动保存。
2. **严禁跨 app 复用**：`read_flow` 未命中必须返回明确错误「app `X` 暂无流程 `Y`」，
   绝不静默 fallback 到其它 app。把 A 系统的选择器用在 B 系统上比不存更危险。
   尤其注意：**不同 app 的 host 可能完全相同**，任何基于 host 的跨 app 归并都是错误设计。
3. **host 不得进入存储路径**：`app` 是一级维度、`flow` 是二级维度，共两层且只有两层。
   新增任何一级维度都必须重走本规范的评审。
4. **严禁明文口令**：`save_flow` 会扫描 `fill`/`type` 步骤，若 value 不含 `${secret:`
   且 target/desc 含 password/pwd/密码/token/secret 等字样，追加告警。仅告警不阻断（避免误伤
   普通输入框），但必须在回执中显式提示。

## 6. 登录流程与凭据（2026-12-03 重构）

### 6.1 `login_sop.md` 已删除（死代码 + 内容有害）

**删除依据**（实测 grep 全库确认）：

- `login_sop.rs::auth_required_message` 在 `src-tauri/src` **生产链路上零调用点**，
  仅被自身 `#[cfg(test)]` 调用；`ensure_sop` 的唯一调用者是它，因此也是死代码。
- 磁盘反证：已跑过完整登录调试的 `harness_go` 工作区里 **不存在** `.harness/login_sop.md`，
  证明 `ensure_sop` 从未被触发过。
- **模板内容本身有误导性**：教 Agent 用 `wait_for_url` 断言登录成功，而 SPA 登录后 URL 恒定不变，
  该断言永远超时（这正是实测事故的核心坑之一）；还用 `input[name=username]` 定位，
  而目标系统的输入框没有 name/label/id。

**能力零损失**：冷启动引导由 `load_browser_flow` / `read_flow` 的未命中回执承担
（会列出该 app 已固化流程 + 流程库现有 app）；登录知识由真实的 `login.md` 承载。

### 6.2 `${secret:KEY}` 链路已闭环

`credential::save_secret` 此前**没有任何生产调用点**（只有单测），导致文档、告警、
Composer 文案都在推荐 `${secret:}`，而 Agent 无处写入实际口令 —— 要么写明文（被告警），
要么编一个永远查不到的 KEY（按空值填充，登录静默失败）。

现已新增 `browser_set_secret(key, value, app?)` 工具：

- 明文只在内存短暂存在，AES-256-GCM 加密后落盘，**任何回执与日志都不回显明文**
- KEY 命名推荐 `<app>.<KEY>`（如 `harness_go.ADMIN_PWD`）；未带前缀时自动补当前 app 前缀
- `load_secret` 回退链：精确命中 → 裸 KEY 唯一回退到 `.<KEY>` 后缀 → 多候选时报歧义错误
  （**绝不在多 app 冲突时乱填**，避免把 A 系统口令填到 B 系统）

## 7. 验证清单

- `cargo test --manifest-path src-tauri/Cargo.toml --lib browser::flows`（11 项）
  - `test_host_from_url`：URL → host 派生（含端口、大小写、无 scheme）
  - `test_sanitize_names`：host/flow/**app** 名称清洗（中文放行、路径分隔符拒绝）
  - `test_merge_origin_is_idempotent`：origins 幂等追加（重复不产生重复条目，空值不记录）
  - `test_origin_is_known`：回放反向校验的地址匹配
  - `test_same_app_multiple_origins_single_file`：**核心回归**——同一 app 用两个地址 save 只有一份文件、origins 累积两条
  - `test_cross_app_isolation_with_same_host`：**核心回归**——两个 app 用相同 host 也互不可见，未命中明确报错
  - `test_plaintext_secret_warning`：明文口令告警
  - `test_save_then_read_roundtrip`：落盘→回读一致 + 回放 json 可解析
  - `test_update_overwrites_steps_and_merges_pitfalls`：更新语义
  - `test_list_flows_index`：只列当前 app + 提示其他 app 存在
  - `test_list_flows_empty_app_reports_candidates`：当前 app 无流程时给出候选并明示禁止跨 app
  - `test_pitfalls_count_capped_drops_oldest`：pitfalls 超 40 条时淘汰最老、最新必存活、回执含告警
  - `test_pitfalls_char_cap_trims_from_head`：字符总量超 8000 时继续从头部淘汰
  - `test_pitfalls_single_huge_entry_is_char_truncated`：单条超上限用 `chars().take` 截断（不切汉字）
  - `test_extract_section`：段落提取（中文/末段/缺失返回 None）
  - `test_read_flow_meta_reads_frontmatter_only`：只读 frontmatter、pitfalls 恒空、缺文件返回 None
  - `test_read_flow_meta_streams_and_ignores_body_dashes`：**流式读取**——20KB+ 正文（含正文内 `---` 与伪造 `flow:` 行）不影响元数据
  - `test_read_flow_meta_without_frontmatter_returns_none`：无 frontmatter 文件返回 None
  - `test_read_flow_meta_broken_frontmatter_does_not_panic`：只有起始 `---` 无闭合时不 panic，尽力解析
  - `test_app_dir_path_consistency`：`app_dir` / `flow_path` / `list_flow_names` 路径一致，非法 app 名报错
  - `test_load_response_has_no_duplicated_content`：**体积契约**——无 frontmatter 原文、steps/pitfalls 各只出现一次、含「只改失败那一步」指引
  - `test_load_response_omits_empty_sections`：无 selectors/notes 时不输出空占位标题
- `cargo test --manifest-path src-tauri/Cargo.toml --lib browser::credential`（含
  `test_bare_key_falls_back_to_app_prefixed`：裸 KEY 唯一回退 + 多候选报歧义）
- `cargo check --manifest-path src-tauri/Cargo.toml`

## 8. 典型使用序列

```text
首次调试（当前项目 = harness_go，无需传 app）：
  browser_navigate(url) → probe_page → browser_batch(试错) → 跑通
  → save_browser_flow(flow="新增机构", goal="...", steps=[<跑通的序列>], pitfalls=["..."])
  （app 自动 = harness_go；host 自动记入 origins）

登录前先落凭据（一次即可）：
  browser_set_secret(key="ADMIN_PWD", value="...")   → 自动存为 harness_go.ADMIN_PWD
  steps 里用 ${secret:ADMIN_PWD} 引用（回显一律 ***）

下次调试（同一 app 同一模块，换 IP 也不用重存）：
  browser_navigate(url) → load_browser_flow(flow="新增机构")  ← 一步拿回 steps
  → browser_batch(返回的 steps)                              ← 零转换回放
  （若某步失效，只修正该步并单独重发该步，不要重发全部步骤；修好后 save_browser_flow 覆盖更新）

跨项目调试（要把流程存到关联项目）：
  save_browser_flow(app="harness_go-admin", flow="导出报表", ...)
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
