# 浏览器人工接管输入动线规范（Auto-Focus Type Flow）

| 项目 | 内容 |
| :--- | :--- |
| **创建时间** | 2026-12-02 |
| **状态** | 生效 |
| **涉及模块** | `src-tauri/src/browser/session.rs`、`src-tauri/src/commands.rs`、`src/ipc.ts`、`src/types.ts`、`src/components/BrowserInspector.tsx` |
| **关联方案** | `.harness/plans/20261202-人工接管输入动线优化-点击网页输入框后自动聚焦面板输入框.md` |

---

## 1. 问题背景

面板「视窗与接管」Tab 渲染的是**静态截图**（`<img src={dataUrl}>`，每 2.5 秒轮询
`browserCaptureScreenshot`），不是实时视口。因此：

- 点击可以工作：`handleViewportClick` 换算坐标 → CDP `Input.dispatchMouseEvent`
- **键盘无法工作**：焦点在 `<img>` 上，浏览器 DOM 收不到任何键盘事件

旧流程的动线很割裂：

```
点截图里的输入框 → 把鼠标移到面板外侧输入框 → 点一下 → 打字 → 回车
```

## 2. 解决方案（用户确认的方案）

保留静态截图架构，只优化动线：

```
用户点截图 → CDP 点击 + 查询 document.activeElement
           → 若可输入，前端自动把键盘焦点切到面板输入框
用户直接打字 → 回车 → Input.insertText 送入网页
```

关键点：**文字是在面板的 HTML `<input>` 里打出来的**，所以中文 IME 完全原生
（拼音候选框正常），最后整体通过 `insertText` 送进页面——这恰好绕过了
「页面内 IME 无法完美转发」这个行业难题。

## 3. 实现链路

### 3.1 后端

| 位置 | 内容 |
| :--- | :--- |
| `session.rs::query_focused_element()` | `Runtime.evaluate` 读取 `document.activeElement`，判定可输入性，返回 `{ editable, tag, type, placeholder, value, readOnly, name }` |
| `commands.rs::browser_user_interact()` | 返回类型 `Result<(), String>` → `Result<serde_json::Value, String>`；`click` 分支在 `user_click` 之后追加焦点查询，返回 `{ clicked, focus }` |

判定规则（`editable`）：

- `TEXTAREA` → true
- `INPUT` 且 `type` 不在 `[checkbox, radio, submit, button, reset, file, image, hidden, range, color]` → true
- `isContentEditable === true` → true
- `readOnly` / `disabled` → 强制 false
- 其余 → false

### 3.2 前端

| 位置 | 内容 |
| :--- | :--- |
| `types.ts` | 新增 `FocusedElementInfo`、`BrowserInteractResult` |
| `ipc.ts` | `browserUserInteract` 返回类型改为 `BrowserInteractResult` |
| `BrowserInspector.tsx` | 新增 `focusedTarget` 状态 + `typeInputRef`；点击后 `editable` 为真则 `requestAnimationFrame(() => typeInputRef.current?.focus())` |

UI 反馈：

- 有焦点目标时，输入框左侧显示 `正在输入 → {placeholder | name | tag}` 绿色徽章
- 输入框 placeholder 从「输入文本打字...」变为「输入后回车送入...」
- 发送后 800ms 触发一次截图刷新（给异步渲染留余量）；仅当仍有有效目标时才保持输入框焦点

### 3.3 取消焦点规则（2026-12-02 补充）

用户要求「点击外部的时候能够取消焦点」，据此实现三条规则：

| 场景 | 行为 |
| :--- | :--- |
| 点击截图上**非输入元素**（文字/按钮/空白） | `setFocusedTarget(null)` + `typeInputRef.blur()`，徽章消失 |
| 点击面板**其他任意区域**（Tab、工具栏、空白背景） | 同上，由根容器 `onMouseDown` 统一处理 |
| 关闭面板 | 清理 `focusedTarget` 与 `typeInput`，避免下次打开残留徽章 |

两个关键例外（避免误伤）：

1. **`[data-keep-type-focus="true"]`**：给「输入」按钮打的标记。点它发送后还要保持焦点，不能被当作"点击外部"。
2. **`[data-viewport-shot="true"]`**：给网页截图打的标记。截图点击由 `handleViewportClick` 自行决定聚焦/失焦，
   根容器不插手，否则会「先失焦再重聚焦」产生一次可见闪烁。

另外：`handleSendText` 发送后**不再无条件重聚焦**，仅当 `focusedTarget` 仍存在时才保持焦点；
用户若已点空白取消聚焦，不会被强行抢回。

**已输入文本不会被清空**：取消焦点只释放焦点 + 清徽章，保留 `typeInput` 内容，防止误点导致输入丢失。

---

### 3.4 聚焦语义重构：单一定义源（2026-12-02）

### 病灶（重构前的堆叠式结构）

「点哪儿算聚焦了输入框」曾散落四处，规则互相冲突：

| 位置 | 旧规则 | 缺陷 |
| :--- | :--- | :--- |
| `user_click` ① | 直接命中 INPUT/TEXTAREA → focus | 多余（浏览器原生已处理） |
| `user_click` ② | `el.querySelector('input…')` **无限深度**搜索 | **点 body / #app 等任何容器都会命中其后代第一个输入框并强制聚焦** |
| `user_click` ③ | `el.closest('.el-input, …')` | 未校验「浏览器为何没聚焦」 |
| `user_type_text` | `querySelectorAll('input')` 猜首个可见 | 静默把文字送进错误输入框 |

**故障现象**：点击页面任意空白 → ② 猜中第一个输入框 → `query_focused_element` 如实报告
`editable=true` → 前端以为用户点了输入框 → 自动聚焦面板输入框 + 显示徽章。

### 三条原则

1. **点击不猜，让浏览器决定**：真实点击输入框时浏览器本就会聚焦（HTML 规范行为）。
   仅在「点击确实无法让浏览器聚焦」的**客观条件**（`pointer-events: none`）下才精确修正。
2. **报告诚实，携带来源**：查询结果必带 `source` 字段（`native` / `fallback` / `none`），
   让上层能区分「浏览器原生聚焦」与「脚本兜底聚焦」，信息不在传递中丢失。
3. **输入不猜，无焦点明确失败**：不再猜「第一个可见输入框」，改为明确报错。

### 单一事实源

新增模块 `src-tauri/src/browser/focus.rs`，**全项目唯一的焦点决策者**：

| 函数 | 职责 |
| :--- | :--- |
| `editable_judge_js()` | 可输入判定的**唯一实现**，三处共用，杜绝规则漂移 |
| `build_precise_fallback_script(x, y)` | 精确兜底：仅 `pointer-events:none` + 已知 UI 库包装层才修正 |
| `build_query_script(x, y, fallback_applied)` | 焦点查询，返回含 `source` / `hitEditable` 的诚实报告 |
| `build_type_precheck_script()` | 输入前校验：只校验当前 `activeElement`，绝不猜第一个 |

`source` 语义：

| 值 | 含义 | 前端行为 |
| :--- | :--- | :--- |
| `native` | 浏览器原生聚焦（可信） | 允许自动聚焦面板输入框 |
| `fallback` | 精确兜底聚焦（pointer-events:none 场景，可信） | 允许自动聚焦 |
| `none` | 无可用输入焦点 | 释放面板输入框焦点 |

### 关键约束（禁止回退）

- **严禁**在任何容器上做「无限深度后代输入框搜索」（`el.querySelector('input…')`）
- **严禁**在无焦点时「猜第一个可见输入框」
- 可输入判定规则**只能**在 `focus.rs::editable_judge_js()` 中修改，不得在别处复制
- 单元测试 `browser::focus` 已固化上述约束，改动前先跑 `cargo test --lib browser::focus`

**已输入文本不会被清空**：取消焦点只释放焦点 + 清徽章，保留 `typeInput` 内容，防止误点导致输入丢失。

## 4. 视窗区 UI 精简与本地平移（2026-12-02）

### 4.1 控制项收敛为「设置」下拉

原先视窗区有两行：`人工接管说明条` + `视口概览/滚动/截图/缩放控制条`。现合并为**单行**：

```
[正在输入 → xxx]  [⌨ 输入框 flex-1]  [输入]                    [⚙ 设置 ▾]
```

「设置」下拉菜单包含（功能全部保留，只是收进菜单）：

| 分组 | 菜单项 |
| :--- | :--- |
| 滚动网页 | 回到顶部 / 上翻一屏 / 下翻一屏 / 跳到最底部 |
| 视窗 | 全页面长截图 / 切换 1:1 像素（自适应窗口） |

**已删除**：
- 「人工接管模式：直接点击下方网页快照任意位置…」整段说明文案（纯噪音）
- 「视口概览: Y: …px ~ …px / 总高: …px (第 N/M 屏)」坐标数字（几乎无用）

**保留**：`has_more_down` 警告（「网页下方仍有未展示内容，可从设置下翻查看」）——
这是"截图不全"的唯一信号，有实际信息价值。

### 4.2 Ctrl + 拖动：本地平移截图

| 操作 | 行为 |
| :--- | :--- |
| 普通点击/拖动 | 透传给网页（点击元素） |
| **Ctrl + 拖动** | **本地平移截图**，不发给网页 |

- 实现：`mousedown(ctrlKey)` 记录起点与容器 `scrollLeft/scrollTop` → `mousemove` 反向补偿滚动
- 拖动中光标变为 `cursor-grabbing`
- 拖动结束后 220ms 内抑制 `click` 事件，避免"平移被当成点击网页元素"

### 4.3 滚轮分流（修复冲突）

| 模式 | 滚轮行为 |
| :--- | :--- |
| `fit`（适应窗口） | 转发给远程网页（滚网页） |
| `1:1`（原始像素） | **滚本地截图视图**（滚图片），不再转发 |

**修复的冲突**：旧实现无条件转发滚轮，导致 1:1 放大后想滚本地看细节时，
实际滚动的是远程网页，本地视图纹丝不动。现按模式分流，符合直觉。

> 注意：1:1 模式下远程网页的滚动改用「设置 → 上翻/下翻/顶部/底部」。

### 4.4 关键约束（禁止回退）

- 视窗容器必须有 `overflow-auto`，否则 Ctrl 平移与本地滚动都会失效
- `handleViewportClick` 必须保留 `if (e.ctrlKey) return` 与 `justPanned` 抑制，
  否则 Ctrl 平移会被当作网页点击
- 1:1 模式下不得把滚轮转发给远程（否则本地无法滚动）

### 4.5 1:1 模式内容显示不全的修复（2026-12-02 实测定位）

**现象**：切到 1:1 像素后，只能看到截图局部，且拖不到其余区域。

**根因**：`overflow-auto` + flex 居中（`items-center justify-center`）组合触发了
flexbox 的"负向溢出"陷阱 —— 内容大于容器时，居中会把溢出部分推到**滚动原点之外**，
浏览器不会为负向溢出生成滚动空间，导致那部分内容永久不可达。

**实测证据**（用真实 Chromium 对照两种布局，容器 616px、内容 1440px）：

| 布局 | scrollWidth | maxScrollLeft | 内容左边缘偏移 |
| :--- | ---: | ---: | ---: |
| 修复前（flex 居中） | **1036** | 420 | **-412** |
| 修复后（块级流） | 1456 | **840** | 8（= padding） |

修复前 `scrollWidth=1036` 比真实内容 1440 少了 **404px**，即左半部分永远拖不到。

**解法**：按模式分离对齐方式

```jsx
className={`overflow-auto p-2 ${zoomMode === "fit" ? "flex items-center justify-center" : ""}`}
```

- `fit`：内容不溢出，保持 flex 居中（视觉不变）
- `1:1`：去掉 flex，走块级正常流，内容从滚动原点开始排布 → 滚动条与 Ctrl 拖动可覆盖全部区域

同时内层包裹改用 `w-[1440px] min-w-[1440px]`（`min-w` 防止被父级压缩）。

**禁止回退**：不得在 1:1 模式给视窗容器加 `flex items-center justify-center`。

### 4.6 fit 模式高度不自适应的修复（2026-12-02 实测定位）

**现象**：自适应模式下，截图上下留出大片空白，高度不随容器变大。

**根因**：fit 模式图片高度用了**硬编码 `max-h-[58vh]`**。无论容器多高，图片高度上限都是视口高度的 58%，
剩余空间白白浪费。用户提供的截图可见上下各留出约 20% 空白。

**修复**：

| 位置 | 旧 | 新 |
| :--- | :--- | :--- |
| 图片 | `max-h-[58vh]` | `max-h-full`（以容器为上限） |
| 内层包裹 | `inline-block` | `w-full h-full box-border flex items-center justify-center p-2` |
| 视窗容器 fit 态 | `p-2`（与外层留白重复） | `p-0`（留白交给内层，避免双倍） |

`object-contain` 保持不变，确保等比缩放不变形。

**实测证据**（真实 Chromium，容器高 862px）：

| 指标 | 结果 |
| :--- | :--- |
| 图片高度 | 846px |
| 填充率 | **98.1%** |
| 图片宽高比 | 1354 : 846 ≈ 1.6（原始 1440:900 = 1.6）✅ 未变形 |
| 多余滚动条 | 无 |

**禁止回退**：fit 模式不得使用任何基于 `vh` 的硬编码高度上限，必须以容器为约束。

### 4.7 点击涟漪位置偏移的修复（2026-12-02 实测定位）

**现象**：点击网页截图时，涟漪动画出现在实际点击位置的左上方。

**根因**：坐标基准与 `position:absolute` 定位父级不一致。

| 项 | 旧实现 |
| :--- | :--- |
| 涟漪坐标 | `e.clientX - imgRect.left` → 相对 **img** |
| 定位父级 | 外层包裹 `div`（带 `relative`） |

fit 模式下外层 div 是 `w-full h-full` + flex 居中，**远大于 img**（左右存在居中留白）。
两个基准不一致，留白宽度就被直接算成了偏移量。

**实测证据**（真实 Chromium，img 宽 934px、left=253px）：

| 算法 | X 误差 | Y 误差 |
| :--- | ---: | ---: |
| 旧（相对 img） | **-252.8px** | **-8px** |
| 新（相对 offsetParent） | **0** | **0** |

`left=253` 的居中留白被旧算法整段算成误差，与用户观察到的"偏左上"完全吻合。

**修复**：

```ts
const parent = img.offsetParent as HTMLElement | null;
const baseRect = (parent ?? img).getBoundingClientRect();
const borderLeft = parent ? parent.clientLeft : 0;
const borderTop = parent ? parent.clientTop : 0;
setClickRipple({
  x: e.clientX - baseRect.left - borderLeft,
  y: e.clientY - baseRect.top - borderTop,
});
```

要点：
1. 用 `offsetParent`（真正的定位父级）而非 `img` 作为基准
2. 补偿父级的 `clientLeft/clientTop`（边框宽度），否则有 border 时仍会偏移几个像素
3. 1:1 模式下包裹层与 img 同宽（均 1440px），该算法同样成立

**禁止回退**：涟漪坐标不得直接使用 `img.getBoundingClientRect()` 作为基准。

### 4.8 按键穿透：外层输入框为空时删网页内容（2026-12-02）

**需求**：输入错了要有删除能力。规则是「外层输入框有内容 → 删外层；外层为空 → 删网页」。

**按键分流规则**（`handleTypeInputKeyDown`）：

| 按键 | 外层有字 | 外层为空 |
| :--- | :--- | :--- |
| `Enter` | 发送文字 | — |
| `Backspace` / `Delete` | 删外层自己的字（浏览器默认） | **转发进网页删内容** |
| `Ctrl + Backspace/Delete` | **一次性清空网页输入框** | 同左 |
| 中文组合中（`isComposing`） | 一律不拦截，绝不转发 | 同左 |

**后端支持**：
- `browser_user_interact` 新增 `"key"` action → 复用 `session.dispatch_key()`（已支持 Backspace vk=8 / Delete vk=46）
- 新增 `"clear"` action → 原型链 setter 清空当前聚焦输入框

**为什么清空必须用原型 setter**（实测验证，容器 300px）：

| 方式 | 结果 |
| :--- | :--- |
| `el.value = ''` 直接赋值 | ❌ 值不变，被 React 受控拦截器拦住 |
| `protoDesc.set.call(el, '')` + 派发 input | ✅ 值清空，onChange 正常触发 1 次 |

React/Vue 受控组件在**原型**上拦截 value 赋值，实例直接赋值不生效。
必须 `Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, '')`，
再派发 `input` / `change` 事件，双向绑定才会同步。

**节流策略**：`keyInFlightRef` 布尔锁丢帧，而非时间节流。
长按退格时浏览器约 30 次/秒触发 keydown，上一帧未完成就丢弃本次 —— 保证跟手且不堆积 IPC。

**刷新策略**：删除后 300ms 刷新截图（比输入的 800ms 短），否则连按删除会感觉卡住。

**禁止回退**：
- 不得让外层有内容时的 Backspace 被转发（否则删自己的字会连带删网页内容）
- 不得在 `isComposing` 期间转发任何按键（会破坏中文拼音输入）
- 清空操作不得用直接赋值，必须走原型 setter + 派发 input 事件

**固有限制**：静态截图下网页内光标位置与选区不可见。若光标在中间，退格删的是中间字符，
用户可能觉得"删错了"。这是架构限制，只能靠删除后快速刷新缓解。

---

## 5. 已知限制（重要，勿当作 bug）

1. **跨 iframe 输入框不生效**：`document.activeElement` 只能拿到 `IFRAME` 元素本身，
   `editable` 判为 false，不会自动聚焦。彻底解决需 CDP `DOM.getFrameOwner` 递归，属后续迭代。
2. **网页内光标/选区不可见**：静态截图无法显示光标位置，用户靠面板输入框的
   「正在输入 → xxx」徽章确认当前目标。
3. **掩码输入框**（手机号/身份证/金额）：`Input.insertText` 一次性插入，
   可能不触发掩码组件的逐字符格式化。若遇格式异常需改走逐字 `dispatchKeyEvent`。
4. **富文本编辑器**（wangEditor / Quill 等）：`isContentEditable` 为 true 会判定可输入，
   但 `insertText` 是否生效取决于编辑器实现，需实测。
5. **输入反馈延迟**：截图轮询 2.5s，输入后约 800ms 主动刷新一次；
   输入过程中（未回车前）网页侧看不到已输入内容。

## 6. 为什么不用其他方案（决策记录）

| 方案 | 结论 | 原因 |
| :--- | :--- | :--- |
| 面板内键盘事件转发到 CDP | 未采用 | 中文 IME 需自建 composition 兼容层，成本高 |
| 实时 `Page.startScreencast` + canvas | 未采用 | 需重做渲染层与事件通道，IME 问题仍在 |
| Win32 `SetParent` 嵌入原生 Chromium 窗口 | 未采用 | 面板是 HTML 浮层无 HWND；原生子窗口会遮挡所有 HTML 浮层；实现最重 |
| WebView2/iframe 内嵌渲染 | **明确排除** | 拿不到现有 CDP 能力，且受 X-Frame-Options / CSP 限制 |

**本方案是当前架构下投入产出比最高的选择**：改动约 60~90 行，不动渲染架构，
中文输入体验优于多数替代方案。

## 7. 验证清单

- [ ] 在截图上点击网页输入框 → 面板输入框自动获得焦点，出现「正在输入 → xxx」徽章
- [ ] 直接打字 + 回车 → 文字出现在网页对应输入框内
- [ ] 点击普通文字/按钮 → 面板输入框不被强行聚焦，徽章消失
- [ ] 中文输入（拼音候选框）正常
- [ ] 交互元素 Tab 的「触发点击」按钮点中输入框时，同样触发自动聚焦
- [ ] `cargo check` 与 `npx tsc --noEmit` 通过
