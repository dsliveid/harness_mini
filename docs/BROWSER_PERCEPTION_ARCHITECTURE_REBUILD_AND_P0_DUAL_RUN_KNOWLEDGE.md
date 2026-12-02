# 浏览器元素感知架构重构与 P0 双跑验证知识文档 (BROWSER_PERCEPTION_ARCHITECTURE_REBUILD_AND_P0_DUAL_RUN_KNOWLEDGE)

| 项目 | 内容 |
| --- | --- |
| 文档名称 | 浏览器元素感知架构重构与 P0 双跑验证知识文档 |
| 英文代号 | `BROWSER_PERCEPTION_ARCHITECTURE_REBUILD_AND_P0_DUAL_RUN_KNOWLEDGE` |
| 文档版本 | v1.0 |
| 状态 | **P0 已实现并首轮实测；P0.2 修复待重跑验证；P1~P4 待决策** |
| 创建时间 | 2026-12-01 |
| 关联规范 | [`BROWSER_BATCH_RELIABILITY_AND_SEMANTIC_PROBE_KNOWLEDGE.md`](BROWSER_BATCH_RELIABILITY_AND_SEMANTIC_PROBE_KNOWLEDGE.md)（语义感知加固的前置历史） |
| 关联规范 | [`BROWSER_BATCH_AND_SNAPSHOT_DIFF_SPEC.md`](BROWSER_BATCH_AND_SNAPSHOT_DIFF_SPEC.md)（`browser_batch` 工具契约） |
| 关联计划 | `.harness/plans/20261201-P0-接入CDP-DOM域稳定节点树与双跑对比验证.md`（已完成） |
| 关联模块 | `src-tauri/src/browser/perceive/`（`model.rs` / `dom_tree.rs` / `dual_run.rs`）、`batch.rs`、`dom_script.rs`、`session.rs` |
| 文档性质 | **架构决策 + 实战复盘型知识文档**：记录技术路线失效点、选型依据、实施踩坑与后续路线图 |
| 运行位置 | `F:\WorkSpace\Other\harness_mini` |

---

## 一、为什么需要这份文档

浏览器自动化经过 **18 轮增量修复**（从「浏览器可见性三期」到「外部时间条件治理十八期」）后，同一类问题仍在反复出现：

- 「让选第一个机构，结果进了第三个」
- 「点日期，结果点到弹窗外的查询条件」
- 「下拉列表选不上」

每一轮都能定位到一个具体 bug 并修复，但**下一种变体很快又出现**。这说明问题不在某个具体 bug，而在于**技术路线本身已经到达能力上限**。

本文档记录：

1. 为什么判定「堆叠式修复已不可持续」（客观数据）
2. 业界方案对标与技术差距定位
3. 重构方案与分阶段路线
4. P0 阶段实施中的三次踩坑（有复用价值）
5. 后续 P1~P4 的决策依据

**核心结论：Agent 的操作失准，根因是「元素感知层用启发式猜测替代了浏览器的确定事实」。**

---

## 二、现状诊断：为什么说「堆叠式修复已到上限」

### 2.1 代码规模（客观数据）

| 文件 | 行数 | 实际承担的职责 |
| --- | --- | --- |
| `batch.rs` | 2827 | op 分发 + 结果渲染 + 重试策略 + 诊断落盘 + schema 文案 |
| `dom_script.rs` | 2690 | **所有**内联 JS 字符串拼接（10+ 个巨型脚本） |
| `session.rs` | 2369 | CDP 会话 + 点击 + 填值 + 等待 + 六十余轮补丁 |
| 其余 14 个文件 | ~3800 | |
| **合计** | **11706 行** | **前三个占 67%** |

每次修复都是往这三个文件里继续加 `if`。**代码规模本身不是问题，问题在于它反映的因果结构：所有「特例知识」都被硬编码进了通用流程。**

### 2.2 最关键的发现：项目里有一个建好却完全闲置的架构

`perceive/model.rs`（275 行）开篇写着：

> 本文件是**全项目唯一的「页面元素」表示**。所有上层（snapshot diff、LOD 渲染、动作策略、断言校验、证据包）一律消费本模型，不得再自行定义元素结构。

其中 `Rect` / `ElementState` 位标记 / LOD 分级的设计都是正确的。

但全项目检索 `perceive::` 的结果是：**只有 `mod.rs` 重新导出，零实际调用方。**

这说明：**当初的设计方向是对的，但没有真正切换过去，之后的十余轮修复全部落在旧脚本上。**

### 2.3 五个结构性缺陷

#### 缺陷 1：元素标识靠「内容指纹哈希」，本质上不稳定

```js
const fp = buildFingerprint(el, tagName);   // tag:type:placeholder:text:href
let refId = '@e' + hashText(fp);
if (usedRefs[refId]) refId = refId + '_' + usedRefs[refId];   // 碰撞加后缀
```

- 文本改一个字符 → ref 全变
- placeholder 改 → ref 全变
- 位置变化 → 后缀变

后果：Agent 拿到的 `@eXXX` 在页面轻微重渲染后即失效，只能重新 `probe_page`，白白消耗步数与 token。

**业界做法**：Playwright 用 `elementHandle` 持有真实 JS 对象引用；Puppeteer/CDP 用 `backendNodeId`（CDP 分配的稳定整数，与文本内容无关）。

#### 缺陷 2：「可交互」靠 class 正则猜 —— 这是机构选错的根因

```js
if (/btn|button|card|item|tab|menu|option|link|cell|row|node|choice|select/i.test(cls)) return true;
```

`row` 命中 `.yh-row`（含 4 张机构卡片的行容器）→ **行容器被当成可点元素并分配了 `@eX`** → 点其中心 `(720, 423)` 恰好落在第 3 张卡片「保山市」。

第十七期在 `findTarget` 里补了容器黑名单（并且发现回溯正则里的 `/row/i` 是最后一环），但这只是**在错误的层面上打补丁**——根因是「用 class 字符串判断语义」，而 class 名只是命名习惯。

#### 缺陷 3：浮层解析靠全页扫描 + 几何猜测 —— 这是下拉选不上的根因

```js
const visiblePopups = detectVisiblePopups();   // 全页扫描「看起来可见」的浮层
// 多个时按「与 trigger 的垂直距离最近」择优
```

实测（会话 `ec3ca0d8`）：问「姓名」下拉，`probe_options` 返回「默认科室」。

**三重失效**：

1. 关闭动画中的残留浮层仍「有尺寸 + 样式可见」，被判为可见
2. 表单里上下相邻的下拉框垂直距离几乎相同，按距离择优无法区分
3. `pick_by_text` 同样在这个污染集合里点中残留节点，返回「成功」但值没变

**业界做法**：用 `aria-controls` / `aria-owns` / `aria-activedescendant`——HTML 规范定义的 trigger↔listbox 关联，不需要猜测。

#### 缺陷 4：坐标点击只能事后校验，不能事前保证

当前流程：算中心点 → `elementFromPoint` 校验 → 不对就重试 3 次 + 偏移点。

这能防「点到别的元素」，防不住「点到的确实是目标，但目标位置本身已失效」（0 尺寸残留节点、teleport 面板的失效坐标）。

#### 缺陷 5：CDP 域只用了不到一半

| 域 | 用途 | 当前状态 |
| --- | --- | --- |
| `Runtime` | JS 执行 | ✅ 重度使用 |
| `Page` | 导航 / 截图 | ✅ 使用 |
| `Input` | 真实鼠标/键盘 | ✅ 使用 |
| **`DOM`** | **节点树 / 稳定引用** | ❌ **完全未用** |
| **`Accessibility`** | **语义树 / 可访问名** | ❌ **完全未用** |

Playwright / Puppeteer / 所有主流实现都**重度依赖 `DOM` 域**做元素解析。这是最根本的差距。

### 2.4 十八轮修复与问题的对应关系（说明为何反复）

| 期次 | 修复内容 | 遗留问题 |
| --- | --- | --- |
| 三~八期 | 浮层识别通用化、可见性判定解耦、参数容错 | 都在既有启发式上打补丁 |
| 九~十一期 | 登录门禁重构、诊断日志落盘 | 提升了可观测性，未改判定逻辑 |
| 十二期 | 容器黑名单（`probe_page` 的 3.65 段）+ `#N` 真实化 | **只覆盖 probe_page，未覆盖 findTarget** |
| 十三期 | `fill` 回读校验、`set_datetime` 引导 | 修复「假成功」，但日期仍难操作 |
| 十四~十五期 | 坐标诊断精度（`matched_count` 语义枚举、`dialog_rect` 面积优先） | 诊断能力提升，**暴露出选择器漂移** |
| 十六期 | 定位「推荐 target 本身是错的」（裸 `:has-text(机构名)`） | |
| 十七期 | `findTarget` 加容器黑名单、发现 `/row/i` 回溯是最后一环 | **teleport 拦截误伤合法下拉** |
| 十八期 | 撤回误伤拦截、弹窗内外字段 scope 分组 | 外部时间条件问题仍存在 |

**规律**：每一期都在「发现一个特例 → 加一条规则」。规则越加越多，`dom_script.rs` 从 1500 行涨到 2690 行，但同类问题换个形态又出现。

---

## 三、业界方案对标

| 能力 | Playwright / Puppeteer / MCP 浏览器工具 | 本项目当前 |
| --- | --- | --- |
| **元素标识** | `backendNodeId` / JS 句柄，**稳定** | 内容哈希，**易变** |
| **元素发现** | `DOM.getDocument` + 结构遍历 + `Accessibility` 树 | 选择器 + **class 正则** |
| **浮层关联** | `aria-controls` / `aria-owns` / `aria-activedescendant` | **全页扫描 + 几何距离** |
| **点击校验** | 内置 actionability（visible / stable / enabled / receives-events） | 中心点 + `elementFromPoint` |
| **等待机制** | 自动等待 actionability（内置） | 手动 `wait_for_selector` |
| **框架穿透** | `DOM.getDocument(pierce:true)` 穿透 shadow DOM / iframe | **没有** |
| **可访问名** | `Accessibility.getFullAXTree` 级联计算 | 手写 label 推断启发式 |

**差距的本质：业界用「浏览器的确定事实」做判定，本项目用「启发式猜测」。**

---

## 四、重构方案

### 4.1 核心原则

**不靠猜测，只依赖浏览器的确定事实。**

### 4.2 分层架构

```mermaid
flowchart TB
    subgraph L4["L4 工具层 batch.rs（目标 ~400 行）"]
        A1["op 解析与分发"] --> A2["结果渲染"]
    end

    subgraph L3["L3 目标解析 target/resolve.rs（待建）"]
        B1["目标表达式解析<br/>@e5 / css= / role= / text="]
        B2["解析到 NodeRef"]
    end

    subgraph L2["L2 语义感知 perceive/"]
        C1["dom_tree.rs 已完成<br/>backendNodeId 稳定标识"]
        C2["结构化可交互判定 已完成<br/>标签/ARIA/事件/cursor"]
        C3["浮层关联（待建）<br/>aria-controls/owns"]
        C4["actionability（待建）<br/>visible/stable/enabled/receives"]
        C5["model.rs 已有<br/>统一元素模型（待激活）"]
    end

    subgraph L1["L1 CDP 传输 transport/cdp.rs"]
        D1["Runtime / Page / Input 已用"]
        D2["DOM 域 已接入"]
        D3["Accessibility 域（待建）"]
    end

    L4 --> L3 --> L2 --> L1
```

### 4.3 关键设计决策

#### 决策 1：元素标识改用 `backendNodeId`

```
DOM.getDocument(depth: -1, pierce: true)
→ 每个节点带 backendNodeId（CDP 内部稳定 ID，与文本内容无关）
→ 对外暴露 @e1 @e2 ...（backendNodeId 的别名，每次快照重新映射）
```

**为什么优于内容哈希**：DOM 重渲染后，只要节点语义不变，`DOM.querySelector` / `DOM.pushNodesByBackendIdsToFrontend` 能重新解析；不依赖文本内容。

#### 决策 2：可交互判定改用结构化事实

判定链（短路）：

```
1. 原生标签    input / textarea / select / button / a[href]
2. ARIA role   button / link / menuitem / option / tab / checkbox / radio / switch / treeitem / gridcell
3. 事件属性    onclick 等
4. tabindex    != -1
5. cursor:pointer        ← UI 库 div 类可点元素的核心信号
6. 容器排除    直接子节点中 >= 2 个可交互 → LayoutContainer（优先级高于 5）
```

**第 6 条是关键**：`.yh-row` 内含 4 个 `.bs-angency-list`（每个都判定为可交互）→ 自动判为 `LayoutContainer`，**无需知道它 class 叫 row**。

**第 5 条为什么必须**：机构卡片和登录按钮都是普通 `div`，没有 role / onclick / tabindex，唯一凭据就是 `cursor: pointer`。

#### 决策 3：浮层关联改用 ARIA 关系（P3 待实现）

```
对 trigger 元素：
1. aria-controls → document.getElementById(id)      ← 最可靠
2. aria-owns → 同上
3. aria-activedescendant → 当前高亮的 option
4. 兜底：trigger 最近的 position:absolute/fixed 兄弟节点
```

前三条是 HTML 规范定义的语义，主流 UI 库（含 `yh-*`）都会正确设置。

#### 决策 4：点击前做 actionability 检查（P2 待实现）

```
visible    → 有尺寸、非 hidden、非 0 opacity
stable     → 连续两帧 rect 不变（防动画中点击）
enabled    → 非 disabled
receives   → elementFromPoint 命中自身或后代
inViewport → scrollIntoView 后确认已入视口
```

这是 Playwright 的核心机制，能一次性消除「点了没反应」和「点到别处」两大类问题。

### 4.4 模块职责重划（目标态）

| 模块 | 职责 | 预估行数 | 状态 |
| --- | --- | --- | --- |
| `transport/cdp.rs` | CDP 连接 + DOM/Accessibility 域封装 | ~600 | 已有，待扩展 |
| `perceive/dom_tree.rs` | 节点树采集 + 结构化可交互判定 | ~630 | ✅ **已完成** |
| `perceive/dual_run.rs` | 双跑对比分析 | ~290 | ✅ **已完成** |
| `perceive/model.rs` | 统一元素模型 | 275 | ✅ 已有，待激活 |
| `perceive/popup.rs` | ARIA 关系关联浮层 | ~250 | 待建（P3） |
| `perceive/actionability.rs` | visible/stable/enabled/receives | ~300 | 待建（P2） |
| `target/resolve.rs` | 目标表达式解析 | ~350 | 待建（P2） |
| `action/*.rs` | 各动作实现 | ~500 | 待建（P2） |
| `render.rs` | 结果渲染（从 batch.rs 剥离） | ~400 | 待建（P4） |
| `batch.rs` | 只剩 op 分发 | ~300 | 待瘦身 |

**目标总规模约 3100 行**，对比当前 11706 行——**减少 73%**，且每个文件职责单一。

---

## 五、P0 阶段实施记录

### 5.1 P0 定位：纯只读旁路，零行为风险

```
现有路径（保持不变）：
  batch.rs → session.rs → EXTRACT_TREE_SCRIPT (Runtime.evaluate) → 结果

新增路径（P0 并行运行）：
  probe_page 时额外调用 → CDP DOM.getDocument → 新节点树 → 双跑对比日志
```

**目的是用客观数据回答：新方案是否真的比旧方案更准？**

### 5.2 交付内容

| 文件 | 行数 | 内容 |
| --- | --- | --- |
| `perceive/dom_tree.rs` | ~630 | CDP DOM 域采集 + 结构化可交互判定 + `CURSOR_POINTER_PATHS_SCRIPT` |
| `perceive/dual_run.rs` | ~290 | 双跑对比与差异分析 |
| `perceive/mod.rs` | +9 | 模块导出 + `DUAL_RUN_ENABLED` 开关 |
| `batch.rs` | +39 | `probe_page` 分支末尾接入（失败静默） |

### 5.3 零行为风险的四重保证

1. **只在一处接入**：`batch.rs` 的 `probe_page` 分支末尾，全项目仅此一处
2. **返回值完全未变**：`StepOk` 一个字段都没动
3. **开关可一键停用**：`perceive::DUAL_RUN_ENABLED = true`，改 `false` 立即失效
4. **异常全静默**：只进日志（`dual_run.compare`），不进对话；box model 限量 300 次，节点上限 20000，整体 20 秒超时

### 5.4 首轮实测数据（会话 `546c8d22`，2026-12-01 11:47）

13 次采样，12 次报出容器误判：

```
[dual_run.compare] [legacy=24 dom_interactive=208 containers=12 → 旧方案存在容器误判]
url=.../#/leaveManagement/leave-manage
legacy_count=24  dom_node_total=2476  dom_interactive=208  elapsed=121ms
── 旧方案把布局容器误判为可点元素（12 处）──
  · div.yh-date-editor @315,140 332x20   内部 2 个可交互子节点
  · div.action-column @1288,200 124x28   内部 2 个可交互子节点
  · div.action-column @1288,228 124x28   内部 2 个可交互子节点
  ...（表格每行操作列，共 9 个）
  · div.fe-fr @1068,891 352x24           内部 2 个可交互子节点
```

| 指标 | 结果 |
| --- | --- |
| 采集耗时 | 11~172ms，随 DOM 规模线性增长 |
| 节点覆盖 | 最多 3989 个节点 |
| 容器误判检出 | 12/13 次 |

**结论**：旧方案确实把「内部含多个交互元素的容器」当可点元素下发给了 Agent。这正是操作失准的结构性根源。

### 5.5 但首轮也暴露了 P0 自身的缺陷

```
url=.../#/muti-organization
legacy_count=11  dom_node_total=258  dom_interactive=1   ← 只识别出 1 个！
── 未发现容器误判 ──
```

**同一页面上，旧方案找到 11 个，新方案只找到 1 个。**

---

## 六、P0 实施踩坑记录（三次，均有复用价值）

### 踩坑 1：漏掉 `cursor: pointer` 判据（P0.1）

**现象**：机构页 `dom_interactive=1`。

**根因**：第一版判定链只有 4 条**静态属性**规则。机构卡片 `.bs-angency-list` 和登录按钮 `.login-tips` 都是普通 `div`，没有 role / onclick / tabindex——**唯一凭据是计算样式 `cursor: pointer`**。

写代码时误以为「要靠 `CSS.getComputedStyleForNode` 逐节点查，性能不可接受」，于是省掉了。

**解法：一次 JS 扫描 + 结构路径匹配（零 DOM 污染）**

| 备选方案 | 否决原因 |
| --- | --- |
| 逐节点 `CSS.getComputedStyleForNode` | 4000 节点 = 4000 次 CDP 往返，probe_page 拖到秒级 |
| 给元素打临时 `data-xxx` 标记 | **污染页面 DOM**，可能与业务代码属性选择器冲突，违背感知层「只读」定位 |

实际做法：

```
JS 侧（一次 Runtime.evaluate，几十毫秒）：
  遍历 querySelectorAll('*')，算 getComputedStyle(el).cursor === 'pointer'
  输出结构路径  html:1>body:1>div:2>span:1

Rust 侧：
  build_struct_path 递归父链，生成完全相同的格式
  两边用 HashSet 匹配
```

**关键规则：容器优先级高于 cursor。** 容器自身通常也是 `cursor:pointer`，若让它按 `CursorPointer` 处理，就会重现「点卡片中心落到某个子按钮」的老问题。已加单测 `container_beats_cursor_pointer` 守住。

### 踩坑 2：路径匹配全盘失败且完全静默（P0.2，最隐蔽）

**现象**：补了 cursor 判据后，机构页 `dom_interactive` **仍然是 1**，与修复前完全一致，且日志里没有任何「采集告警」。

**根因**：`sibling_index` 的口径不一致。

```rust
// 错误写法
for (i, c) in kids.iter().enumerate() {
    walk_with_index(c, depth + 1, Some(idx), i + 1, out);  // ← i 把文本节点也算进去了
}
```

| | 包含什么 |
| --- | --- |
| **CDP 的 `children`** | 全部子节点，**包括 `nodeType=3` 的 `#text`** |
| **JS 的 `parent.children`** | **只有元素节点** |

具体例子，`<div>` 下有 `[text, span, text, button]`：

| 元素 | CDP 侧序号 | JS 侧序号 |
| --- | --- | --- |
| span | **2** | **1** |
| button | **4** | **2** |

**路径全错位 → HashSet 一条都匹配不上 → cursor 永远不生效。**

**修复**：

```rust
let mut elem_seq = 0usize;
for c in kids.iter() {
    let nt = c.get("nodeType").and_then(|v| v.as_i64()).unwrap_or(0);
    if nt == 1 {
        elem_seq += 1;
        walk_with_index(c, depth + 1, Some(idx), elem_seq, out);
    } else {
        walk_with_index(c, depth + 1, Some(idx), 0, out);  // 非元素不占序号
    }
}
```

同时统一另一处对齐点：最顶层元素（无 `parentElement`）序号固定为 `1`，与 JS 侧一致。

**教训：跨语言/跨通道的数据关联，口径必须逐字符对齐。任何不一致都会导致全盘静默失败，且不报错。**

### 踩坑 3：`Runtime.evaluate` 的异常不在返回值里

CDP 的 `Runtime.evaluate` 脚本抛异常时，`send` **不会**返回 `Err`，而是把异常放在 `result.exceptionDetails` 里。

不显式检查就会被当成「页面没有这个元素」而静默误判。

**已处理**：cursor 采集段显式检查 `exceptionDetails` 并写入 warnings。

### 三条必须同时成立的对齐点（防以后重踩）

1. 只保留 `nodeType === 1` 的元素节点（跳过 `#document` / `#text`）
2. 兄弟序号只统计元素节点（`parent.children` 不含文本节点）
3. 最顶层元素（无 `parentElement`）序号固定为 1

### 新增诊断（一眼定位故障位置）

```
cursor_paths_collected=N    # JS 采集到多少条
cursor_paths_matched=M      # Rust 匹配上多少条
```

| collected | matched | 结论 |
| --- | --- | --- |
| 0 | 0 | 脚本或页面问题 |
| **>0** | **0** | **路径口径不一致**（踩坑 2 就是这种） |
| >0 | >0 但偏少 | 部分节点口径差异（可能是 shadow DOM / iframe 导致父链断点） |

---

## 七、验证状态

### 7.1 已完成验证

| 项目 | 结果 |
| --- | --- |
| `cargo check` | **exit 0**，21 警告（与基线完全一致，零新增） |
| 单元测试 | **14/14 通过** |

关键测试用例：

| 测试 | 守住什么 |
| --- | --- |
| `layout_container_detected_by_structure_not_class` | class 名为 `xyz123` 但内含 4 个交互子节点，仍判为 `LayoutContainer` |
| `container_beats_cursor_pointer` | 容器优先级高于 cursor，防止「点卡片中心」回归 |
| `cursor_pointer_makes_div_interactive` | cursor:pointer 能让普通 div 成为可交互目标 |
| `text_nodes_do_not_shift_sibling_index` | 直接构造 `[text, span, text, button]` 结构，断言 `span:1` / `button:2` |
| `struct_path_matches_js_format` | JS/Rust 路径格式一致（匹配能成立的前提） |

### 7.2 待验证（需重跑真实任务）

**判断标准**（看 `.dev-data/browser_debug.log` 中机构页那一行）：

```
cursor_paths_collected=N (采集 N 条，节点总数 M)
cursor_paths_matched=?
legacy_count=11  dom_interactive=??  containers=??
```

| 观察项 | 期望 | 含义 |
| --- | --- | --- |
| `matched` | > 0 | 路径匹配通了 |
| `dom_interactive` | 从 1 涨到 10+ | 卡片和登录按钮被识别出来了 |
| `containers` 列表 | 出现 `div.yh-row ... 内部 4 个可交互子节点` | 抓到真凶 |

若 `collected>0` 但 `matched` 仍为 0，说明还有别的口径差异（可能是 shadow DOM 或 iframe 导致父链断点）。

---

## 八、后续路线图

| 阶段 | 内容 | 风险 | 前置条件 |
| --- | --- | --- | --- |
| **P0** | CDP DOM 域采集 + 双跑对比 | 极低（只读旁路） | ✅ 已完成 |
| **P0.2** | 修复路径匹配口径 | 极低 | ✅ 已完成，**待重跑验证** |
| **P1** | 激活 `perceive/model.rs`，`probe_page` 切到新数据源 | 中 | P0 数据确认新方案更准 |
| **P2** | 实现 `target/resolve.rs` + actionability；`click`/`fill` 切新路径 | 中 | P1 稳定 |
| **P3** | 实现 ARIA 浮层关联；`probe_options`/`pick_*` 切新路径 | 中 | P2 稳定 |
| **P4** | 删除 `dom_script.rs` 旧脚本，`batch.rs` 剥离渲染 | 低（纯删除） | P3 全量回归通过 |

### P1 的决策依据

用 P0 双跑数据判断：

- **若**新方案能覆盖旧方案找到的所有元素，**且**额外排除容器误判 → P1 值得推进
- **若**补了 `cursor: pointer` 仍大量漏采 → 说明 DOM 域方案有根本局限，需要重新评估路线

### 已知待优化项

| 项目 | 说明 | 处理阶段 |
| --- | --- | --- |
| `elapsed=172ms`（4000 节点） | 每次 `probe_page` 会变慢 | P1 需引入缓存或增量更新，而非每次全量拉取 |
| 容器误判阈值 `>= 2` 可能偏松 | 「标题 + 一个按钮」的正常复合卡片也可能被判为容器 | P1 用真实数据校准 |
| `Accessibility` 域未接入 | 可访问名仍靠手写 label 推断 | P2~P3 |

---

## 九、为什么这次不会再变成「又一轮堆叠」

三个硬性约束：

1. **单一数据源**
   新方案下，元素信息只有 `perceive` 一个来源。`dom_script.rs` 的 2690 行内联 JS 会被**逐步删除**，而不是继续增加。

2. **不做特例**
   所有判定基于 CDP 域的结构事实 + ARIA 语义，**没有针对 `yh-*` 的任何硬编码**。判定链是通用的：原生标签 → ARIA → 事件 → tabindex → cursor → 容器结构。

3. **可量化验收**
   P0 的双跑对比日志给出客观数据（「旧方案找到 N 个 / 新方案找到 M 个 / 其中 K 个是容器误判」），而不是靠「感觉好点了」。

---

## 十、可复用的方法论

### 10.1 诊断顺序：先确认代码在不在运行，再看逻辑

本次最重要的教训来自 `perceive/model.rs`：设计完全正确，但**零调用方**。

> 分析前先确认代码是否真的被执行。一个设计良好的闲置模块，会让人误以为「已经有这个能力了」。

### 10.2 归因层次：区分「选错元素」与「点错位置」

| 现象 | 机制 | 排查方向 |
| --- | --- | --- |
| 选错了元素 | 选择器解析错误 / 候选漂移 | `matched_count` / `candidates_sample` |
| 点错了位置 | 坐标计算或滚动失效 | `rect_before/after_scroll` / `scroll_delta` |

这两类问题在日志上都表现为「操作失败」，但根因与修法完全不同。第十四期加的诊断字段就是为区分这一层。

### 10.3 跨通道数据关联的铁律

任何需要跨语言/跨通道对齐的结构（如本次的 JS 路径 vs CDP 节点路径），必须：

1. 明确列出所有口径差异点（本次是 3 条）
2. 为每条口径写一个最小单测
3. 增加「采集数 vs 匹配数」的对比诊断，让静默失败可见

### 10.4 判据优先级要显式

`cursor: pointer` 与「容器排除」存在冲突：容器自身通常也是 `cursor:pointer`。

必须显式规定「容器优先」，否则会间歇性重现旧 bug。**隐式的优先级是 bug 的温床。**

---

## 附录 A：P0 双跑日志样例

```
[dual_run.compare] [legacy=24 dom_interactive=208 containers=12 → 旧方案存在容器误判]
url=http://192.168.200.45:7899/YWPT/#/leaveManagement/leave-manage
legacy_count=24  dom_node_total=2476  dom_interactive=208  elapsed=121ms
── 旧方案把布局容器误判为可点元素（12 处）──
  · div.yh-date-editor @315,140 332x20  内部 2 个可交互子节点  [内部含 2 个可交互子节点，点其中心会落到某个子节点上，语义不可控]
  · div.action-column @1288,200 124x28  内部 2 个可交互子节点  [...]
  ...
── 采集告警 ──
  · cursor_paths_collected=57
  · cursor_paths_matched=55 (采集 57 条，节点总数 2476)
```

## 附录 B：涉及文件清单

| 文件 | 变更类型 | 说明 |
| --- | --- | --- |
| `src-tauri/src/browser/perceive/dom_tree.rs` | **新增** | CDP DOM 域采集、结构化可交互判定、cursor 路径扫描 |
| `src-tauri/src/browser/perceive/dual_run.rs` | **新增** | 双跑对比与差异分析 |
| `src-tauri/src/browser/perceive/mod.rs` | 修改 | 导出新模块 + `DUAL_RUN_ENABLED` 开关 |
| `src-tauri/src/browser/batch.rs` | 修改 | `probe_page` 分支末尾接入双跑（失败静默） |
| `src-tauri/src/browser/perceive/model.rs` | 未改动 | 已有统一元素模型，P1 阶段激活 |
