# 桌面应用 Computer Use —— 架构与实现规范

> 本文是「桌面应用 computer use（隐藏桌面隔离 + 面板截图 + 注入操作）」的**权威实现规范**。
> 所有结论标注来源：
> - ✅ **已验证**：有可复查的实测日志/源码证据（出处见行内引用或 §4）
> - 🧩 **已实现**：代码已落盘并通过 `cargo check`
> - 📐 **设计中**：仅有设计与接口约定，代码尚未落盘（对应计划步骤 5~9）
>
> 计划锚点：`.harness/plans/20261216-桌面应用-computer-use-隐藏桌面隔离---面板截图---注入操作.md`（v6）
> 实测证据：`docs/DESKTOP_APP_LIVE_TEST_MATRIX.md`（P0-A / P0-B 共 26 条门禁用例）、`.harness/memory/profile.md`

---

## 1. 功能定位：桌面应用 computer use ≠ 网页自动化

| 维度 | 浏览器面板（`browser_*`，已成熟） | 桌面应用面板（`desktop_*`，本文对象） |
|---|---|---|
| 受控对象 | Chromium 页面（Playwright/CDP 直接驱动） | 任意 Windows 桌面程序（Electron / 自绘 / 原生 Win32） |
| 感知方式 | DOM 树 + `@eN` 语义引用 | `PrintWindow(PW2)` 截图 + 可选 UIA 树（弱） |
| 操作方式 | CDP `Input.*`（坐标点击 / 键盘） | `PostMessage` 鼠标消息 + CDP 键盘（仅 Chromium） |
| 元素定位 | 精确（selector） | **只能靠坐标**（自绘框架 `Name` 全空） |
| 用户可见性 | 无（headless 或独立窗口） | **必须绝对无痕**：绝不能出现在主屏 / 任务栏 / Alt-Tab |
| 核心难点 | 稳定性、超时、快照新鲜度 | **隔离性 + 抓图可信度 + 注入靶点正确性** |

**关键判断**：桌面自动化的瓶颈不在「能不能发消息」，而在**「发出去了却什么都没发生，但所有 API 都返回成功」**。本规范的核心目标就是**把所有假 PASS 堵死**。

### 1.1 与浏览器面板的复用关系

- 复用：CDP 客户端（`src-tauri/src/browser/` 域的 WebSocket 通道）、权限/审计日志骨架、前端面板宿主契约（`DesktopPanelApi` 与 `BrowserPanelApi` 同构）。
- 不复用：截图（CDP 截图只对 Chromium 有效，桌面必须 `PrintWindow`）、元素定位（无 DOM）、键盘注入（原生消息通道对 Chromium 全灭，见 §4）。

---

## 2. 总体架构

### 2.1 分层链路

```mermaid
flowchart TB
    subgraph UI["前端 · 面板展示"]
        A1["TopBar 调试下拉<br/>DesktopDropdown.tsx"]
        A2["DesktopInspector.tsx<br/>2.5s 轮询截图"]
        A3["bridge.ts<br/>唯一 IPC 出入口"]
        A1 --> A2 --> A3
    end

    subgraph BE["后端 · Rust Tauri"]
        B1["mod.rs 工具入口 + journal<br/>统一 capability 区块 (📐)"]
        B2["hidden_desktop.rs 隔离层 🧩"]
        B3["probe.rs 能力探测 📐"]
        B4["capture.rs 抓图层 🧩"]
        B5["inject.rs 注入层 📐"]
        B6["adapter.rs 适配层 📐<br/>electron.rs / 自绘 none"]
        B7["policy.rs 判定策略 🧩"]
        B1 --> B3
        B3 --> B4
        B3 --> B5
        B5 --> B6
        B5 --> B7
        B2 --> B4
        B2 --> B5
    end

    subgraph OS["Windows 内核"]
        C1["隐藏桌面<br/>CreateDesktopW (永不 SwitchDesktop)"]
        C2["目标进程<br/>CreateProcessW lpDesktop"]
        C3["子绘制窗口<br/>MyGoSurface / Chrome_RenderWidgetHostHWND"]
        C2 --> C3
        C1 --> C2
    end

    A3 <-->|IPC| B1
    B2 --> C1
    B4 -.->|"PrintWindow(PW2) only"| C3
    B5 -.->|"PostMessage 到 inject_target"| C3
    B5 -.->|"CDP dispatchKeyEvent"| C2
```

### 2.2 一次完整操作时序（点击 + 语义复核）

```mermaid
sequenceDiagram
    autonumber
    participant U as 用户/Agent
    participant T as tools (desktop_batch)
    participant P as probe.rs
    participant H as hidden_desktop
    participant I as inject.rs
    participant C as capture.rs
    participant W as 目标进程

    U->>T: desktop_launch(app)
    T->>H: CreateDesktopW + 启动前污染断言
    H->>W: CreateProcessW(lpDesktop=隐藏桌面) + Job Object
    H->>H: 同 PID 主桌面反向断言(必须 0 窗口)
    T->>P: 探测 9 项能力
    P->>P: 枚举子窗口 → 取客户区面积最大者为 inject_target
    T-->>U: capability 区块

    U->>T: desktop_screenshot
    T->>C: PrintWindow(PW2) + 品红 sentinel 预填充
    C->>C: 跳过 y>40px 后统计 nonBlack / distinct
    alt nonBlack ≤ 5% 或 distinct < 400
        C-->>T: CaptureError::Blank
        T-->>U: 明确报错（绝不返回空图当成功）
    else 通过
        C-->>T: CaptureReport{frame, channel="print_window_full_content"}
        T-->>U: dataUrl + width/height (点击换算基准)
    end

    U->>T: desktop_batch[click(x,y)]
    T->>C: 点击前帧
    T->>I: WM_MOUSEMOVE→LBUTTONDOWN→LBUTTONUP 到 inject_target.HWND
    T->>C: 点击后帧
    T->>T: policy::judge_click_receipt(diff, sham_baseline)
    alt diff > sham×3
        T-->>U: Changed（仍需存图语义复核）
    else diff ≈ 0
        T-->>U: NoWidgetAtPoint（"该点位无控件"，非注入失败）
    end
```

---

## 3. 分层职责与边界

| 层 | 文件 | 职责 | **明确不做什么** | 状态 |
|---|---|---|---|---|
| 隔离层 | `src-tauri/src/desktop/hidden_desktop.rs` | `CreateDesktopW` 建隐藏桌面（**永不 `SwitchDesktop`**）；`CreateProcessW` 设 `lpDesktop` 启动；启动前污染断言；启动后同 PID 主桌面反向断言；`CloseDesktop` + Job Object `KILL_ON_JOB_CLOSE` | 不做抓图、不做注入、不管理会话生命周期 | 🧩 已实现（24 单测 + 3 ignored 真机测试全绿） |
| 抓图层 | `src-tauri/src/desktop/capture.rs` | 仅 `PrintWindow(PW_RENDERFULLCONTENT=2)`；品红 sentinel 预填充；`analyze_pixels` 门禁；`save_bmp` 落盘供语义复核 | **不提供任何 fallback 通道**；不做注入可行性判断 | 🧩 已实现（`TITLE_BAR_SKIP_PX=40`、`DEFAULT_MIN_NON_BLACK_RATIO=0.05`、`DEFAULT_MIN_DISTINCT_COLORS=400`） |
| 探测层 | `src-tauri/src/desktop/probe.rs` | 9 项能力矩阵探测；**客户区面积最大子窗口**作为 `inject_target`；策略推荐；结果缓存 + 退化复核 | 不执行任何操作；不修改目标进程 | 📐 设计中（计划步骤 6） |
| 注入层 | `src-tauri/src/desktop/inject.rs` | 鼠标：`WM_MOUSEMOVE→LBUTTONDOWN→LBUTTONUP`（客户区坐标）打到 `inject_target`；键盘：按 `keyboard_channel` 分级（CDP / 明确不支持） | **绝不默认打根窗口**；**绝不对自绘框架静默失败** | 📐 设计中（计划步骤 5） |
| 适配层 | `src-tauri/src/desktop/adapter.rs` + `adapters/electron.rs` | `DesktopAdapter` trait；Electron 走 CDP 键盘；CDP 端点**必须在启动时**附加 | 不在运行期尝试挂载 CDP（`--remote-debugging-port` 事后无法挂载） | 📐 设计中（计划步骤 7） |
| 策略层 | `src-tauri/src/desktop/policy.rs` | `judge_click_receipt(diff, sham)` → `Changed / NoWidgetAtPoint / Inconclusive`；`KeyboardChannel` 分级；`RECEIPT_SHAM_MULTIPLIER = 3.0` | 不做截图、不发消息 | 🧩 已实现 |
| 诊断层 | `src-tauri/src/desktop/diag.rs` | 分 stage 结构化日志落盘（`desktop_debug.log`），供实测表回写证据 | — | 🧩 已实现 |
| 工具面 | `src-tauri/src/tools/specs.rs` / `tools/mod.rs` | 8 个 `desktop_*` ToolSpec 与路由；所有返回带 `capability` 区块 | 文案严禁绑定单一框架 | 📐 设计中（计划步骤 8） |
| 前端 | `src/desktop-panel/*`、`src/browser-panel/DesktopInspectorHost.tsx`、`src/components/DesktopDropdown.tsx` | 双宿主面板；2.5s 轮询截图（`inFlight` 去重）；点击坐标按 `frame.width/height` 换算；键盘按 `capability.keyboardChannel` 分级开放 | 后端未就绪时**不得启动轮询**（`DESKTOP_BACKEND_READY: boolean = false`） | 🧩 骨架已落盘（`bridge.ts` 5 个命令骨架 + `DesktopBackendNotReadyError`） |

---

## 4. 核心约束（每条都带实测出处）

| # | 约束（硬性） | 实测证据 | 违反后果 |
|---|---|---|---|
| **C1** | 抓图**只有** `PrintWindow(PW_RENDERFULLCONTENT=2)` 可信。`flags=0` 与 `BitBlt(GetWindowDC)` **返回 `True` 但画面是纯白空体**（仅标题栏），`BitBlt(隐藏桌面屏幕 DC)` 一个像素都没画。**三者绝不可作 fallback** | P0-B-04/05/06：`PrintWindow(0)=True` / `BitBlt(WindowDC)=True` → 语义复核「只有标题栏 + 纯白空体」；`BitBlt(桌面DC)` → `untouchedSentinel=100.0% verdict=BLANK/UNPAINTED` | 静默把空图当成功图交给用户/LLM，后面所有判断全错 |
| **C2** | 抓图门禁必须在**跳过顶部 40px（标题栏）** 后统计：`nonBlack > 5%` **且** `distinctColors >= 400` | 真实界面 `distinct=861` vs 空图 `distinct=200`（4.3x 余量）；标题栏本身约 200 色且大面积非黑，会把空图蒙过「非黑率」与旧阈值 `distinct>8` | 假 PASS：空图被判为有效图 |
| **C3** | alpha 通道**不参与**配色统计 | DIB 的 A 通道常为 0，不可信（`capture.rs` 单测锁定该行为） | 所有像素被误判为「近黑」 |
| **C4** | 鼠标注入必须打到**客户区面积最大的子窗口**（`probe` 探测出的 `inject_target`），**绝不默认根窗口** | P0-B-08：打 `MyGoWindow`（父）→ 3 点位全部 `diffPixels=0 (0.00%)`；P0-B-09：打 `MyGoSurface`（子）→ `22396 (2.67%)`，为 sham 噪声底 `0.30%` 的 **8.9 倍** | 0.00% 假阴性，误判「该框架不支持注入」 |
| **C5** | 键盘：原生 `PostMessage` / `SendMessageTimeout` 对 Chromium **6 通道全灭**（全部 ≤`0.26%`，低于噪声底 `2.08%`），但**返回全部成功**（`postFail=0`、`smtoTimeout=0`）→ **必须走 CDP** | P0-A-04/05：`KB K1..K6 diff=0.00~0.26%`；反证 P0-A-06：同一隐藏桌面的标准 `EDIT` 控件 4/4 字符落地 → 隐藏桌面键盘通路无罪，是 Chromium 不消费投递式消息 | 键盘静默失败，且因返回 True 而无任何错误可读 |
| **C6** | 自绘框架**无 CDP** → `keyboard_channel = none`，必须**明确报「不支持文本输入」** | P0-B 结论 `自绘框架没有 CDP 降级路径`；P0-B-14 人工可操作性仍 `TODO` | 用户以为输入了，实际每次都是静默空操作 |
| **C7** | `--remote-debugging-port` **必须在启动命令中附加**，事后无法挂载 | P0-A-08/09：演示程序**带 `--remote-debugging-port=9333` 在隐藏桌面上启动**后才拿到 `wsUrl=ws://127.0.0.1:9333/devtools/page/...` | `cdp_available=false` 后无法补救，只能重启进程 |
| **C8** | UIA：自绘框架**有树**（`descendantCount=79`）但**`ControlType.Button` 的 `Name` 全为空串** → UIA 仅作**存在性探测**，操作**必须**坐标点击 | P0-B-12：`[ControlType.Button] ""` ×3；接口实现于 `mygo/internal/windows/surface_access.go` | 若按 `Name` 定位控件 → 100% 定位失败 |
| **C9** | 注入靶点坐标必须取自**消息 `lParam`**；需探测目标是否用 `GetCursorPos` 做防伪。隐藏桌面上 `GetCursorPos` 恒返回 `0,0` | P0-B-13 源码确认 `surface.go:979` 坐标只取 `lParam`；`[diag] GetCursorPos on hidden desktop => 0,0` | 对 `GetCursorPos` 防伪框架，`PostMessage` 必然失败，必须换 `SendInput` |
| **C10** | `WM_MOUSEMOVE` 单独 hover **不产生**视觉反馈（自绘） → **不得**用 hover 变色做连通性预检 | P0-B-11：全部点位 `hover-vs-pre => diffPixels=0 (0.00%)` | 预检恒失败，误判注入不通 |
| **C11** | `EnumXxx` 家族（`EnumDesktopWindows` 等）**正常结束时也返回 FALSE** → 必须 `SetLastError(0)` → 调用 → 读回Error，**非 0 才算失败** | `.harness/memory/profile.md` §1：新建空桌面枚举被判 `ERROR_ALREADY_EXISTS`（上一次无关调用的脏值） | 「0 个窗口」的正常场景被误判为错误 |
| **C12** | 主桌面枚举必须传 `GetThreadDesktop(GetCurrentThreadId())`，且该句柄**禁止 `CloseDesktop`** | profile.md §6：`EnumDesktopWindows(None, ..)` 是无效句柄 | 泄漏/无效句柄，反向断言失效 |

### 4.1 抓图门禁的伪代码（`capture.rs` 已落地）

```rust
// src-tauri/src/desktop/capture.rs
pub const TITLE_BAR_SKIP_PX: u32 = 40;
pub const DEFAULT_MIN_NON_BLACK_RATIO: f64 = 0.05;
pub const DEFAULT_MIN_DISTINCT_COLORS: usize = 400;

// 顺序固定：PrintWindow(PW_RENDERFULLCONTENT) → 分割位图 → analyze_pixels(skip_top=40)
// 判定：non_black_ratio > 0.05 && distinct_colors >= 400 && untouched_sentinel_ratio == 0
// 失败 → CaptureError::Blank{ .. }（调用方必须原样上报，不得降级到 PW0/BitBlt）
```

> 单测已复刻「顶部 40 行多彩 + 其余纯白」的假 PASS 场景，验证 `non_black_ratio > 0.99` 但 `distinct_colors < 400` → 判失败。

---

## 5. 能力矩阵（9 项 + 2 个补充字段）

> 字段名与前端 `src/desktop-panel/types.ts` 的 `DesktopCapability` 一一对应（后端 snake_case → bridge 转 camelCase）。
> 状态：`policy.rs` / `capture.rs` 侧已能提供部分字段；`probe.rs` 尚未落盘（📐 计划步骤 6）。

| 字段 | 含义 | 探测方法 | 对策略的影响 |
|---|---|---|---|
| `is_standard_hwnd` | 目标是否是可正常接收窗口消息的标准 HWND | `IsWindow` + `GetClassNameW` 非空 | `false` → 直接拒绝该会话（无窗口无法注入） |
| `integrity_match` | 本进程与目标进程的完整性级别（IL）是否匹配 | 两侧 `GetTokenInformation(TokenIntegrityLevel)` 比较；低 IL 打高 IL 会被 UIPI 静默丢弃 | 不匹配 → `PostMessage` 会被 UIPI 拦截，必须**明确报错**而非静默失败 |
| `uia_available` | UIA 树是否存在 | `IUIAutomation::ElementFromHandle` + `FindAll(TreeScope_Descendants)` 计数 > 0 | `false` → 无任何语义信息，只能纯截图 + 坐标 |
| `uia_names_usable` | UIA 控件的 `Name` 是否可用于定位 | 统计非空 `Name` 占比（自绘框架实测为 **0 个非空 Button Name**） | `false` → **禁止**基于 `Name` 的定位，操作强制坐标点击 |
| `capture_channel` | 实际抓图通道 | 固定期望 `"print_window_full_content"`（`PW2`）；`none` 表示抓图门禁从未通过 | ≠ PW2 → 视为不可信，直接报错 |
| `inject_target` | 鼠标消息投递靶点 | 枚举子窗口，取**客户区面积最大**者；无子窗口才退回 `root` | `child` → 必须把 HWND 记进 `inject_target_hwnd`；打错即 0.00% |
| `cursor_pos_guarded` | 目标是否用 `GetCursorPos` 做防伪校验（真 = 有校验，`PostMessage` 不可用） | 源码/行为推断；隐藏桌面 `GetCursorPos` 恒 `(0,0)`，可用「点击后是否零变化 + 探针点是否被系统光标影响」间接判定 | `true` → 鼠标通道降级为 `SendInput`（会动物理光标，**需用户授权**）或直接报不支持 |
| `cdp_available` | 是否存在可用 CDP 端点 | 启动时是否附加 `--remote-debugging-port` + `GET /json/version` 成功 | `false` → 键盘无通道，`keyboard_channel` 必为 `none` |
| `keyboard_channel` | 键盘通道分级 | 由 `cdp_available` + 框架指纹推导：Chromium && CDP → `cdp`；自绘/无 CDP → `none` | `none` → 前端必须**明确提示「该程序不支持文本输入注入」** |
| `framework_hint` | 框架指纹 | 类名（`Chrome_WidgetWin_1` / `MyGoWindow`）+ 映像名 + 子窗口类名（`Chrome_RenderWidgetHostHWND` / `MyGoSurface`） | 仅用于展示与文案，**不得**作为唯一决策依据 |
| *(补充)* `inject_target_hwnd` | 靶点 HWND（十进制） | 同 `inject_target` | 必须回传给前端用于排查「打的是不是子窗口」 |
| *(补充)* `receipt_rate` | 注入回执率（同一点位多次点击中 `Changed` 的比例） | 计划步骤 6 的退化复核统计 | 低于阈值 → 判定该会话注入通路不可靠，向上报 `Inconclusive` |

> ⚠️ **9 项字段中，`capture_channel` / `inject_target` / `uia_available` / `uia_names_usable` / `cursor_pos_guarded` 的判定值均已有 P0 实测支撑；`is_standard_hwnd` / `integrity_match` / `cdp_available` / `receipt_rate` 在 P0 中**未系统测过**，属「设计推断」，落地时必须由 `probe.rs` 的真实探测填充并回写实测表。**

---

## 6. 降级链与「必须报错」清单

### 6.1 允许的降级（有损但可控，必须写入返回体的 `capability` 与提示）

```mermaid
flowchart LR
    S["桌面会话"] --> A{"capture_channel<br/>= PW2 ?"}
    A -->|否| X1["❌ 终止：明确报 CAPTURE_CHANNEL_UNTRUSTED"]
    A -->|是| B{"inject_target<br/>探测到 ?"}
    B -->|"无子窗口"| D1["降级：打 root 窗口<br/>⚠️ 回执率可能为 0，须如实上报"]
    B -->|"child"| C{"keyboard_channel"}
    D1 --> C
    C -->|"cdp"| E["完整能力：鼠标 + 键盘"]
    C -->|"none"| F["降级：仅鼠标坐标操作<br/>⚠️ 前端明确提示'不支持文本输入'"]
    F --> G{"cursor_pos_guarded"}
    E --> G
    G -->|"true"| H["降级：鼠标改 SendInput<br/>⚠️ 会移动物理光标，需用户授权"]
    G -->|"false"| I["完整通路：PostMessage 零打扰"]
```

| 能力缺失 | 降级动作 | 必须附带的显式声明 |
|---|---|---|
| 无子绘制窗口 | 退回 `root` 打消息 | `capability.inject_target = "root"` + 日志 `inject.fallback_root` |
| `keyboard_channel = none` | 只提供鼠标操作 | 前端输入框禁用 + 文案「该程序不支持文本输入注入（无 CDP）」 |
| `uia_names_usable = false` | 只用截图 + 坐标 | `desktop_snapshot` 明确说明「UIA 树存在但 Name 不可用，请改用 screenshot」 |
| hover 无反馈 | 预检改用「点击后 diff」 | 不得因 hover 零变化而判注入失败 |

### 6.2 🚫 必须明确报错、**严禁静默降级**的情况

| 场景 | 报错语义 | 为什么不能降级 |
|---|---|---|
| `PrintWindow(PW2)` 失败或门禁不过 | `CaptureError::Blank { non_black_ratio, distinct_colors, ... }` | 用 `PW0`/`BitBlt` 补位会**静默产出空图**（C1），比报错危害大得多 |
| `capture_channel` 只能拿到非 PW2 结果 | `CAPTURE_CHANNEL_UNTRUSTED` | 同上 |
| 目标进程 IL 高于本进程（UIPI） | `UIPI_BLOCKED`（附两边 IL） | 消息会被内核静默丢弃，降级只会产生 0 回执的假失败 |
| 自绘框架要求文本输入 | `KEYBOARD_UNSUPPORTED`（`keyboard_channel=none`） | 静默失败会让 Agent 反复重试同一动作，浪费整轮 |
| 启动时未附加 `--remote-debugging-port` 却请求键盘 CDP | `CDP_UNAVAILABLE_AT_LAUNCH` | 事后无法挂载（C7），只能重启进程 |
| 启动后主桌面按 PID 枚举非 0 窗口 | `DESKTOP_LEAK_DETECTED`（立即终止进程 + 关桌面） | 用户可见性是不可协商的红线 |
| `CloseDesktop` / Job 回收失败 | `CLEANUP_FAILED`（保留 PID 供排查） | 会造成孤儿进程/桌面句柄泄漏 |

---

## 7. 硬边界（必须写进工具描述，不得省略）

以下为**技术上无法通用解决**的场景，必须在 `desktop_*` 工具描述中显式声明，让上层 Agent 与用户提前知道：

| 硬边界 | 原因 | 建议行为 |
|---|---|---|
| **UIPI / 提权窗口** | 低完整性级别进程无法向高 IL 窗口 `PostMessage`（内核直接丢弃，返回值仍为 True） | 探测 `integrity_match`，不匹配直接 `UIPI_BLOCKED` |
| **`SetCapture` 类拖拽** | 拖拽依赖真实鼠标捕获与物理移动，`PostMessage` 无法构造持续捕获序列 | 不支持拖拽，明确报错；如需拖拽只能 `SendInput`（会动物理光标） |
| **Raw Input / 全屏独占** | 独占全屏（DirectX）与 Raw Input 绕过窗口消息队列 | 抓图走 `PW2` 可能仍可，但注入不可用 → 报不支持 |
| **依赖 `GetCursorPos` 防伪的程序** | 隐藏桌面上 `GetCursorPos` 恒 `(0,0)`（实测），伪造 `lParam` 与系统光标不一致会被识别 | `cursor_pos_guarded=true` → `SendInput`（需授权）或报不支持 |
| **需要真实输入队列的框架**（Chromium 键盘） | 6 通道全灭实测（C5） | 必须 CDP；无 CDP 即 `none` |
| **Alt-Tab / 任务栏交互、系统级快捷键** | 属于 Shell 交互，不在隐藏桌面语义内 | 硬拒绝（见 §8） |

---

## 8. 安全清单

### 8.1 硬拒绝区（不提供开关，直接拒绝并审计）

| 类别 | 判定 | 拒绝理由 |
|---|---|---|
| Windows 键 / 系统级快捷键（`Win+R`、`Win+X`、`Ctrl+Alt+Del` 等） | 键名或组合命中黑名单 | 可越过应用边界控制系统 |
| 终端 / Shell 自动化（`cmd.exe`、`powershell.exe`、`WindowsTerminal.exe`、`wt.exe`） | 映像名命中 | 等于任意代码执行 |
| 密码管理器（1Password / Bitwarden / KeePass / LastPass） | 映像名 + 窗口类名 | 凭据泄露 |
| 杀毒 / 安全软件（Defender UI、360、火绒、卡巴斯基…） | 映像名 | 关闭防护后患无穷 |
| 身份验证对话框（UAC 同意框、Windows 登录、`CredentialUIBroker.exe`） | 窗口类名（`Credential Dialog Xaml Host`、`#32770` 中的 UAC 类）+ 安全桌面（`Winlogon`） | 提权/凭证边界 |
| 安全桌面（`Winlogon` / `WinSta0\Winlogon`） | `GetThreadDesktop` 名称 | 不允许跨安全桌面 |

### 8.2 白名单：`allowedApps`

**当前已实现**（`src-tauri/src/desktop/policy.rs::check_launch_allowed`）：

- 硬拒绝清单 `DENIED_EXECUTABLES` 共 16 项，**优先于一切判定**：即便把 `cmd.exe` 写进白名单也拒绝（硬拒绝不可被覆盖）。
- 路径归一使用 `executable_basename()`：兼容 `\` 与 `/`、去引号、去空白、转小写 —— 防止 `C:/Windows/System32/POWERSHELL.EXE` 之类变形绕过。
- `allowed_apps` 参数**非空**时 **fail-closed**：不在名单内一律拒绝（拼错也拒绝，不放行）。
- `allowed_apps` 为空数组或省略 → **不启用白名单**，仅受硬拒绝清单约束。

> ⚠️ **与早期设计的差异（如实标注）**
> 本文早期版本写的是「缺省白名单为空 → 默认全部拒绝（fail-closed）」。实际实现改为「空 = 不启用白名单」，理由：
> 用户未配置白名单是常态，若此时全拒绝会让功能**默认不可用**，第一体验即失败。
> 但**一旦配置了非空白名单，就严格 fail-closed** —— 白名单的语义底线仍然守住。
> 若需要「默认全拒绝」的更严模式，应作为显式配置项（如 `strict_whitelist: true`），而不是隐式默认值。
>
> 📌 **待办**：决策日志（journal 写入 `{app_path, allowed, rule}`）尚未实现，见下一步清单。

### 8.3 进程回收纪律（红线）

| 要求 | 说明 |
|---|---|
| **精确 PID 终止** | 只允许 `TerminateProcess(pid)` / `Stop-Process -Id $PID`；**严禁**按进程名通配强杀 |
| Job Object | `CREATE_SUSPENDED` 启动 → `CreateJobObjectW` + `KILL_ON_JOB_CLOSE` → `AssignProcessToJobObject` → **再** `ResumeThread`（先 resume 有孤儿竞态窗口） |
| 桌面句柄 | `CloseDesktop` 必须成对；主桌面句柄（来自 `GetThreadDesktop`）**禁止**关闭 |
| 审计 | 关闭动作、残留清理结果均写日志，供实测表回写证据 |

---

## 9. 工具面：9 个 `desktop_*` 工具

> 来源：计划 v6 步骤 8 的工具表；`desktop_list_sessions` 为 2026-12-17 可用性修复新增（见 §9.2）。
> 实现状态：🧩 9 个 `ToolSpec` 与路由均在位（`src-tauri/src/tools/specs.rs`、`src-tauri/src/tools/mod.rs:81`）。

| 工具 | Risk | 职责 | 关键约束 |
|---|---|---|---|
| `desktop_list_sessions` | **ReadOnly** | 列出所有**目标进程仍存活**的会话（`session_key`/`pid`/`window_title`/`desktop_name`） | 扫描时顺带摘除死会话（惰性 GC）；不返回 `session` 单数区块 |
| `desktop_probe` | **ReadOnly** | 能力探测，返回 9 项能力矩阵 + 会话概要 | 不产生任何副作用；不得触发窗口重绘 |
| `desktop_launch` | **Execute** | 隐藏桌面创建 + 白名单校验 + 启动 + 泄漏断言 | 必须 `assert_clean` 前置 + 同 PID 主桌面反向断言；CDP 端口只能此刻附加 |
| `desktop_snapshot` | **ReadOnly** | UIA 树 → `@eN` 语义引用 | 自绘空 `Name` 树时必须**明确说明**并引导改用 screenshot |
| `desktop_screenshot` | **ReadOnly** | `PrintWindow(PW2)` 抓图 + 门禁 | 仅 PW2；`Blank` 必须报错；返回 `width/height` 供坐标换算 |
| `desktop_batch` | **Execute** | **唯一操作入口**，`steps` 数组，逐步回执验证 | 每步都必须 `diff > sham×3` 判定 + 存图；点空白判 `NoWidgetAtPoint` |
| `desktop_get_debug_state` | **ReadOnly** | 进程存活 + stdout/stderr 增量 + 当前能力矩阵 | 不触发抓图/注入 |
| `desktop_close` | **Execute** | 精确 PID 终止 + 桌面回收 + Job 关闭 | **绝不**按名通配杀 |
| `desktop_abort` | **Execute** | 中断当前批次，清理注入残留 | 不关闭会话（会话仍可复用） |

**所有工具返回统一带 `capability` 区块**，让上层无需额外探测即可判断「这个程序能做什么」。

### 9.1 前端 bridge 命令（已接真后端）

`src/desktop-panel/bridge.ts` 导出 6 个 IPC 出口：`desktopProbe` / `desktopScreenshot` / `desktopClick` / `desktopType` / `desktopKey` / `desktopListSessions`，
并以 `DESKTOP_BACKEND_READY: boolean` + `DesktopBackendNotReadyError` 作为后端就绪开关。当前 `DESKTOP_BACKEND_READY = true`（`src/desktop-panel/bridge.ts:33`）。
> ⚠️ 注意 `DESKTOP_BACKEND_READY` **必须显式标注 `: boolean`**，否则 TS 会收窄成字面量 `false`，导致后续分支被判不可达。
> ⚠️ `desktopListSessions()` 目前仍是**桩实现**：函数体直接返回 `[]`，真正的 `invoke("desktop_list_sessions")` 被注释（`src/desktop-panel/bridge.ts:139-155`）。
> 后端工具侧已可用（`src-tauri/src/desktop/api.rs:1181`），但**前端 Tauri command 层尚未注册对应命令**（`src-tauri/src/commands.rs` 仅有 probe/screenshot/click/type/key 五个）—— 这是 U-09 的前置缺口，见 §9.3.5。

### 9.2 可发现性设计（为何 `desktop_*` 走扩展目录）

#### 9.2.1 事实：`desktop_*` 不在核心工具集

| 事实 | 代码出处 |
|---|---|
| 核心工具集 `CORE_TOOL_NAMES` 为**固定白名单**，注释明确「保持前缀缓存 100% 恒定」 | `src-tauri/src/tools/types.rs:85-86` |
| `desktop_*` 各 ToolSpec 的 `scope` 为 `ToolScope::MainOnly`（`desktop_list_sessions` 亦然） | `src-tauri/src/tools/specs.rs:1218`、同文件其它 `desktop_*` 条目 |
| `desktop_*` 路由以字符串匹配分派，走 `call_extended_tool` 统一入口 | `src-tauri/src/tools/mod.rs:81`（`"desktop_list_sessions" => ...`），入口分派见 `src-tauri/src/tools/mod.rs:127` |

> ⚠️ 这里有一个容易搞混的点：`ToolScope::MainOnly` 是**权限作用域**（子会话不可见），与「是否在 `CORE_TOOL_NAMES` 里」是**两件独立的事**。`desktop_*` 两个条件都命中「不进核心集」。

#### 9.2.2 三条设计动因

| # | 动因 | 若不这样做会怎样 |
|---|---|---|
| ① **前缀缓存恒定** | 核心工具集以原生顶级 Function 直接下发，Schema 参与提示词前缀；任何增删改都会让缓存从改动点整段失效（`types.rs:85` 注释原文「保持前缀缓存 100% 恒定」） | 每加一个工具就击穿一次全局 prefix cache，长会话成本与首 token 延迟双升 |
| ② **工具面爆炸治理** | 扩展工具（子 Agent、浏览器、桌面、记忆、多模态…）数量远大于核心集，若全量原生下发，每轮请求都要背上全部 Schema | 单请求 Schema token 可达数万，模型选工具的准确率反而下降 |
| ③ **作用域隔离** | `MainOnly` 的桌面工具对子会话物理无意义 | 子会话看到用不了的工具，会诱发无效调用与幻觉参数 |

#### 9.2.3 扩展目录的工作机制

```mermaid
flowchart TD
    A[系统提示词<br/>静态文本『扩展工具目录』] --> B{模型判断需要桌面调试?}
    B -->|是| C["call_extended_tool(<br/>tool_name: 'desktop_launch',<br/>tool_params: {...})"]
    B -->|不确定参数| D["lookup_tool(tool_name: 'desktop_launch')"]
    D --> E[返回完整 JSON Schema 文档]
    E --> C
    C --> F[tools/mod.rs 字符串分派]
    F --> G["desktop::desktop_launch(args, ctx)"]
    G --> H[统一 JSON 返回体]
    C -.->|参数错/嵌套| I[Defensive Flattening<br/>递归提取 tool_params/arguments/payload]
    I --> F
```

| 环节 | 实现细节 | 代码出处 |
|---|---|---|
| 目录载体 | **硬编码静态字符串**（`format!` 里的长文本字面量），不是运行时遍历 registry 生成 | `src-tauri/src/context/static_system.rs:289`（主会话分支） |
| 子会话分支 | **不含**桌面分组（只有记忆/技能/上下文治理/多模态） | `src-tauri/src/context/static_system.rs:284` |
| 代理调用 | `call_extended_tool(tool_name, tool_params)`，`tool_params` 兼容 `arguments`/`payload`/`target_args` 别名 | `src-tauri/src/tools/mod.rs:127-138` |
| 参数纠错 | 若模型在多套一层，递归提取内层并合并至顶层（Defensive Flattening） | `src-tauri/src/tools/mod.rs:140-149` |
| Schema 查询 | `lookup_tool(tool_name)` → `format_tool_doc(&spec)` | `src-tauri/src/tools/mod.rs:115-126` |

**为什么目录必须硬编码、不能动态生成**：目录文本位于系统提示词的**稳定前缀**中。动态生成意味着「活跃会话数/工具启用状态」等易变信息会渗进前缀，每次变化都让缓存整段失效——与动因 ① 完全冲突。代价是：**目录与 registry 之间没有自动一致性保障**。

#### 9.2.4 ⚠️ 本轮教训：登记工具必须同步目录（问题 1 的根因）

**用户症状**：第一轮对话里模型完全不知道 `desktop_*` 存在，转而用 `run_command` 把 GUI 弹到主屏。

**根因链**：

| 环节 | 状态 |
|---|---|
| `desktop_*` ToolSpec / 路由 | ✅ 早就存在 |
| `CORE_TOOL_NAMES` | ⭕ 刻意不含（设计使然） |
| `static_system.rs` 主会话扩展目录 | ❌ **漏登记** → 模型无从得知 |
| 模型行为 | 无工具可用 → 退化为 `run_command` 起 GUI → 弹窗抢焦点 |

→ 即「工具存在但模型不知道」，等价于工具不存在。这是一类**静默失效**：没有任何报错、没有日志异常。

**修复（2026-12-17）**：

| 改动 | 位置 |
|---|---|
| 主会话扩展目录新增分组「桌面应用调试（虚拟桌面，仅主会话可见）」，逐条列 9 个工具含一句话用途与关键约束 | `src-tauri/src/context/static_system.rs:289` |
| 新增强制规则「桌面 GUI 程序调试的强制启动方式」，含**可证伪判据**（「若你用 `run_command` 启动了带窗口的程序，用户屏幕上就会出现该窗口 → 判定违规」）与**例外**（纯命令行程序仍用 `run_command`） | `src-tauri/src/context/static_system.rs:297-299` |
| 子会话分支**不加** | `src-tauri/src/context/static_system.rs:282-286` |

**硬性规约（新增工具时的检查清单）**：

1. `tools/specs.rs` 加 `ToolSpec`（含 `scope`）；
2. `tools/mod.rs` 加路由分派；
3. **`context/static_system.rs` 对应分支加目录条目**（主会话 / 子会话按 scope 判定）；
4. 若工具有「默认行为会违反隔离」的风险，追加一条可证伪的强制规则；
5. 若前端面板要消费，同步 `bridge.ts` + `types.ts` + `events.ts`。

> 缺任何一步都可能造成「工具已上线但模型/前端不知道」的静默失效。

### 9.3 会话事件协议（`desktop:session_started` / `desktop:session_closed`）

#### 9.3.1 定位：通知，不是真相源

| 角色 | 承担者 | 说明 |
|---|---|---|
| **通知通道** | Tauri `emit`（fire-and-forget） | 告诉前端「刚刚发生了什么」，用于即时刷新 UI |
| **真相源** | `desktop_probe(session_key)` 返回的能力矩阵 / 后端 `DesktopSession` 实体 | 任何能力判定、可用性判定**必须**以它为准 |
| **兜底通道** | `desktop_list_sessions` 探活 | 事件丢失 / 页面刷新后补一次初始状态 |

事件丢失**不构成错误**：`emit_to_host` 的返回值被显式丢弃（`src-tauri/src/desktop/api.rs:63-69`），注释原文「事件只是『通知』，不属于工具调用成败的一部分」。

#### 9.3.2 事件名与载荷字段表

**`desktop:session_started`** — 由 `desktop_launch` 成功路径派发（`src-tauri/src/desktop/api.rs:535-544`）

| 字段 | 类型 | 含义 | 必存? |
|---|---|---|---|
| `session_key` | `string` | 会话键，后续所有 `desktop_*` 的寻址依据 | ✅ **必存**（前端缺此字段即判定无效事件并丢弃，`src/store.ts:1365`） |
| `pid` | `number` | 目标进程 PID（关闭时按精确 PID 回收） | ⭕ 可选（仅诊断展示） |
| `window_title` | `string` | 启动时窗口标题 | ⭕ 可选（进程刚起可能为空串） |
| `desktop_name` | `string` | 隐藏桌面名（形如 `harness-desk-<tid>-<ms>`） | ⭕ 可选（诊断用） |

**`desktop:session_closed`** — 由 `desktop_close` 成功路径派发（`src-tauri/src/desktop/api.rs:1074-1078`）

| 字段 | 类型 | 含义 | 必存? |
|---|---|---|---|
| `session_key` | `string` | 被关闭的会话键 | ✅ **必存**（缺失即丢弃；判不出「关的是哪个」就无法决定是否清空面板） |

**派发前的位置约束**：`session_started` 位于「全部字段已就绪、即将 `Ok(...)` 返回」处（`api.rs:533-534` 注释），保证前端收到的载荷与工具返回体一致；`session_closed` 位于反向校验（`wait_pid_gone`，`api.rs:1058-1061`）之后，即**进程确实已终止才发**。

#### 9.3.3 时序

```mermaid
sequenceDiagram
    participant M as 模型
    participant T as desktop_launch
    participant S as DesktopSession
    participant E as emit_to_host
    participant FE as 前端(store)
    participant P as DesktopInspector

    M->>T: desktop_launch(exe)
    T->>S: 建隐藏桌面 + 启动 + 泄漏断言
    S-->>T: session(key, pid, desktop_name)
    T->>E: "desktop:session_started" {session_key,pid,window_title,desktop_name}
    Note over E: ctx.host 为 None → 静默跳过<br/>返回值丢弃，不影响工具成败
    E-->>FE: emit（fire-and-forget）
    FE->>FE: onDesktopSessionStarted(payload)
    alt 未 pinned 且当前 sessionKey === null
        FE->>P: set sessionKey + showDesktopInspector=true
        P->>P: 2.5s 轮询 desktop_screenshot 渲染画面
    else 已 pinned 或已有会话
        FE->>FE: 忽略（不强制覆盖）
    end
    T-->>M: Ok(工具返回体, 含 capability)

    M->>T: desktop_close(session_key)
    T->>S: Job Object 终止进程树
    T->>T: wait_pid_gone(pid, 3000)
    T->>E: "desktop:session_closed" {session_key}
    E-->>FE: onDesktopSessionClosed(key)
    FE->>P: 若 key === 当前 sessionKey → 清空 + 解除 pin
```

#### 9.3.4 前端消费规则（逐条对应代码）

| # | 条件 | 动作 | 代码出处 |
|---|---|---|---|
| ① | 收到 `session_started`，`payload.sessionKey` 为空 | 直接 return（不能把面板切成空 key） | `src/store.ts:1365` |
| ② | 收到 `session_started`，`desktopInspectorSessionPinned === true` | 直接 return（**尊重用户手动选择**） | `src/store.ts:1367` |
| ③ | 收到 `session_started`，当前 `desktopInspectorSession !== null` | 直接 return（**不顶掉已在显示的画面**） | `src/store.ts:1370` |
| ④ | 满足「未 pinned 且为 null」 | `set({ desktopInspectorSession: key, showDesktopInspector: true })` —— 填 key **并自动开面板** | `src/store.ts:1371` |
| ⑤ | 收到 `session_closed`，`sessionKey` 为空 | return | `src/store.ts:1381` |
| ⑥ | 收到 `session_closed`，`key !== 当前 sessionKey` | return（**不能误清别的会话**） | `src/store.ts:1383` |
| ⑦ | 关闭的正是当前会话 | 清空 sessionKey **并解除 pin**；**面板保持打开**（显示空态而非关窗） | `src/store.ts:1386`（注释解释：自动关窗「像面板崩了」） |

`desktopInspectorSessionPinned` 的语义：

| 来源 | pin 值 | 代码出处 |
|---|---|---|
| 事件自动接管 | `false`（不写 pinned 字段，保持原值） | `src/store.ts:1371` |
| 探活兜底填充 | 显式 `false`，注释「用户后续手动切换仍可把控制权拿走」 | `src/browser-panel/DesktopInspectorHost.tsx:75` |
| **用户手动切换会话** | 显式 `true` | `src/browser-panel/DesktopInspectorHost.tsx:92`（`onSelectSession: (key) => setSession(key, true)`） |
| 写入 `sessionKey = null` | 强制解除 pin | `src/store.ts:1349-1351` |

**事件注册位置**：`src/events.ts:159-164`（`useAppEvents` 内）。选这里而非 `App.tsx` 额外 `useEffect` 的理由写在 `src/events.ts:155-158`：本文件是全应用唯一的事件总线注册表，已有 StrictMode 双挂载防护与 Promise 归队 unlisten 机制（`src/events.ts:17`、`166-171`），另起一份就要重造防重复/防泄漏。载荷归一化放在 `src/desktop-panel/bridge.ts:164-180`（兼容 snake_case / camelCase）。

#### 9.3.5 事件丢失的兜底：`desktop_list_sessions` 探活（只试一次）

| 项 | 内容 |
|---|---|
| 触发条件 | 面板已打开（`show === true`）**且** `desktopInspectorSession === null` |
| 去重 | `probedRef`（本次打开已试过）+ `probingRef`（上一次未返回绝不再发）——`src/browser-panel/DesktopInspectorHost.tsx:32-34` |
| 复位 | 面板关闭时 `probedRef.current = false`，下次打开才允许再探（`DesktopInspectorHost.tsx:56-58`） |
| 竞态防护 | 探活返回后**重读** store，若期间已被事件/用户填好则放弃（`DesktopInspectorHost.tsx:70-73`） |
| 写入口 | `st.setDesktopInspectorSession(first.sessionKey, false)`，不 pin（`DesktopInspectorHost.tsx:75`） |
| 失败处理 | `catch {}` 静默降级，保持空态；注释明确「探活失败/为空只是暂时没有可看的会话，属于正常态」 | `DesktopInspectorHost.tsx:76-77` |

**覆盖的两类必然场景**（`DesktopInspectorHost.tsx:39-43`）：

1. Agent 早已 `desktop_launch` 完、用户后来才点开面板 —— 事件早已发过，前端那时没监听或面板没开；
2. 页面刷新 / WebView 重载 —— `desktopInspectorSession` 是内存态、刻意不持久化（`src/store.ts:1335-1339` 注释），刷新后必然为 null 而后端会话还活着。

**为何只试一次而非 2.5s 轮询**（`DesktopInspectorHost.tsx:45-49`，原文三条）：

| 理由 | 展开 |
|---|---|
| 状态来源是事件流 | 探活只是「补一次缺失的初始状态」；事件通道正常时后续变化由 `session_started` / `closed` 推送，无需重复问 |
| 纯噪声 | 后端暂时不可用或本就无会话时，轮询只会反复请求同一结果 |
| **与「不强制覆盖」直接冲突** | 轮询会让「用户手动清空选择」被自动填回 —— 用户明确不想看，系统却隔 2.5s 又给他填一个 |

> ⚠️ **当前真实状态（诚实标注）**：`src/desktop-panel/bridge.ts:139-155` 的 `desktopListSessions()` 仍是桩，直接 `return []`，真实 `invoke` 被注释。
> 因此探活链路**当前不会有任何效果**（永远走「空列表 → 保持空态」分支）。
> 恢复条件：① 后端新增 Tauri command 包装（`commands.rs` 现仅有 probe/screenshot/click/type/key 五个，见 `src-tauri/src/commands.rs:3648-3810`）；② bridge 换回 `invoke` 映射。
> 该缺口由验收用例 **U-09** 承载。


---

## 10. 防假 PASS 纪律（本规范最重要的运营约束）

| 纪律 | 具体做法 | 反例（真实发生过） |
|---|---|---|
| **① PID 钉死** | 每次截图/注入断言都按**具体 PID** 校验（`EnumDesktopWindows` 结果过滤 pid），不按窗口标题匹配 | 标题匹配会把残留进程当成新会话 |
| **② 主桌面反向断言** | 启动后必须 `assert_no_leak_to_main_desktop(pid)`：主桌面按 PID 枚举必须为 `0` 个窗口 | P0-B-01 `[guard] windows of pid 28928 on DEFAULT desktop = 0 (OK, no leak)` |
| **③ sham 阴性对照** | 每个注入回执都必须有「同样动作、零输入」的 sham 基线；判定要求 `diff > sham × 3`（`policy.rs::RECEIPT_SHAM_MULTIPLIER = 3.0`） | P0-A 曾出现 `C1 diff=13.75%` 的诱人结果，sham 门禁证明是 Welcome 页首渲染，与按键无关 |
| **④ 存图语义复核** | 每一张"成功"截图必须落盘 BMP 并做视觉/多模态复核，**不接受只看像素统计** | P0-B-04/05：`nonBlack=99.9%` 指标全过，语义复核却是纯白空体 |
| **⑤ 验证只在隐藏桌面** | 所有验收必须在 `CreateDesktopW` 的隐藏桌面跑，**从不 `SwitchDesktop`**；主桌面全程零窗口、零焦点变化、物理光标零位移 | 任何在主桌面跑的都算污染，结论不采信 |
| **⑥ 噪声底必须实测** | 每个 fixture 现场测 sham 噪声底（Chromium `2.08%` / 自绘 `max 0.30%`），不得引用别家的数字 | 用固定 5% 阈值会漏掉 2.67% 的真实成功 |
| **⑦ 「无控件」≠「注入失败」** | 点击空白处 `diff ≈ 0` 判 `NoWidgetAtPoint`（warning），不判失败 | P0-B `pt2 (1152,700)` 点空白输入框 `0.00%`，属正确行为 |
| **⑧ PASS 阈值是「能区分新旧行为」** | 回滚代码后同样证据依然成立 → 只能记 `WEAK` 或 `BLOCKED` | `BROWSER_PANEL_LIVE_TEST_MATRIX.md` T-07 / T-08 的假 PASS 复核 |

---

## 11. 实现状态总表（诚实标注，2026-12-17 更新）

| 模块 | 文件 | 状态 | 验证情况 |
|---|---|---|---|
| 隔离层 | `src-tauri/src/desktop/hidden_desktop.rs` | 🧩 已实现 | 单测覆盖断言分支；端到端实测 D-01/02/03/04 全 PASS（主桌面 0 窗口泄漏、任务栏按钮 0 增量、关闭后进程与桌面彻底回收） |
| 抓图层 | `src-tauri/src/desktop/capture.rs` | 🧩 已实现 | 单测覆盖假 PASS 场景（顶部 40 行多彩 + 其余纯白 → 判失败）与 alpha 不参与统计；端到端 D-08/10/11 PASS（`distinct=964`、20 次抓图 0 失败、`avg=206ms`） |
| 策略层 | `src-tauri/src/desktop/policy.rs` | 🧩 已实现 | 单测覆盖三态回执、键盘分级、**硬拒绝清单 16 项 + 白名单 fail-closed + 硬拒绝优先于白名单** |
| 诊断层 | `src-tauri/src/desktop/diag.rs` | 🧩 已实现 | `desktop_debug.log` 按 stage 记录 |
| 注入层 | `inject.rs` + `cdp.rs` | 🧩 已实现 | 鼠标：D-12/14/15 端到端曾 FAIL，根因为 F-01 选窗缺陷，**已修复并补回归测试，待重跑确认**。键盘：D-16 PASS（CDP `Ctrl+Shift+P` 弹出命令面板，`diff=26.03%`） |
| 探测层 | `src-tauri/src/desktop/probe.rs` | 🧩 已实现 | D-18 PASS：9 项字段齐全，`cdp_available=true`、`keyboard_channel=cdp`、`framework_hint=chromium`。`integrity_match`、`cursor_pos_guarded` 仍**无真实分支实测**（见「九、五」） |
| 适配层 | `adapter.rs`、`adapters/electron.rs` | 🧩 已实现 | CDP 端口在启动期定调；端到端通过 CDP 键盘链路间接验证 |
| 工具面 | `tools/specs.rs`、`tools/mod.rs` | 🧩 已实现 | 9 个 `desktop_*` ToolSpec 与路由均在位（含 2026-12-17 新增的 `desktop_list_sessions`）；`desktop_launch` 已接入安全校验 |
| 可发现性 | `context/static_system.rs` | 🧩 已修复（待端到端验证） | 主会话扩展工具目录已登记 9 个桌面工具 + 强制启动规则；子会话分支刻意不含。详见 §9.2 |
| 会话事件 | `desktop/api.rs`（emit）、`src/events.ts`、`src/store.ts` | 🧩 已实现（待端到端验证） | `desktop:session_started` / `desktop:session_closed` 两端均已接线；探活兜底的前端 invoke 仍为桩。详见 §9.3 |
| 后端联调 | `desktop/api.rs`、`desktop/session.rs`、`commands.rs` | 🧩 已实现 | `desktop_launch → probe → snapshot → screenshot → batch → close` 已在隐藏桌面真实跑通（`e2e_acceptance.rs`） |
| 前端 | `src/desktop-panel/*`、`src/browser-panel/DesktopInspectorHost.tsx` | 🧩 已实现 | `bridge.ts` 已接真后端（命令签名与 camelCase 返回字段对齐）；`npm run build` exit 0。**真机 UI 交互尚未人工验收** |

| token 治理 / 缓存生命周期 | `desktop/api.rs`、`paths.rs`、`images.rs`、`commands.rs`、`lib.rs` | 🧩 已实现（2026-12-18） | `cargo test --lib` **669 passed / 0 failed / 12 ignored**（`-j 1`）；`scratch/verify_tmp_layout.ps1` PASS 9 / WARN 2 / FAIL 0。详见 §15.6 与 §16.5.1 |
| 返回体体积治理 | `desktop/api.rs`、`desktop/session.rs` | 🧩 已实现（2026-12-18） | `cargo test --lib -j 1` **677 passed / 0 failed / 12 ignored**（`desktop::` 195）；详见 §15.7 |

**单元测试基线**：`cargo test --manifest-path src-tauri/Cargo.toml --lib -j 1` → **669 passed / 0 failed / 12 ignored**（2026-12-18 全量实测）。

> 🧩 **2026-12-18 最新基线**：本轮返回体体积治理落地后，同一命令为 **677 passed / 0 failed / 12 ignored**，其中 `desktop::` 模块 **195 passed**（净增 8 个纯函数单测，见 §15.7）。上表「669」是治理前的历史基线，保留以显示增量。

> ⚠️ **必须带 `-j 1`**：本机可用内存常低至 3GB，`cargo test --lib` 默认并发在链接阶段极易 `rustc-LLVM ERROR: out of memory`（`0xc0000409 STATUS_STACK_BUFFER_OVERRUN`）。降并发即可稳定通过。

> 🚨 **不要误读**：已验证的是「隔离 / 抓图 / 策略」的单元级 + 端到端（VS Code fixture），以及注入层的 CDP 键盘链路。
> **仍未验证**：mygo fixture 端到端、F-01/F-02 修复后的端到端复验、`[MANUAL]` 四项、UIPI 与 `GetCursorPos` 防伪分支。
> 详见 `docs/DESKTOP_APP_LIVE_TEST_MATRIX.md` 的「九、三点五」「九、四点五」「九、五」。
> ⚠️ **不要误读（本节状态已于 2026-12-16 更新）**
>
> **已验证**：隔离层、抓图层、策略层（硬拒绝 + 白名单）的**单元测试**；以及 P0-A/P0-B 的**探针级**实测结论。
>
> **已完成实现**：注入层（鼠标 PostMessage + 键盘 CDP）、探测层（9 项能力矩阵）、适配层、8 个 `desktop_*` 工具面、Tauri 命令层、前端面板（含与后端真实命令签名对齐的 `bridge.ts`）。
>
> **已端到端实跑（VS Code fixture）**：D-01/02/03/04/05/06/07/08/10/11/16/18/20 共 13 项 PASS。
>
> **仍未端到端验证**：
> - mygo（自绘框架）fixture 的端到端用例（`it_e2e_mygo` 已写好，未跑）
> - F-01/F-02/F-03 修复后需**重跑** `it_e2e_vscode` 确认 D-12/D-14/D-15/D-19/D-22/D-23 转 PASS
> - `[MANUAL]` 四项（任务栏/Alt-Tab 可见性、语义可读性等）需人工判定
>
> 验收对照表见 `docs/DESKTOP_APP_LIVE_TEST_MATRIX.md` 第九部分与「九、三点五」「九、四点五」。

---

## 12. UIA 元素锚点设计（为何 label 比坐标可靠）

> 本章与 §13/§14/§15 对应计划步骤 10 的文档补齐，服务两个用户真实抱怨：
> ①「点击准确性待提升，存在无法选中的情况」；②「每次交互都是图片交互，太消耗 token」。

### 12.1 历史痛点：没有元素锚点，模型只能目测像素

| 事实 | 证据出处 | 说明 |
|---|---|---|
| 改造前 `desktop_snapshot` 的 `uia_elements.implemented` 恒为 `false` | `src-tauri/src/desktop/probe.rs:654` `scan_uia`（改造前仅统计节点数，不采集元素） | 元素级枚举**从未实现**，模型只能从截图目测像素坐标 |
| 历史硬编码 `frame(24,72)` 点 Explorer 确实「有效」 | 探针实测记录（`.harness/memory/profile.md`「历史硬编码坐标的交叉验证」） | 但 UIA 给出的 Explorer TabItem 中心是 `frame(24,59)`，**偏差 13px** |
| 之所以没出问题 | 同上 | 仅因图标点击区高 48px 才侥幸命中；**换更小的控件必然点偏** |
| 硬编码坐标的后果 | 同上 | 「点了没反应」/「点到别的控件」——**用户可见的点击不准** |

结论：像素目测是**不可闭合控制**的方案，必须换成「元素语义锚点 → 元素矩形中心」的确定链路。

### 12.2 `UiaElement` 字段表（唯一事实来源）

结构定义：`src-tauri/src/desktop/probe.rs:886`；JSON 序列化：`probe.rs:935` `UiaElement::to_json()`（snake_case）。

| 字段 | 含义 | 来源 | 用途 |
|---|---|---|---|
| `label` | 快照内稳定 ID（`1..N`） | `probe.rs:1069` `finalize_uia_elements` 统一分配 | **模型引用元素的唯一句柄**；`desktop_batch` 的 `click.label` 用它 |
| `name` | 可访问性名称（可能为空/噪声） | UIA `CurrentName` | 语义识别；定位优先级低于 `automation_id` |
| `control_type` | 原始控件类型（如 `ControlType.TabItem`） | `probe.rs:959` `control_type_name(id)` | 归一化前的原始分类，排障用 |
| `role` | 归一化语义角色（`button`/`tab`/`edit`/…） | `probe.rs:1011` `normalize_role` | 让模型一眼判断「这是不是能点的东西」 |
| `automation_id` | AutomationId | UIA `CurrentAutomationId` | **比 name 更抗本地化**，验收断言优先用它 |
| `class_name` | 窗口类名 | UIA `CurrentClassName` | 区分自绘/原生控件 |
| `bounds` | 屏幕坐标矩形 | UIA `BoundingRectangle`（**与 `GetWindowRect` 同一坐标系，实测逐值相同**） | 屏幕级核对与跨工具对齐 |
| `frame_bounds` | 帧内坐标矩形（原点 = 根窗 `GetWindowRect` 左上） | 由 `bounds` 换算 | 与**截图坐标系一致**，标题栏条带判定也用它 |
| `center` | 帧内中心点 | `probe.rs:855` `RectI32::center()` | **可直接喂给 `desktop_batch` 的 `x`/`y`**（向后兼容通道） |
| `enabled` | 是否 enabled | UIA `IsEnabled` | 过滤不可交互元素（仍保留，由调用方判断） |
| `offscreen` | 是否在屏幕外 | UIA `IsOffscreen` | **标记但保留**（跨屏/滚动列表），其坐标不可信 |
| `is_invokable` | 是否支持 `InvokePattern` | UIA Pattern 探测 | 提示「可被 UIA 直接调用，无需鼠标坐标」 |
| `is_keyboard_focusable` | 是否可获键盘焦点 | UIA `IsKeyboardFocusable` | 提示能否走键盘通道输入 |
| `depth` | 树深度（根的子节点为 1） | `probe.rs:1441` `element_depth` | 帮助理解层次；超预算或取不到时为 0 |
| `in_title_bar` | 是否位于标题栏条带（帧内 `y < 60`） | 由 `frame_bounds.top < UIA_TITLE_BAR_BAND_PX` 判定 | **仅作位置标记，不再等于「不可点」**。条带内除系统 caption 按钮外一律保留（见 12.3 第 5 条） |

> ⚠️ **上表是「元素字段」；`uia_elements` 里另有几段面向模型的说明文字，其出现与否自 2026-12-18 起不再固定**（`desktop/api.rs:820` `snapshot_data_json`）：
>
> | 说明字段 | 返回时机 | 理由 |
> |---|---|---|
> | `detail_note` | **仅当 `element_detail` 与上一次调用不同**时返回；同模式重复调用则省略，改由一行 `notes_omitted` 提示 | 逐字重复三段说明每次约 **389 字符**纯样板（见 §15.7 C3） |
> | `coordinate_note` | 同上（同一个指纹开关） | 同上 |
> | `label_semantics` | **无条件、逐字、每次必返**（`api.rs:846-852`，`probe::label_semantics_text(false)`） | **护栏，不可去重**。历史会话 `0e7c27ad` 的 region 缩窄导致 label 错配静默打偏，这段文字是模型唯一能看出的线索。完整论证见 §15.7 C4 |
>
> 也就是说：**看字段表时要区分「元素属性」与「解释性说明」**——前者恒在，后者按 `element_detail` 指纹去重（但 `label_semantics` 例外，恒在）。
> 省略时返回体**不会**出现「字段莫名消失」，而是给一行 `notes_omitted`（`api.rs:803` `SNAPSHOT_NOTES_OMITTED`）明说「与上次相同，已省略；切换模式会重新返回」，避免模型误判工具故障（见 §15.7 C5）。

### 12.3 五条过滤规则与实测依据（缺一条都会出事）

实现：`src-tauri/src/desktop/probe.rs:1046` `should_keep_uia_element()` + `:926` `name_is_usable()`；常量 `probe.rs:781/787/795`。

| # | 规则 | 实现位置 | 实测依据（不可省略） |
|---|---|---|---|
| 1 | `IsEmpty` 矩形**丢弃** | `RectI32::is_empty()`（`probe.rs:851`），`left==right || top==bottom` | 一次 430 节点枚举中 **20 个元素 rect 全 0**；其中心点算出来恰是 `(0,0)`，会被当成「屏幕左上角」去点 → 点到别的窗口 |
| 2 | `w<=0 || h<=0` **丢弃** | `probe.rs:1050` | 与 1 同源，但部分 provider 会返回 `left<right` 而 `top==bottom`（宽高各判一次才不漏） |
| 3 | `offscreen==true` **标记但保留** | 不进 `should_keep_uia_element`，仅落 JSON 字段 | 跨屏窗口与滚动列表里的元素本就 offscreen；丢掉它们，模型会看不到「列表里还有哪些项」 |
| 4 | `name` 为空**降级而非丢弃** | `name_is_usable()`（`probe.rs:926`） | **430 节点里仅 189 个有 name**；且大量 `"?"` 是图标字形噪声（字体私有区字符），只看「非空」会把噪声当控件名 |
| 5 | 标题栏条带（帧内 `y < 60`）内的**系统 caption 按钮**丢弃，**其余元素保留** | `is_caption_button()` 判定 + `UIA_TITLE_BAR_BAND_PX = 60`（`probe.rs:795`）+ `include_title_bar` 开关（默认 false） | 见下方 §12.3.1（跨两轮实测的规则修正） |

#### 12.3.1 第 5 条规则的一次重要修正（2026-12-18，基于会话 cb6fcc1d 实测）

**原规则**：`frame_y < 60` 的元素**整条剔出可点候选**。
**修正后**：只剔除**系统 caption 按钮**（最小化/最大化/还原/关闭/系统菜单），条带内其余元素**保留**并标注 `in_title_bar: true`。

**修正依据（不是审美偏好，是实测退化）**：

会话 `cb6fcc1d89214b6c9954864f2b21d01a` 对 `mygo_chat_agent.exe` 实测，`desktop_snapshot` 返回 **120 条元素，但帧内 `y<60` 的元素一条都没有**（筛选结果为空集）。而该程序顶栏的三个真实功能按钮全在 `y=45`：

| 目标 | 坐标（帧内） |
|---|---|
| 设置齿轮 | `(1148, 45)` |
| 定时任务时钟 | `(1075, 45)` |
| token 用量环 | `(1088, 45)` |

它们被整条过滤后，模型**只能退回目测坐标**，直接后果是 label:坐标 使用比从历史会话的 9:1 **崩塌到 1:26（3.7%）**，并自述「多次点击都因为图标间距过近而命中了同一个按钮」。

**根因分析**：原规则的事故背景是「点到最小化/最大化/关闭导致目标窗口 100% 黑屏（面积归零）」，但那次事故命中的是**操作系统 caption 按钮**。对**自绘标题栏应用**（本项目实测对象窗口类为 `MyGoWindow`，无原生 caption），自定义工具栏与 caption 按钮共享同一 y 条带，整条剔除属于过度防御。

**新判定（双重条件，避免误杀普通「关闭」按钮）**：

```
is_caption_button(el, root_rect) :=
     el.control_type ∈ {Button}
  && ( el.automation_id ∈ {Minimize, Maximize, Restore, Close, SystemMenu}   // 条件 A：A11y 标准 ID
       ||
       ( el.name ∈ {最小化, 最大化, 还原, 关闭, Minimize, Maximize, Restore, Close}
         && el.frame_bounds.right 落在 root_rect.right 右侧 200px 内
         && el.frame_bounds.top < 60 ) )                                     // 条件 B：名称 + 右上角位置
```

- 命中 → **丢弃**（保留原黑屏事故防护）
- 未命中但 `y < 60` → **保留**，`in_title_bar: true`
- `include_title_bar: true` 语义调整为「连 caption 按钮也一并返回」——**仅供排障查看，仍然不要点**

返回体新增两个字段：

| 字段 | 含义 |
|---|---|
| `title_bar_policy` | 固定值 `"caption_buttons_excluded_only"`，声明当前策略 |
| `excluded_caption_count` | 本次被剔除的 caption 按钮数量（0 表示窗口无原生标题栏） |

> ⚠️ 注意与 §14 的关系：`framework_hint="unknown"` 时（如 `mygo_chat_agent.exe` 未被 `infer_framework` 识别），本策略仍生效——它只依赖 UIA 元素属性，不依赖框架判定。

### 12.4 `label` 的分配与 stale（过期）检测

**分配**：`probe.rs:1069` `finalize_uia_elements(raw, include_title_bar, max_elements)` 在**输出阶段**重新分配连续的 `1..N`。
为什么不在扫描阶段分配：过滤会砍掉一批元素，若先编号再过滤，模型会看到 `1,2,5,7…` 空洞，既难引用也易误判为丢数据。

**stale 检测**（`probe.rs:1131` `UiaSnapshotCache::validate_now()`，**用 label 点之前必须调用**）：四条校验缺一不可。

| # | 校验 | 判据 | 保护什么 |
|---|---|---|---|
| 1 | 快照年龄 | `age > UIA_SNAPSHOT_MAX_AGE`（**30s**，`probe.rs:803`） | 界面被用户/程序改动后旧 rect 失效；历史上「盲点」的代价是点到关闭按钮 |
| 2 | 根窗口句柄 | `current_root != snapshot.root_hwnd` | 窗口重建后元素全变 |
| 3 | 注入靶点句柄 | `current_target != snapshot.inject_target_hwnd` | 渲染子窗口重建（Chromium 常见）后坐标映射失效 |
| 4 | 根窗口矩形 | `GetWindowRect(root) != snapshot.root_rect` | 窗口被移动/缩放 → **屏幕坐标与帧内坐标的映射整体失效** |

报错文案必须直接给补救动作（「请重新调用 `desktop_snapshot`」），否则模型会拿同一个 label 反复重试。缓存落在会话上：`src-tauri/src/desktop/session.rs:62`（`uia_snapshot`）、`:489` `set_uia_snapshot()`。

### 12.5 为何 label 优先、x/y 兜底

`src-tauri/src/desktop/api.rs:1333`：`click` 分支**先取 `label`**（键名 `label`/`element`/`e`），命中则走 `do_click_label()`；`x`/`y` 保留为向后兼容兜底。

```mermaid
sequenceDiagram
    participant M as 模型
    participant S as desktop_snapshot(api.rs)
    participant P as probe.rs
    participant C as 会话缓存(session.rs)
    participant B as desktop_batch(click)
    M->>S: desktop_snapshot(max_elements=80)
    S->>P: scan_uia_elements(hwnd) → 线程内 CoInitializeEx + FindAll(Descendants)
    P->>P: should_keep_uia_element ×5 条过滤
    P->>P: finalize_uia_elements → label 1..N
    S->>C: set_uia_snapshot(UiaSnapshotCache{rect, hwnd, captured_at})
    S-->>M: uia_elements.items[]（含 label/center/role）
    M->>B: click{label: 7}
    B->>C: validate_now(root,target) —— 30s / 句柄 / 根矩形 四校验
    alt 校验失败
        C-->>B: Err("…请重新调用 desktop_snapshot")
        B-->>M: 明确报错（不盲点）
    else 校验通过
        B->>B: el.center → 帧坐标 → ScreenToClient(注入靶点) → 往返校验
        B-->>M: click 结果 + diff 判读
    end
```

| 维度 | `label` | `x`/`y`（帧坐标） |
|---|---|---|
| 来源 | UIA 元素矩形中心 | 模型目测截图 / `center` 字段 |
| 误差 | 0（元素级，实测与真实中心一致） | **实测 13px**（硬编码 vs UIA 中心） |
| 抗界面变化 | 有 stale 检测，过期即拒 | 无任何校验，静默点偏 |
| 适用 | **首选** | 仅当 label 不可用（自绘框架 name 全空、无 a11y） |

### 12.6 `click` 回执的 verdict 四档语义（2026-12-18 修正）

**背景**：原实现只有 `effective:true/false` 两态，`effective:false` 一律写作 `verdict="no_widget_at_point"`（「该点位无控件」）。会话 cb6fcc1d 实测 4 次 `no_widget_at_point` 中 **2 次是误判**：

| 实测场景 | 真实情况 | 原判 | 后果 |
|---|---|---|---|
| 点击输入框为空的「发送」按钮 | 按钮**存在但 disabled**，无像素变化 | `no_widget_at_point`（无控件） | 模型误认为该位置没有按钮 |
| 点击标题栏关闭按钮 `(1167,15)` | 换算后 client **y = -16**，落在注入靶点客户区**之外** | `no_widget_at_point`（无控件） | 模型写「标题栏不在注入靶点范围内」——结论对，但过程是猜的 |

**修正后四档**（判据从「只看像素 diff」升级为「先查几何边界，再查 UIA 落点」）：

```mermaid
flowchart TD
    A["inject_click_at → NotEffective"] --> B{"client_xy 在 GetClientRect 内?"}
    B -- 否 --> C["verdict = outside_client_area<br/>回传 client_rect + overflow(x/y 各超几像素)"]
    B -- 是 --> D{"element_from_point(screen_xy)"}
    D -- 命中且 enabled=false --> E["verdict = widget_disabled<br/>回传 hit_element{name,role}"]
    D -- 命中且 enabled=true --> F["verdict = no_visual_change<br/>有控件但像素未变"]
    D -- 未命中 --> G["verdict = no_widget_at_point<br/>hit_element: null"]
```

| verdict | 语义 | 是否失败 | 建议下一步 |
|---|---|---|---|
| `changed` | 画面变化超噪声底 | 否 | 仍需 `recognize_image` 复核语义 |
| `outside_client_area` | 落点在注入靶点客户区之外（标题栏/边框） | 否 | 该按钮需专用通道（`WM_SYSCOMMAND`）或放弃，不要重复试 |
| `widget_disabled` | 控件存在但 disabled | 否 | 等待使能条件（如输入框有内容）后再点 |
| `no_visual_change` | 控件存在且 enabled，但像素未变 | 否 | 改用 UI 树属性断言（如 `is_invokable`、`name`），不要靠像素 |
| `no_widget_at_point` | 该点位确实无控件 | 否 | 换坐标或重新 `snapshot` |
| `at_boundary` | **滚动已到顶/底**（画面本就不该变） | 否 | 滚动专有；改用 `desktop_snapshot` 看完整元素树，或反方向滚动。**不要重试** |

**关键设计**：四档全部 `ok:true` + `effective:false`，即**都是信息而非失败**——与 §6.1「允许的降级」一脉相承。只有 `InjectError::NotEffective` 之外的真实错误（句柄失效、通道不可用）才走 `Err`。

> `at_boundary` 是 2026-12-21 随滚动能力新增的第六档，详见 §12.7.3。

---

### 12.7 滚动规范：双通道 + 坐标铁律（2026-12-21 新增）

#### 12.7.1 为什么需要滚动（此前是硬缺口）

在此之前 `desktop_batch` 只支持 `click / type / press_key / screenshot / wait`，**全仓无任何滚动实现**。后果：

1. **内容超出可视区就无法访问** —— `desktop_snapshot` 只返回当前视口元素
2. **长列表/长表单无法操作** —— 设置面板、审批授权 12 个工具列表均超一屏
3. **`click` 点到视口外必然失败** —— 返回 `outside_client_area`

#### 12.7.2 ⚠️ 坐标铁律（本项目最高频的坑，方向相反）

`WM_MOUSEWHEEL` 是**唯一使用屏幕坐标**的鼠标消息：

| 消息 | 坐标系 | 说明 |
|---|---|---|
| `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP` | **client**（相对靶点客户区左上） | 绝大多数鼠标消息 |
| **`WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL`** | **screen**（相对整个屏幕） | **唯一例外** |

写错不会报错，只是滚轮被送到别处或被静默忽略。实现必须先 `ClientToScreen` 换算：

```
client(x, y) --ClientToScreen(target)--> screen(sx, sy)
lParam = MAKELPARAM(sx, sy)     // 低 16 位 x、高 16 位 y
wParam = delta << 16            // 高 16 位是有符号 delta（负 delta 用 32 位补码左移）
```

**可验证性设计**：实现同时提供逆运算 `unpack_wheel_lparam()` / `unpack_wheel_delta()`，让坐标编码这件事可以在无窗口环境下单测断言——这是把「写错不报错」变成「写错必失败」的唯一手段。

#### 12.7.3 双通道降级链

```mermaid
flowchart TD
    A["scroll op"] --> B["probe_scrollable(hwnd)"]
    B --> C{"支持 ScrollPattern<br/>且该方向可滚?"}
    C -- 是 --> D["scroll_via_pattern<br/>channel = uia_scroll_pattern"]
    C -- 否 --> E["wheel / wheel_horizontal<br/>channel = post_message_wheel"]
    D --> F{"像素 diff 达噪声底?"}
    E --> F
    F -- 是 --> G["verdict = changed"]
    F -- 否 --> H{"UIA 报告 scroll percent 未变?"}
    H -- 是 --> I["verdict = at_boundary<br/>已到顶/底，本就不该变"]
    H -- 否/无信息 --> J["verdict = no_visual_change"]
```

**为什么要 UIA 优先**：语义化、不依赖坐标换算、不受窗口缩放与 DPI 影响。自绘框架常不支持 `ScrollPattern`（返回 `E_INVALIDARG`），才降级到 `PostMessage`。

**为什么滚动前要探测可滚性**：不支持的控件发消息等于白发，且会污染回执统计。`probe_scrollable()` 先判定，避免无意义注入。

#### 12.7.4 参数与默认值

| 参数 | 取值 | 默认 | 说明 |
|---|---|---|---|
| `direction` | `up` / `down` / `left` / `right` | **必填** | 非法值报错并列出合法取值 |
| `amount` | `line` / `page` | `page` | `line` → UIA `SmallIncrement`；`page` → `LargeIncrement` |
| `times` | 1 ~ 10 | `page`=1、`line`=3 | 重复次数，防一次滚过头 |

**为什么 `page` 默认**：桌面长列表按屏滚更高效；`line` 留给精细调整。

#### 12.7.5 锚点选择

滚动是**窗口级语义**，锚点用**注入靶点客户区中心**，不用元素 label 的 `center`。后者会让人误以为「滚动某个元素」，而 `WM_MOUSEWHEEL` 走的是命中测试路由。

#### 12.7.6 同源铁律：必须靠像素回执

与 click 一致（`inject.rs:4-6`）：`PostMessageW` 返回值**不可信**，打错窗口也返回 `True`。滚动的 `effective` 必须由**像素回执**背书，不能只看 API 返回值。

---

## 13. 坐标换算规范与 DPI 往返校验

### 13.1 唯一可靠公式

实现分布：`src-tauri/src/desktop/api.rs:246` `frame_xy_to_target_client()`（帧坐标 → 靶点客户区）与 `api.rs:299` `screen_to_target_client_checked()`（屏幕坐标 → 靶点客户区，含往返校验）。

```text
UIA bounds(屏幕) → center = (left + w/2, top + h/2)
                 → ScreenToClient(inject_target, center)   ← 交给 Win32，失败必须报错
frame_x = center.x - root_rect.left      （帧内坐标，原点 = 根窗左上）
frame_y = center.y - root_rect.top
```

```mermaid
flowchart LR
    A["UIA BoundingRectangle<br/>（屏幕坐标，与 GetWindowRect 同系）"] --> B["center = 左+宽/2, 上+高/2"]
    B --> C["ScreenToClient(inject_target)"]
    C --> D{"往返校验<br/>ClientToScreen(结果) == 入参 ?"}
    D -- 否 --> E["报错：坐标换算失败（绝不交给注入层）"]
    D -- 是 --> F["帧内中心 center<br/>可直接点 / 可对齐 region 裁剪"]
    F --> G["PostMessage 注入到靶点客户区"]
```

### 13.2 三种换算算法实测对比（均 0px，但只有一种可长期依赖）

| 算法 | 做法 | 本机实测误差 | 风险 |
|---|---|---|---|
| **A `ScreenToClient`** | 屏幕点 → 靶点客户区，由 Win32 算 | **0px** | 唯一推荐 |
| B 尺寸推导减法 | `(屏幕点 − 根窗左上) − (靶点相对根窗偏移)` | **0px** | 假设左右边框对称、无 DPI 缩放、无自定义 chrome；**150% 缩放或自定义 frame 会偏** |
| C 产品现用公式 | 与 A 等价（实测 `|C−A| = 0`） | 0px | 可继续沿用 |

> 装饰窗口对照（真实 8px 边框 + 31px 标题栏）下朴素公式也是 0px 误差 —— 即**本机上这些算法全都看不出差别**，这正是必须选「不依赖假设」的那一个的原因。

### 13.3 ⚠️ DPI 陷阱（最危险，因为 100% 屏上完全隐形）

| 事实 | 出处 | 后果 |
|---|---|---|
| 探针 PowerShell 线程 awareness = **UNAWARE** | `.harness/memory/profile.md`（实测） | 本机 `LOGPIXELSX=96`，误差隐形，**试不出来** |
| 生产 Rust 进程声明 `PER_MONITOR_AWARE_V2` | 同上 | **必须保持**；否则 150% 屏上 `ScreenToClient` 按逻辑坐标解释，产生 **1.5 倍系统性偏移** |
| 目标窗口自身 awareness 可能不同 | `api.rs:293-298` 注释 | 两者不一致即偏移，且**百分百命中不到** |
| 偏移的表现 | 同上 | 不是「偶尔点偏」，而是**整体等比挪走**，极难事后归因 |

### 13.4 往返校验的意义

`api.rs:317` 起：算出客户区坐标后调用 `ClientToScreen` 反算回屏幕坐标，必须与入参**逐值相同**；不等即报错。

| 校验能抓住的 | 校验抓不住的 |
|---|---|
| awareness 不一致导致的整体缩放偏移 | 元素 rect 本身过期（靠 §12.4 的 stale 检测） |
| 句柄失效（`ScreenToClient` 返回 FALSE） | 元素被遮挡（点到上层窗口） |
| 靶点选错（D3D 合成层）导致的系统性平移 | 窗口内部滚动导致的相对偏移（同时会被根矩形校验拦下） |

> 纪律：失败**必须报错**，严禁「失败就当 0 处理」——`api.rs:253` 明确要求「绝不猜 0」。

---

## 14. `--force-renderer-accessibility` 是硬前提

### 14.1 实测证据（同一 VS Code 1.94.2 会话，仅差这一个 flag）

| 条件 | `FindAll(TreeScope_Descendants)` 节点数 | 有非空 name | 重试后是否改善 |
|---|---|---|---|
| **不带** flag | **14**（仅外壳：最小化 / 最大化 / 关闭 / 文档根） | 4 | ❌ **重试 4 次 / 等 6 秒仍不变** |
| **带** flag | **390~430** | **189** | — |

出处：`src-tauri/src/desktop/policy.rs:130-136` 与 `src-tauri/src/desktop/adapters/electron.rs:70-73` 的实测注释；原始数据见 `.harness/memory/profile.md`「关键否定性发现」。

### 14.2 被否定的假设：UIA 树**不会**惰性激活

常见误解是「首次访问 a11y 时 Chromium 会按需构树」。实测否定了它：不带 flag 时**反复重试 6 秒节点数恒为 14**。
因此「UIA 元素锚点精确点击」的可用性**在启动那一刻就定死了**，事后无法补挂（与 `--remote-debugging-port` 同理）。
推论：**不带 flag 时不能把「只有 14 个节点」解释为「该程序没有控件」——那是假结论**（`policy.rs:135-136`）。

### 14.3 适用范围与降级路径

```mermaid
flowchart TD
    L["desktop_launch(a11y 默认 true)"] --> D{"policy.rs:147<br/>should_force_accessibility(framework_hint)"}
    D -- "== chromium" --> E["adapters/electron.rs:74<br/>追加 FORCE_RENDERER_ACCESSIBILITY_FLAG<br/>LaunchPlan.a11y_forced = true"]
    D -- 其他框架 --> F["不追加 + 写 notes 留痕<br/>a11y_forced = false"]
    E --> G["session.a11y_forced 记录（启动期事实，之后不变）"]
    F --> G
    G --> H{"snapshot 看到的节点数"}
    H -- "≈14 且 a11y_forced=false" --> I["明确提示：a11y 未启用<br/>建议用 a11y:true 重启 / 改用 include_image+坐标"]
    H -- "400+" --> J["元素树可用，优先用 label 点击"]
    E -. 启动失败 .-> K["明确报错 + 提示用 a11y:false 重试"]
```

| 规则 | 依据 |
|---|---|
| 只对 `framework_hint == "chromium"` 追加 | `policy.rs:147` `should_force_accessibility()`（大小写不敏感）；`probe.rs:1500` `infer_framework` |
| 非 Chromium **不得追加** | `policy.rs:138-142`：收益为零（无 renderer 进程），代价可能是**启动失败**；严格解析命令行的程序会直接拒绝参数。「启动失败」比「没有元素」严重得多 |
| 默认实现不注入任何调试参数 | `adapter.rs:63-82`：对未知框架盲目加开关只会更难排查 |
| 启动失败必须明确报错 | `tools/specs.rs:1106`（`a11y` 参数描述）：提示用 `a11y:false` 重试，关掉后元素树基本不可用，改走 `include_image:true` + 坐标 |
| flag 拼写唯一来源 | `policy.rs:152` `FORCE_RENDERER_ACCESSIBILITY_FLAG`（避免多处字符串漂移）；回归测试 `policy.rs:385` |
| flag 无法事后补挂 | `session.rs:63-64`、`:481-486`：`a11y_forced` 是**启动期事实**，只读 |

### 14.4 附带坑：**不能用名称语言做断言**

| 条件 | 节点名语言 | 样例 |
|---|---|---|
| 不带 flag | **中文** | `最小化` / `最大化` / `关闭` |
| 带 flag | **英文** | `Search (Ctrl+Shift+F)` |

原因：两批节点来自**不同 provider**（OS 级 HWND provider vs Chromium 内部 a11y 树）。
因此**任何验收脚本都不得写「name 含中文 = 未启用」或「name 是英文 = 已启用」**，只能比节点数量级（14 vs 400+），或断言 `automation_id`（`policy.rs:144-146`）。

---

## 15. token 分级策略（为何默认不给图）

### 15.1 改造前后对比

| 维度 | 改造前 | 改造后 |
|---|---|---|
| `desktop_screenshot` 返回 | **每次都全窗口 PNG → base64** | 默认**只有文本元素树**；`include_image:true` 时落盘只给 `saved_path`（**不再 base64**，见 §15.6） |
| 单次体量（代码内估） | 一帧 1080p PNG base64 约 **150KB~1MB**，折合**数万到数十万 token** | 80 条元素 × ~15 字段，通常在**数 KB 量级**；含图时返回体 < 2,000 字符 |
| 抓帧动作 | 每次都抓 | `include_image:false` 时**根本不抓** |
| 出处 | `tools/specs.rs:1131` 工具描述原文 | `api.rs` `grab_frame` / `image_meta_after_save` 注释 |

> ⚠️ 上述 token 数值是**量级估算**（代码注释口径）。**精确实测已于 2026-12-18 完成**（会话 `d2306dc9`：单张 base64 65,499 字符 ≈ 43,900 tokens，而走多模态注入仅 671 tokens，差 65 倍），完整取证见 **§15.6**。

### 15.2 四个参数（`plan_screenshot`，`desktop/api.rs`）

| 参数 | 默认 | 取值范围 | 说明 |
|---|---|---|---|
| `use_ui_tree` | **false**（2026-12-21 调整） | bool | 是否附带 UIA 元素树。**默认 false —— 元素树归 `desktop_snapshot`（唯一权威来源）**，本工具默认只看画面。历史：曾默认 true，导致两工具职责重叠（会话 1912c78e 实测 screenshot 37.3% + snapshot 30.5% = **67.8%** 的上下文浪费） |
| `include_image` | **false** | bool | **true 时强制落盘并只返回 `image.saved_path` + `view_hint`，不再返回 `data_url`**（2026-12-18 形态改造，见 §15.6）。原因：base64 走文本通道（实测 0.64~0.68 tok/char），单张 65,499 字符 ≈ **43,900 tokens**；而 `recognize_image` 走多模态注入通道仅需 **671 tokens**（差 65 倍）。**默认 false 仍是最大一笔 token 节省** |
| `region` | `None` | `[x,y,w,h]` 帧内坐标 | 裁剪区域，原点 = 根窗左上（与 `frame_bounds` 同系） |
| `max_elements` | **80** | `1..=400`（`UIA_ELEMENT_LIMIT`，`probe.rs:781`） | 元素条数上限；默认 80 通常覆盖一屏主要可点控件，token 约为全量 1/5（`probe.rs:783-787`） |
| （附带）`include_title_bar` | **false** | bool | 是否包含标题栏条带元素（见 §12.3 第 5 条） |

### 15.3 关键实现细节：**不抓帧、不编码**，不是「生成了再丢掉」

`desktop/api.rs` 的 `grab_frame` 文档注释（原文要点）：

> 这是抓图的唯一入口：`include_image:false` 时上层根本不调用它，因此「不给图」可以真正做到**不抓、不编码、不占 IPC 带宽**，而不是「生成了再丢掉」——后者既耗时也毫无 token 收益。

```mermaid
flowchart TD
    A["desktop_screenshot(args)"] --> B["plan_screenshot(api.rs)<br/>默认 use_ui_tree=false / include_image=false<br/>（默认调用会报错，见 §15.4）"]
    B --> C{"include_image ?"}
    C -- false --> D["❌ 不调用 grab_frame<br/>❌ 不做 PNG 编码<br/>❌ 不落盘"]
    C -- true --> E["grab_frame → PrintWindow(PW_RENDERFULLCONTENT=2)<br/>+ 门禁(nonBlack/distinctColors) → PNG → 落盘<br/>（**不再 base64**，见 §15.6）"]
    D --> F{"use_ui_tree ?"}
    E --> F
    F -- true --> G["UIA 元素树（label 1..max_elements）"]
    F -- false --> H["仅 image 元信息（saved_path + view_hint）"]
    G --> I["返回体"]
    H --> I
```

### 15.4 参数组合硬校验（防「空返回体 + ok:true」）

| 组合 | 行为 | 代码 |
|---|---|---|
| `use_ui_tree:false` + `include_image:false` | **必须报错**（否则返回体什么都没有）。⚠️ **2026-12-21 起这是「不传任何参数」的默认组合，所以默认调用会走到这条** | `desktop/api.rs::plan_screenshot` 第 1 条校验 |
| `save:true` + `include_image:false` | **必须报错**（没有图可落盘，不得静默忽略） | `plan_screenshot` 第 3 条校验 |
| `use_ui_tree:true` + `include_image:true` | 允许（树 + 落盘图路径一起给，token 仍便宜：图片只给路径） | — |
| `include_image:true` + `save:false` | **必须报错**（落盘是路径传递的前置，见 §15.6.5） | `api.rs` `plan_screenshot` |
| `use_ui_tree:true` 单独传 | 允许（只要元素树）。但**平时看结构请直接用 `desktop_snapshot`**——更快且是唯一权威来源 | — |
| `include_image:true` 单独传 | 允许（默认路径：只看画面） | — |

报错文案必须给出出路（2026-12-21 重写后的原文）：

> 参数组合无效：本次调用什么都没要（use_ui_tree 与 include_image 均为 false），返回体将为空。要看界面结构请直接用 `desktop_snapshot`（它是元素树唯一权威来源，也更快）；要画面请传 `include_image:true`；两者都要则两个都传 true。

**为什么「两参皆 false 报错」这条在本轮变得关键**：它一直存在，但因为 `use_ui_tree` 曾默认 `true` 而**从未被默认路径触发**。默认值一改，它立刻成为必走路径——这正是「空返回体 + ok:true」陷阱的最后一道防线。

### 15.4.1 职责分离：为何 `use_ui_tree` 默认从 true 改成 false（2026-12-21）

**会话 1912c78e 实测**：

| 工具 | 次数 | 字符 | 占比 |
|---|---|---|---|
| `desktop_screenshot` | 12 | 71,240 | **37.3%** |
| `desktop_snapshot` | 11 | 58,263 | **30.5%** |
| 合计 | | | **67.8%** |

**根因**：两个只读工具**都能返回元素树**，模型自然混用。行为证据——12 次 `desktop_screenshot` 里 **11 次传了 `include_image:true`**（它真正要的是画面），但每次都还拖回 4,586~8,842 字符的元素树；模型还反复调小 `max_elements`（10 种不同值）试图压体积，说明它在手动替产品做优化。

**改造后的职责边界（不可混用）**：

| 工具 | 默认产出 | 何时用 |
|---|---|---|
| `desktop_snapshot` | **元素树**（唯一权威来源） | 要 label / 要控件信息 |
| `desktop_screenshot` | **仅画面**（`image.saved_path` + 门禁统计） | 要肉眼判断渲染/布局 |

**前端面板不受影响**：`src/desktop-panel/bridge.ts` 只在显式指定时才传 `useUiTree`（注释原文：「不传 ≠ 传默认值，避免以后端默认值变化时前端把它钉死」）；Tauri command 层已显式写 `use_ui_tree:false`，与新默认值一致。

> **`save:true` 的产出归属（2026-12-18 定案，同日形态改造后已修订）**：落盘到 `<tmp_root>/screenshots/desktop/<session_id>/`，属**缓存层**，受每会话 200 个 / 24 小时配额回收（见 §16.3、§16.5）。`save` 是调试辅助手段，**不是**长期证据留存通道。⚠️ 修订点：改造前此处写「面板展示走 `include_image:true` 的 `data_url` 内存通道，不依赖落盘」——**该说法已失效**，工具面不再返回 base64，面板改由 `commands.rs` 读 `saved_path` 自行编码（见 §15.6.6），因此落盘成了面板的前置。文件被回收只影响「回看已被回收的历史截图」，不影响模型链路。若需长期留存，应新增独立参数（如 `save_to_artifact:true`）走 ArtifactManager，而不得改变 `save` 现有语义。

### 15.5 参考来源

| 来源 | 借鉴点 |
|---|---|
| Windows-MCP 的 `use_vision`（默认 `False`） | 「默认不给图、按需给图」是业界一致取舍，不是本项目臆造 |
| OpenAI 「截图进入多模态上下文的 token 成本」常识 | 图片 token 与像素面积相关，全窗口 PNG 是最大的单点浪费 |

> 设计纪律：**默认只给文本树**必须写进工具描述（`tools/specs.rs:1131` 已写「⚠️ 默认不返回图片，这不是故障」），否则模型会把「拿不到图」误判为工具故障并反复重试。

### 15.6 图片交互形态：路径传递而非 base64（2026-12-18）

#### 15.6.1 事故数据（实测，不是估算）

会话 `d2306dc9`（一次真实桌面调试）：

| 指标 | 数值 |
|---|---|
| 单会话 prompt 起止 | 8,775 → **618,216**（**70.5 倍**） |
| 单 run 累计 tokens | **1,318 万** |
| 全会话字符 | 957,776，其中 **base64 占 804,568（84.0%）** |
| 单张 base64 字符数 | 65,499 |

即：**会话里 84% 的字符是被当作普通文本搬运的图片编码**，与「模型是否真的看了图」无关 —— 它只是躺在上下文里被反复复利。

#### 15.6.2 决定性证据：同一个模型，两条通道 tok/char 差一倍

| 回合类型 | tok/char |
|---|---|
| 含 `data_url`（base64） | **0.64~0.68** |
| 纯文本 | **0.37~0.41** |

base64 的字符集信息密度远高于自然语言，tokenizer 切得极碎，**连打折都没有**：它按最贵的方式计价。

#### 15.6.3 两条通道对比

| 通道 | 承载方式 | 单图成本 | 是否进 prompt |
|---|---|---|---|
| `desktop_screenshot` 旧 `data_url` | 普通**文本**字段（MCP 返回体字符串） | 65,499 字符 ≈ **43,900 tokens** | 是，且**每轮复利** |
| `recognize_image(path=...)` | `MULTIMODAL_IMAGE_DIRECT` **多模态注入**通道 | **671 tokens** | 是，但一次一图、无复利爆炸 |

**差距 65 倍**。同一张图，走错通道就是 65 倍的账单。

#### 15.6.4 正确形态（对齐浏览器 `browser_screenshot` 的已验证做法）

`desktop_screenshot` 的 `include_image:true` 不再拼 base64，而是：

1. **强制落盘**（`include_image:true` 隐含 `save:true`，见下表）；
2. 返回 `image.saved_path` + `image.view_hint`（外加 `frame_width/height`、`bytes`、`downsampled` 等元信息）；
3. `view_hint` 明确指引：需要看画面请调 `recognize_image(path="...")`，仅需结构用 `desktop_snapshot`。

```mermaid
flowchart LR
    A["desktop_screenshot(include_image:true)"] --> B["抓帧 + 门禁 + PNG 编码"]
    B --> C["spawn_blocking:<br/>downsample_for_llm(1536) + 落盘"]
    C --> D["返回 image.saved_path + view_hint<br/>（返回体无任何 base64）"]
    D --> E{"模型需要看画面？"}
    E -- 否 --> F["只用元素树 / saved_path<br/>token ≈ 0"]
    E -- 是 --> G["recognize_image(path)<br/>多模态注入 ≈ 671 tokens/张"]
```

#### 15.6.5 参数语义表

| 参数组合 | 行为 |
|---|---|
| 不传 `include_image`（默认 false） | 只返回元素树，**不抓帧、不编码**（最省） |
| `include_image:true` | **落盘 + 返回 `saved_path` + `view_hint`，不返回图片字节** |
| `include_image:true` + `save:false` | **报错**（不可能给图却不落盘 —— 落盘是「路径传递」的前置，静默忽略会让模型拿到一个空 image 对象） |
| `save:true` + `include_image:false` | **报错**（没有图可落盘，见 §15.4） |

另：`MAX_PNG_BYTES` 由 4MB 收紧为 **512KB**，超限报错指引「用 `region` 缩小范围」或「改用 `desktop_snapshot` 只看结构」。

#### 15.6.6 面板与模型的分离（关键隐式耦合点）

「不给模型 base64」**不等于**「前端面板看不到图」。两者走的是两条不同的路：

| 消费方 | 入口 | 如何拿到图片 |
|---|---|---|
| 模型 | `desktop_*` **工具面**（MCP 扩展目录） | 只拿 `saved_path` + `view_hint`，**永远没有 base64** |
| 前端面板 | Tauri command `commands.rs::desktop_screenshot` | 命令层读工具返回的 `image.saved_path`，由 `panel_data_url_from_saved_path()` **自行读盘 + 编码**成 `data_url` 返回给前端 |

图片只在前端内存里渲染，**不进 prompt**，因此不产生任何模型 token 成本。

> ⚠️ **这是一处隐式耦合**：面板依赖工具面「已经落盘」这个副作用。改造时曾差点因此**面板白屏**（工具面不返回 base64 了，面板若还去读 `data.data_url` 就拿到 `null`）。现有两道护栏：
> 1. `panel_data_url_from_saved_path()` 在 `saved_path` 缺失或文件读不到时**返回 `null` 而不 panic**，前端走「未返回图片」提示分支而非静默白屏；
> 2. 回归测试 `commands::tests::test_panel_data_url_from_saved_path`（4 种情形：缺 `saved_path` / 文件不存在 / 真实 PNG / 空值）。

### 15.7 desktop_snapshot 返回体体积治理（2026-12-18）

> §15.6 解决的是「**图片**别走文本通道」（省掉 84% 字符）；本节解决的是剩下那一半问题：**纯文本返回体自己也有 4.4K 的固定开销地板**。
> 一句话结论：**`desktop_snapshot` 的体积大头不在元素上，而在「每次逐字重复的样板」上**——所以调小 `max_elements` 根本压不动它。

#### 15.7.1 C1. 基线数据（实测，会话 `2c79532a`）

| 指标 | 数值 |
|---|---|
| `desktop_snapshot` 调用次数 | **28 次** |
| 累计字符 | **210,043 字符** |
| 占全部 tool 结果比例 | **61.8%** |

对 28 次调用的（元素数, 返回字符数）做线性拟合：

```
返回体字符数 ≈ 4,442（固定开销） + 109 × 元素数
```

**固定开销 4,442 字符的构成**（逐项实测，合计 ≈ 4,098，余量为信封与零散字段）：

| 组成部分 | 字符数 | 特征 |
|---|---|---|
| `data.windows`（窗口枚举列表） | **1,777** | 只随**窗口数**波动，**与 `max_elements` 完全无关** |
| 三段说明文字（`detail_note` / `coordinate_note` / `label_semantics`） | **514** | 每次**逐字相同**重复 |
| `capability` 区块 | **673** | 每次逐字相同 |
| `strategy` 区块 | **349** | 每次逐字相同（且与 `capability` 字段大量重叠） |
| `session` 区块 | **326** | 每次逐字相同 |
| 其余固定字段（`root_rect` / `inject_target` / 计数器等） | ≈ 459 | 每次几乎相同 |

结论：**约 3/4 的固定开销是「同一段 JSON 被搬运 28 遍」**，与元素数量无关。这正是 `desktop_batch` 早已用 `ok_json_compact` 解决的问题（见 `desktop/api.rs:188-190` 注释），只是 `desktop_snapshot` 当时被误认为「调用次数少、可忽略」而漏掉了。

#### 15.7.2 C2. 关键异常现象：调小 `max_elements` 反而变大

会话 `2c79532a` 里模型为了压体积，**连续试了 10 档 `max_elements`**：

```
120 → 90 → 60 → 50 → 40 → 30 → 20 → 12 → 6 → 1
```

结果不降反升的**反直觉事实**：

| 参数 | 返回字符数 |
|---|---|
| `max_elements: 6` | **3,934** |
| `max_elements: 1` | **4,551**（**比 6 还大 617 字符**） |

**原因**：`data.windows` 是**按 `EnumDesktopWindows` 枚举到的窗口列表**，长度随当时的窗口数波动（1,777 字符只是均值），**完全不随 `max_elements` 变**。把元素砍到 1 条，省下的 109×5 ≈ 545 字符，被窗口列表的自然波动轻松抵消。

**这就是一个「4.4K 地板」**：无论模型把 `max_elements` 调到多小，返回体都不会低于 ≈ 4,442 字符。模型无法从返回体看出这一点，只能凭「越小越省」的直觉盲目调参 10 次，**10 次全部无效**，还额外烧掉 10 次调用。

> 📌 **本次改造的反向验证信号**：地板消除后，`max_elements:1` 的返回体必须**小于** `max_elements:6`。若仍相反，说明固定开销没被真正削掉（详见 C7）。

#### 15.7.3 C3. 五项措施与每次节省量

| 措施 | 机制 | 每次节省 |
|---|---|---|
| `data.windows` 按需 | 新增 `debug` 参数（默认 `false`，`arg_bool` 解析）；默认只返回 `window_count` + `window_title`，列表仅在 `debug:true` 时给出 | **~1,777** |
| 说明文字去重 | `detail_note` / `coordinate_note` 仅在 `element_detail` 变化时返回；会话级指纹存在 `session.rs` 的 `last_element_detail: Mutex<Option<String>>`（`:97` 字段、`:584` setter、`:593` getter、`:598` reset） | **~389** |
| 信封精简 | `desktop_snapshot` 从 `ok_json` 改为 `ok_json_compact`（调用点 `desktop/api.rs:1401`；`ok_json_compact` 定义在 `:309`） | **~1,022** |
| 字段去重 | `a11y_force_enabled` / `uia_elements_count` / `uia_names_usable` 原先各出现 2~3 次，现统一只在 `data` 顶层留一份（`api.rs:896-901`） | **~150** |
| debug_state 去重 | `desktop_get_debug_state` 删除 `data.capability`；`data.strategy` 只保留与顶层**不重叠**的排障字段（`inject_target_hwnd` / `mouse_channel` / `mouse_enabled` / `warnings`） | **~673** |

合计：常规 `desktop_snapshot` 单次可削 **≈ 3,300 字符**，固定地板从 4,442 降到 **< 1,500**。

**两项支撑性实现选择（不是巧合，是刻意）**：

1. **纯函数化**：返回体的 `data` 构造被抽成纯函数 `snapshot_data_json(...)`（`api.rs:820`），无 Win32、无锁、可穷举单测。理由写在函数注释里：四条体积规则必须在**不启动真实窗口**的前提下可断言，否则只能靠 `#[ignore]` 真机测试，回归成本极高。
2. **开关是 `full_notes: bool` 而非「判断当前模式」**：纯函数不读会话状态，由调用方查 `last_element_detail` 后决定传 `true/false`，保证单测可枚举两种分支。

#### 15.7.4 C4. 为什么 `label_semantics` 绝对不能删（护栏论证）

去重的诱惑是**「三条说明一起省」**（514 字符）。但其中 `label_semantics` 是**唯一不能省的那条**，原因是它有真实事故背书：

> **历史会话 `0e7c27ad`**：模型先用全窗口快照拿到一批 label，随后用 `region` 缩窄重新快照。**新列表的 label 与旧快照的 label 并不是同一批元素**——`region` 缩窄后 label 会重新分配。
> 模型看的是 label `8 = "新建会话"`，按下去的却是新列表里的 label `8 = "选择图片"`。点击**静默打偏**，回执写成 `verdict="no_widget_at_point"`。
> **模型完全无法从返回体判断这是「label 错配」而不是「那里本来就没有控件」**——它只会换个坐标重试，越试越偏。

这类事故的唯一提示来源，就是 `label_semantics` 这段文字（它明确写了 label 的作用域与 `region` 下需要重新绑定）。因此：

| 字段 | 处置 | 判据 |
|---|---|---|
| `detail_note` | 可去重 | 内容只描述 `element_detail` 档位差异，模式不变时信息量为 0 |
| `coordinate_note` | 可去重 | 同上（坐标口径说明随模式变，不随调用变） |
| `label_semantics` | **必须无条件、逐字、每次返回** | 它是**跨快照失效**的唯一提示；省掉它，就等于把一类静默打偏事故变回「不可诊断」 |

代码上的护栏形态（`api.rs:846-852`）：`label_semantics` 的 `insert` **写在 `if full_notes` 之前**，即它根本不参与那个开关。任何人想「顺手也去重一下」，必须先改这段结构，而不是只删一行。

> 设计纪律：**省 token 不能以「丢掉唯一诊断线索」为代价**。宁可每次多花 137 字符，也不能让 label 错配重新变成不可见故障。

#### 15.7.5 C5. 省略时为什么还要留一行提示

`detail_note` / `coordinate_note` 被省略时，返回体**不是静默缺字段**，而是给出 `notes_omitted` 一行（`api.rs:803` `SNAPSHOT_NOTES_OMITTED`）：

> 「`detail_note` / `coordinate_note` 与上次相同（`element_detail` 模式未变），已省略；切换模式会重新返回」

**为什么这行必须留**（函数注释原文的理由）：

```mermaid
flowchart TD
    A["模型看到 uia_elements 里没有 detail_note"] --> B{"有没有 notes_omitted 提示？"}
    B -- 无 --> C["❌ 判为「工具坏了 / 字段没实现」<br/>反复重试、换参数、甚至改用截图目测"]
    B -- 有 --> D["✅ 判为「上次已经给过了」<br/>继续正常用 label"]
```

即：**字段缺失与「已给过」在语义上完全不同，但模型看不到区别**。一行提示的成本约 70 字符，换来的是避免一整轮无效重试——这是本次唯一「主动增加字符」的改动。

#### 15.7.6 C6. 边界声明：本轮**没有**动的东西

改动范围必须明确，否则后续会误以为「凡返回体都精简了」：

| 对象 | 状态 | 理由 |
|---|---|---|
| `desktop_probe` / `desktop_launch` | **仍用 `ok_json` 完整版**（`capability` + `strategy` 全量） | 二者每个会话只调 **1~3 次**，且它们是**能力矩阵的权威来源**——模型判断「键盘能不能用、靶点是 child 还是 root」就靠这里。为省一次几百字符而让能力不可见，代价远大于收益 |
| `desktop_batch` 的 note 去重机制 | **不变** | 上一轮已落地（`ok_json_compact` 精简 `capability`），本轮未触碰 |
| 落盘 / 清理逻辑（§16，上一层任务） | **零改动** | 本节只改「返回体长什么样」，不动「文件写在哪、什么时候回收」 |
| `desktop_screenshot` | **零改动** | 其体积治理已在 §15.6 完成（去 base64），本轮不涉及 |
| `data.windows` 的**枚举逻辑** | **不变**，仅默认不序列化 | `debug:true` 时内容与改造前完全一致，排障能力未受损 |

> 一个容易误读的点：`ok_json_compact` **不是「永远不带 capability」**。它保留 6 个「能不能操作」的关键字段 + `warnings`，只是不再带静态全量矩阵（详见 `api.rs:186-190` 的设计注释）。而 `err_json` **永远用完整版**——失败的首要原因通常就是能力不具备，此时必须把矩阵和错误一起给出。

#### 15.7.7 C7. 验收指标

| 指标 | 基线 | 目标 |
|---|---|---|
| 单次 snapshot（约 40 元素） | **7,500 字符** | **< 2,800** |
| 固定开销地板（`max_elements:1`） | **4,551** | **< 1,500** |
| snapshot 占 tool 结果总量 | **61.8%** | **< 35%** |

**反向验证指标（敏感信号，最值得先看）**：

> 改造后，`max_elements:1` 的返回体应 **`小于`** `max_elements:6`。

理由：这正是 C2 那个异常现象的镜像。地板存在时，`max_elements:1` 会因窗口列表波动而**大于** `max_elements:6`；一旦 `data.windows` 默认不返回、说明文字按指纹去重、信封精简，元素数重新成为唯一变量，**大小关系必然翻正**。

即：
- 若 `1 < 6` 成立 → **固定开销地板已消除**（体积随元素数单调）；
- 若仍出现 `1 ≥ 6` → 说明某处仍有「与 `max_elements` 无关的固定大字段」在返回，须逐项复查 C3 的五项措施是否都真正生效。

**回归验证**：`cargo test --lib -j 1` → **677 passed / 0 failed / 12 ignored**（`desktop::` **195 passed**）。其中体积治理相关断言全部落在纯函数 `snapshot_data_json` / `debug_state_session_payload` 上（无需真实窗口即可跑），覆盖：默认不含 `windows` 列表、`debug:true` 含 `windows`、同模式二次调用缺 `detail_note`、切模式后重新出现、**`label_semantics` 始终存在**、重复字段各只出现一次、`debug_state` 中 `capability` 不重复。

> ⚠️ **测试必须带 `-j 1`**：本机可用内存常低至 3GB，并行链接阶段易触发 `rustc-LLVM ERROR: out of memory`（见 §11 的警告），这不是代码问题。

---

## 16. 落盘分层：「资产 vs 缓存」（2026-12-18 新增）

### 16.1 为什么需要分层

会话 `cb6fcc1d89214b6c9954864f2b21d01a` 实测暴露两类问题：

1. **污染调用方项目**：17 张桌面截图（约 2.2MB）被写进 `F:/WorkSpace/Other/mygo_chat_agent/.harness/tmp/`。原因是落盘用 `ctx.workspace.join(".harness/tmp")`，而 `ctx.workspace` 是**调用方 Agent 会话的工作区**，不是本程序的临时空间。
2. **缓存散落无治理**：诊断日志与临时图片分别落在 `%TEMP%/harness_desktop_logs`、`%TEMP%/harness_browser_logs`、`%TEMP%/harness_screenshot`，无统一根、无配额、无回收。

同时桌面截图与浏览器截图的治理成熟度差距极大：

| 维度 | 浏览器截图 | 桌面截图 |
|---|---|---|
| 正式产物 | `ArtifactManager::store_screenshot`（`browser/mod.rs:589`） | **无**，裸 `std::fs::write` |
| 落盘位置 | `<data_dir>/sessions/<id>/artifacts/` | `ctx.workspace/.harness/tmp/` |
| 去重 | SHA-256 CAS 内容寻址，物理零冗余 | 无 |
| 缩略图 | 自动下采样 | 无 |
| 配额 | 20 张/会话，mtime FIFO（`DEFAULT_MAX_SNAPSHOTS`） | **无，无界增长** |
| 清理 | `purge_session` 随会话删除/归档联动 | 无 |

### 16.2 分层原则（唯一判据）

> **该文件是否可能被前端 UI 展示、或被用户事后回看？** 是 → **资产**；否 → **缓存**。

| 类别 | 存储位置 | 治理机制 |
|---|---|---|
| **持久资产** | `<data_dir>/sessions/<uuid>/artifacts/` | ArtifactManager：CAS 去重 + 缩略图 + 20 张滚动配额 + `purge_session` 联动 |
| **临时缓存** | `<tmp_root>/` 下对应分区 | `sweep_tmp`：数量 + 年龄双阈值回收 |

### 16.3 已定案的具体档位归属

| 产物 | 档位 | 理由 |
|---|---|---|
| 浏览器正式截图（`ArtifactManager`） | **资产** | 前端展示 + 用户回看 + 已有成熟 CAS/配额/purge |
| 浏览器 legacy 快捷文件 | 缓存 | 固定名覆盖写，无回看价值，纯兼容用途 |
| 桌面 `desktop_batch` screenshot 步 | 缓存 | 单轮可产 17 张；`saved_path` 唯一消费者是模型 `recognize_image`，读完即弃 |
| **桌面 `desktop_screenshot(save:true / include_image:true)`** | **缓存（已定案）** | `save` 本是调试辅助；2026-12-18 形态改造后 `include_image:true` 隐含落盘，`saved_path` 成为模型 `recognize_image` 与前端面板（`commands.rs` 读盘自行编码）的共同入口。归属仍是缓存：被回收只影响历史回看，不影响模型链路与面板新截图 |
| 诊断日志 | 缓存 | 排障用，2MB 轮转（不走 sweep） |

> ⚠️ **施工红线**：`desktop_screenshot` 的 `save:true` **不得**改走 ArtifactManager。若后续真有「长期留存证据」需求，应新增独立入口（如 `save_to_artifact:true`），而不是把现有 `save` 语义偷换。

### 16.4 桌面与浏览器的统一性结论

**能统一治理骨架，不能共用同一落点。**

| 共用（统一） | 不共用（分层） |
|---|---|
| 统一 tmp 根 `paths::app_tmp_root()` | 浏览器正式截图走 ArtifactManager（资产层，**保持不动**） |
| 统一回收 `paths::sweep_tmp()` | 桌面截图走 tmp 根（缓存层） |
| 统一便捷函数 `paths::screenshot_dir(owner)` | 浏览器 legacy 文件走 tmp 根（缓存层） |
| 统一日志根 `paths::app_tmp_dir(Logs)` | — |

**一句话：资产归数据目录，缓存归 tmp 根**。桌面只有缓存档；浏览器双档（缓存 + 资产）。

### 16.5 tmp 根架构

唯一入口：`src-tauri/src/paths.rs` 的 `app_tmp_root() -> PathBuf`（`OnceLock<PathBuf>` 缓存，避免每帧探测）。

**候选顺序**（均须实测可写，**不能硬编码** `std::env::temp_dir()`——参照 `browser/fs_probe.rs` 头部记录的低完整性级别 ExitCode 21 事故）：

1. 环境变量 `HARNESS_TMP_DIR`（便于排障 / CI）
2. `<系统 TEMP>/harness_mini`
3. `<数据目录>/.tmp`（TEMP 不可写时的降级）
4. `<exe 同级>/tmp`（最后兜底）

**目录布局**（2026-12-18 起桌面截图**按会话分目录**）：

```
<tmp_root>/                          # 默认 %TEMP%/harness_mini
  screenshots/
    desktop/
      <session_id>/                  # 按会话隔离，会话删除时整目录清理
    browser/
      browser_screenshot.ext         # legacy 固定名覆盖
  logs/                              # desktop_debug.log / browser_debug.log（共用）
  archive/                           # tool_output_archive 大结果归档
  misc/
```

> ⚠️ **历史遗留**：若 `screenshots/desktop/` 顶层仍然存在 `desktop_batch_*_<ms>.png` 这类散文件，那是**改造前**（未分目录）的产物，新代码不会再写到这里。它们会被启动期 GC（年龄 > 24h 后）或手动清理回收，**可安全删除**。

**回收阈值**（`sweep_tmp_recursive` 的 `max_files` 是**每目录**配额，不是全局额度）：

| 目录 | max_files | max_age_hours | 调用时机 |
|---|---|---|---|
| `screenshots/desktop`（**每个会话子目录各自** 200） | 200 | 24 | ① 一次 `desktop_screenshot` 调用结束后调一次；② 一次 `desktop_batch` 结束后调一次；③ **启动期异步兜底一次**。均不在每次落盘后调（避免单次请求内反复扫描目录） |
| `screenshots/browser` | 10 | 24 | legacy 固定名单文件，上限极低即可（启动期异步一次） |
| `logs` | — | — | 沿用既有 2MB 轮转，不走 sweep |

**配额语义澄清**：`sweep_tmp_recursive(dir, 200, 24)` 的实现是「先收集 `dir` 的直接子目录快照 → 每个子目录各调一次 `sweep_tmp(sub, 200, 24)` → 再对 `dir` 顶层散文件调一次 `sweep_tmp(dir, ...)` → 最后删除空子目录」。因此 N 个非空会话目录的理论上限约为 `(N+1) × 200`，**不是** 200。这样设计是为了让**单个会话**不会因其它会话的截图而饿死（改造前共享目录下，一个跑飞的会话能把别的会话的图挤掉）。

**安全约束**：`sweep_tmp` / `sweep_tmp_recursive` 的入参路径**必须** `starts_with(app_tmp_root())`，否则返回 `Err` —— 防止误传路径导致删除业务文件或数据目录。`sweep_tmp_recursive` 只删文件 + 删**空**子目录（`read_dir(sub).next().is_none()` 才 `remove_dir`，**绝不用 `remove_dir_all`**）。

### 16.5.1 三层清理机制（2026-12-18）

| 层 | 触发时机 | 实现 |
|---|---|---|
| **写入时** | 每次 `desktop_screenshot` / `desktop_batch` 落盘后 | `sweep_tmp_recursive(session_dir, 200, 24)` |
| **会话删除** | `commands.rs::delete_session` 的 `spawn_blocking` 内 | `remove_dir_all(session_screenshot_dir("desktop", &id))`（**先 `starts_with(app_tmp_root())` 断言再删**） |
| **启动时** | `lib.rs` setup 内的 `tauri::async_runtime::spawn_blocking` | `sweep_tmp_recursive(screenshot_dir("desktop"), 200, 24)` + `sweep_tmp_recursive(screenshot_dir("browser"), 10, 24)` |

**为什么必须三层**：

- **只靠「写入时」是不够的** —— 这是改造前**真实存在的缺陷**：用户跑完一轮调试就不再调工具了，目录里的图既没人再触发 sweep、也没人删，于是**永久残留**。越长越多，最后只能手动清 `%TEMP%`。
- **「会话删除」覆盖正常生命周期终点**：用户主动删除会话是最常见的收尾动作，此时整目录回收最干净（一整个会话的所有截图一起走）。
- **「启动时」覆盖异常终点**：崩溃 / 任务管理器强杀 / 断电时，`delete_session` 根本不会执行，只能靠下一次启动兜底。同时它还顺带回收历史遗留的散文件。
- 三层都在异步 / 阻塞线程池里执行，**绝不阻塞启动与工具调用主路径**。

**相关回归测试**：`paths::tests::sweep_tmp_recursive_enforces_per_subdir_quota`、`sweep_tmp_recursive_removes_empty_subdir`、`sweep_tmp_recursive_rejects_outside_root`、`session_screenshot_dir_is_under_root_and_contains_session_segment`、`session_screenshot_dir_sanitizes_and_isolates_sessions`。

### 16.6 迁移点清单

| 位置 | 现状 | 改为 |
|---|---|---|
| `desktop/api.rs`（`desktop_screenshot` save） | `ctx.workspace.join(".harness/tmp")` | **`session_screenshot_dir("desktop", &session_key)`** + 调用末尾 `sweep_tmp_recursive(session_dir, 200, 24)` |
| `desktop/api.rs`（`desktop_batch` screenshot 步） | 同上 | 同上（batch 结束后调一次 `sweep_tmp_recursive(screenshot_dir("desktop"), 200, 24)`） |
| `commands.rs::delete_session` | 无截图目录联动 | `spawn_blocking` 内 `remove_dir_all(session_screenshot_dir("desktop", &id))`，**先 `starts_with(app_tmp_root())` 断言**（见 §16.5.1） |
| `lib.rs` setup | 无启动期 GC | `spawn_blocking` 内对 desktop(200/24h) 与 browser(10/24h) 各扫一次（见 §16.5.1） |
| `desktop/diag.rs` | `TEMP/harness_desktop_logs` | `app_tmp_dir(Logs)` |
| `browser/mod.rs`（legacy 快捷文件） | `ctx.workspace/.harness/tmp/` | `screenshot_dir("browser")` |
| `browser/diag.rs` | `TEMP/harness_browser_logs` | `app_tmp_dir(Logs)` |
| `browser/mod.rs`（正式资产） | `ArtifactManager` | **保持不动** |

---

## 17. 相关文档

| 文档 | 关系 |
|---|---|
| `docs/DESKTOP_APP_LIVE_TEST_MATRIX.md` | 本文的**验收证据载体**；第一~八部分为 P0-A/P0-B 探针实测，「九、三点五」「九、四点五」「九、四点八」「九、四点九」为实现阶段实跑结果与缺陷修复记录，「十」为 2026-12-17 可用性修复（可发现性 + 会话事件）的待验收用例，**「十一」为 2026-12-17 UIA 元素锚点与 token 分级验收用例（A-01~A-12），当前全部 `TODO`** |
| `docs/BROWSER_PANEL_LIVE_TEST_MATRIX.md` | 格式与判定纪律的范本（AUTO/MANUAL 分区、四态词汇、证据回写纪律） |
| `.harness/memory/profile.md` | 已沉淀的 Win32 陷阱（`EnumXxx` 返回 FALSE、`PrintWindow` 在 `Win32_Storage_Xps` 等） |
| `.harness/plans/20261216-桌面应用-computer-use-隐藏桌面隔离---面板截图---注入操作.md` | 权威计划与分步 Checklist |
| `.harness/plans/20261218-桌面调试点击精度修复与统一-tmp-缓存目录治理.md` | **本轮（v3）**：§12.3.1 title_bar 规则修正、§12.6 verdict 四档、§16 资产 vs 缓存分层的施工计划与验收清单 |
