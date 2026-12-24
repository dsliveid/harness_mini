/**
 * 虚拟桌面调试面板 —— 前端类型定义（2026-12-16 骨架阶段）
 *
 * ⚠️ 本文件的所有字段均为**前端推定**，等待后端 probe 实现后对齐。
 * 权威依据：`.harness/memory/profile.md` 的 P0-A / P0-B 实测结论：
 *   · 抓图只有 `PrintWindow(PW_RENDERFULLCONTENT=2)` 可信（PW0 / BitBlt 永不当成功）
 *   · 注入必须打到「客户区面积最大的子窗口」，打根窗口静默丢弃（injectTarget）
 *   · 自绘框架有 UIA 树但 Name 全空（uiaNamesUsable=false），只能坐标点击
 *   · 自绘框架坐标只取 lParam、从不调 GetCursorPos（cursorPosGuarded）
 *   · 键盘分级：Chromium → CDP 可用；自绘 → 'none'，必须明确提示不支持
 *
 * 命名约定：后端 Rust 侧使用 snake_case，经 serde 序列化到前端后
 * 由 bridge 层统一转换为 camelCase（见 `src/desktop-panel/bridge.ts`）。
 */

/** 能力矩阵（后端 probe 返回，9 项并行于计划步骤 6） */
export interface DesktopCapability {
  /** UIA 树是否存在。注意：存在 ≠ 可用（自绘框架有树但 Name 全空） */
  uiaAvailable: boolean;
  /** UIA 控件的 Name 是否可用来定位控件（自绘框架常为 false） */
  uiaNamesUsable: boolean;
  /** 实际抓图通道，预期 'printwindow'。其它值（'bitblt' / 'pw0'）视为不可信 */
  captureChannel: string;
  /** 鼠标注入靶点：root = 主窗口，child = 客户区面积最大的子绘制窗口 */
  injectTarget: "root" | "child";
  /** injectTarget === 'child' 时的子窗口 HWND（十进制），用于日志与排查 */
  injectTargetHwnd?: number;
  /** true 表示目标程序的点击坐标只取自消息 lParam、不做物理光标校验（真，即 PostMessage 可注入） */
  cursorPosGuarded: boolean;
  /** 是否存在可用的 CDP 端点（决定键盘能否走 dispatchKeyEvent / insertText） */
  cdpAvailable: boolean;
  /** 键盘通道分级：'none' 时必须在前端明确提示「不支持文本输入注入」 */
  keyboardChannel: "cdp" | "none";
  /** 框架指纹（如 'electron' / 'mygo' / 'unknown'），仅用于展示与文案 */
  frameworkHint: string;
  /**
   * 启动时是否真的追加了 `--force-renderer-accessibility`
   * （后端 `a11y_forced` / `a11y_force_enabled`）。
   *
   * 这是「UIA 元素树是否可信」的**启动期事实**：不带该 flag 的 Chromium/Electron
   * 只有 14 个外壳节点，带 flag 有 400+ 个。undefined = 后端命令层尚未透传该字段，
   * UI 必须显示「未知」而**不能**当成 false（否则会误导用户去重启会话）。
   */
  a11yForceEnabled?: boolean;
  /** 后端最近一次 UIA 快照的元素数。undefined/null = 未透传，UI 显示「—」而不是 0 */
  uiaElementsCount?: number | null;
}

/** 面板关注的会话概要（后端 desktop_probe 返回） */
export interface DesktopSessionInfo {
  /** 会话键，与 desktop_launch 时的入参一一对应 */
  sessionKey: string;
  /** 进程 PID（关闭时后端需按精确 PID 回收） */
  pid: number;
  /** 目标窗口标题，用于人工确认抓到的是对的窗口 */
  title: string;
  /** 隐藏桌面名称（CreateDesktopW 创建），用于排查隔离是否生效 */
  desktopName: string;
  capability: DesktopCapability;
}

/** 矩形（与后端 `RectI32` 的 JSON 同构：left/top/right/bottom） */
export interface DesktopRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

/** 点（帧内坐标） */
export interface DesktopPoint {
  x: number;
  y: number;
}

/**
 * UIA 元素（元素锚点点击的唯一事实来源）。
 *
 * 字段与后端 `src-tauri/src/desktop/probe.rs` 的 `UiaElement::to_json` **逐项对齐**
 * （后端 JSON 是 snake_case，bridge 层统一转成下面的 camelCase）。
 *
 * 坐标系两条，别混：
 *   · `bounds` = **屏幕坐标**（UIA 原样返回，与 `GetWindowRect` 同坐标系，仅用于核对）
 *   · `frameBounds` / `center` = **帧内坐标**（原点 = 根窗 `GetWindowRect` 左上角），
 *     `center` 就是能直接喂给 `desktop_click(x,y)` 的值
 */
export interface UiaElement {
  /** 快照内稳定 ID（1..N）：`desktop_batch` 的 click label 就引用它 */
  label: number;
  /** 可访问性名称（可能为空；`"?"` 之类是图标字形噪声，见 usableName） */
  name: string;
  /** 原始控件类型（如 `"ControlType.TabItem"` 或归一化后的 `"TabItem"`） */
  controlType: string;
  /** 归一化语义角色（button / tab / edit / menuitem / text / pane / ...） */
  role: string;
  /** AutomationId，比 name 更抗本地化 */
  automationId: string;
  /** 窗口类名（后端透出，可能为空串） */
  className: string;
  /** 屏幕坐标矩形（原样，供人工核对） */
  bounds: DesktopRect;
  /** 帧内坐标矩形（原点 = 根窗左上角，与截图同坐标系） */
  frameBounds: DesktopRect;
  /** 帧内中心点（**可直接点**） */
  center: DesktopPoint;
  /** 是否 enabled */
  enabled: boolean;
  /** 是否在屏幕外（跨屏/滚动列表）：标记但保留，其坐标不可信 */
  offscreen: boolean;
  /** 是否支持 InvokePattern（可被 UIA 直接调用） */
  isInvokable: boolean;
  /** 是否可获得键盘焦点 */
  isKeyboardFocusable: boolean;
  /** 树深度（根的子节点为 1） */
  depth: number;
  /** 是否位于标题栏条带（该区域是 最小化/最大化/关闭，默认剔出可点候选） */
  inTitleBar: boolean;
  /**
   * name 是否真的可用于定位（前端复刻后端 `name_is_usable` 的判据）。
   * 空串 / `"?"` / 全为 `?`+U+FFFD 的图标字形噪声 → false
   */
  usableName: boolean;
}

/**
 * 元素快照信封（对应后端 `uia_elements` 区块 + 同源能力字段）。
 *
 * 后端 `desktop_snapshot` 的 `data` 里既有嵌套的 `uia_elements` 区块，
 * 也有平铺的 `a11y_force_enabled` / `uia_elements_count` 等字段（同源冗余），
 * bridge 用 `??` 双向兜底，任意一层缺失都能还原。
 */
export interface DesktopSnapshot {
  /** 元素列表（已归一化为 camelCase） */
  elements: UiaElement[];
  /** 本次返回的元素条数（= elements.length，便于展示） */
  count: number;
  /** UIA 树总节点数（descendantCount）。**a11y 是否激活就看它**（14 vs 400+） */
  descendantCount: number;
  /** 有 name 的节点数 */
  namedCount: number;
  /** 过滤前的原始元素数 */
  rawElementCount: number;
  /** 是否包含标题栏条带元素 */
  includeTitleBar: boolean;
  /** 后端元素条数上限 */
  maxElements: number;
  /** 启动时是否真的追加了 a11y flag */
  a11yForceEnabled: boolean;
  /** UIA 树是否可用 */
  uiaAvailable: boolean;
  /** UIA 名称是否可用 */
  uiaNamesUsable: boolean;
  /** 后端给出的中文告警（如「UIA descendant 仅 14 个，大概率 a11y 未激活」） */
  warnings: string[];
  /** 快照 TTL（ms）：超过该时长 label 点击会被 stale 检测拒绝 */
  snapshotTtlMs: number;
  /** 采集时间戳（ms，前端本地时间） */
  capturedAt: number;
}

/** 单帧截图（后端 desktop_screenshot 返回） */
export interface DesktopFrame {
  /**
   * data URL（含 `data:image/png;base64,` 前缀）或裸 base64，由 bridge 统一补前缀。
   *
   * ⚠️ 二期改造后后端 `include_image` 默认 **false**（只给文本元素树，省 token），
   * 此时该字段为空串 —— UI **不得**把它当成「抓图失败」，请看 `hasImage`。
   */
  dataUrl: string;
  /** true = 本帧真的带图；false = 只有结构（按需加载图的正常态，不是错误） */
  hasImage: boolean;
  /** 帧的真实像素宽（点击坐标换算的基准） */
  width: number;
  /** 帧的真实像素高 */
  height: number;
  /** 采集时间戳（ms），驱动「N 秒前」新鲜度提示 */
  capturedAt: number;
  /** 本帧附带的元素快照（后端 use_ui_tree=true 且成功时给出）；无则 null */
  snapshot?: DesktopSnapshot | null;
}

/** 单次点击注入结果（后端 desktop_click 返回） */
export interface DesktopClickResult {
  /** 点击后与点击前的像素差异百分比（0~100） */
  diffPercent: number;
  /**
   * 像素差异是否超过噪声底（sham 底 × 3）。
   * false 且点位落在空白处时，语义是「该点位无控件」，**不等于注入失败**。
   */
  changed: boolean;
  /** 注入实际命中的 HWND（用于确认打的是子窗口而非根窗口） */
  targetHwnd: number;
}

/**
 * 活跃虚拟桌面会话列表项（后端 `desktop_list_sessions` 返回）。
 *
 * 用途：面板打开时的「探活兜底」。因为前端 store **刻意不持久化** sessionKey
 * （虚拟桌面会话是进程级临时资源），页面刷新 / 用户晚于 Agent 点开面板时，
 * 前端根本不知道该看哪个会话，必须问一次后端。
 *
 * 除 sessionKey 外全部允许 null：后端在进程刚起、标题尚未就绪时可能拿不到标题，
 * 这属于正常态，前端不得因此报错。
 */
export interface DesktopSessionListItem {
  /** 会话键，等价于 desktop_launch 的 session_key */
  sessionKey: string;
  /** 目标进程 PID（关闭时后端按精确 PID 回收） */
  pid: number | null;
  /** 目标窗口标题，用于人工确认选中的是哪个程序 */
  windowTitle: string | null;
  /** 隐藏桌面名称，用于排查隔离是否真的生效 */
  desktopName: string | null;
}

/**
 * `desktop:session_started` 事件载荷（后端 desktop_launch 成功后 emit）。
 *
 * 字段全部允许 null：事件是「通知」而非「契约查询」，缺一个标题不该让监听器抛异常。
 */
export interface DesktopSessionStartedPayload {
  session_key?: string | null;
  sessionKey?: string | null;
  pid?: number | null;
  window_title?: string | null;
  windowTitle?: string | null;
  desktop_name?: string | null;
  desktopName?: string | null;
}

/** `desktop:session_closed` 事件载荷（后端 desktop_close 成功后 emit） */
export interface DesktopSessionClosedPayload {
  session_key?: string | null;
  sessionKey?: string | null;
}

/**
 * DesktopInspector 的宿主注入契约（与 `BrowserPanelApi` 同构）。
 *
 * 为什么需要它：面板可能在**独立窗口**或**主窗口浮窗**两种宿主下运行，
 * 后者是另一个 JS 上下文、独立 zustand 实例，若组件直接 `useStore(...)`
 * 会取到空值。故把所有「宿主相关」的状态与动作抽象到本接口。
 *
 * 2026-12-24 多 Tab 改造：主窗口浮窗已**移除**，本应用只剩独立窗口一个宿主。
 * 但接口形态保持不变 —— 组件继续「状态由外注入」，
 * 既不感知 zustand 实例，也不感知窗口形态，因此不需要 `embedded` 分支。
 *
 * 注意：业务 IPC（desktop_probe / desktop_screenshot / desktop_click）
 * 不在此接口内 —— 它们自带 sessionKey 参数，直接调用即可。
 */
export interface DesktopPanelApi {
  /**
   * 当前要观察的会话键（= store 的 `activeSessionKey`）；
   * null = 尚未选择会话/无活跃会话（面板显示空态）。
   */
  sessionKey: string | null;

  /** 轻量提示：独立窗口自渲染 toast 容器 */
  notify: (text: string, type?: "success" | "error" | "info" | "warning") => void;

  /**
   * 是否以「占满窗口」形态渲染（2026-12-24 布局改造新增）。
   *
   * true = 独立窗口（当前唯一产品形态）：根容器 `flex-1 min-h-0` 占满父容器，
   *        不画 `fixed` / 固定宽度 / 圆角 / 边框 / 阴影 —— 窗口边界由 OS 承担，
   *        再画一圈就是「框中框」，且固定宽度会导致内容挤在右上角、左侧大片空白。
   * 缺省 / false = 浮窗形态：保留 `fixed` + 固定宽度 + 圆角阴影。
   *
   * 为什么保留浮窗分支：产品里只用 `true`，但组件保持「两种形态都能用」
   * 可以让验证脚本在无宿主时仍可独立挂载，也为将来若恢复浮窗留好退路。
   * 与 `BrowserInspector` 的 `api.embedded` 语义完全一致。
   */
  embedded?: boolean;

  /**
   * 用户在面板内主动切换会话（置 pinned=true，之后新事件不再覆盖）。
   *
   * 语义即「不强制覆盖」开关：一旦用户手选过 tab，
   * Agent 再启动新程序时新会话只进 tab 列表、不抢画面。
   */
  onSelectSession?: (sessionKey: string | null) => void;

  /** 把当前会话移出工作台（= 关闭 tab，**不**关闭后端进程） */
  onCloseSession?: (sessionKey: string) => void;

  /**
   * 「想不想看像素」的全局偏好（**非会话级**）。
   *
   * 默认 false：后端 `include_image` 默认 false 时只返回文本元素树，
   * 这是最大一笔 token 与 CPU 节省（PrintWindow 单帧数百 ms + 数 MB base64）。
   * 由宿主统一持有，保证切 tab 后开关状态不跳变。
   */
  imageEnabled?: boolean;
  setImageEnabled?: (on: boolean) => void;

  /**
   * 切会话时的冻结帧缓存（键 = sessionKey）。
   *
   * 用途：切走时保存最后一帧、切回时立即渲染，避免用户面对空白干等一轮 2.5s 轮询。
   * 宿主提供（store 持有），因为组件实例在切 tab 时会被整个卸载、内部 state 随之销毁。
   */
  getFrozenFrame?: (sessionKey: string) => DesktopFrozenFrame | undefined;
  cacheFrozenFrame?: (sessionKey: string, frozen: DesktopFrozenFrame | null) => void;
}

/**
 * 单会话冻结快照：切走时缓存、切回时先渲染的「最后一帧」。
 *
 * 刻意**不含**输入框草稿、折叠态、元素搜索词等组件内部态 ——
 * 那些语义是「当前正在进行的操作」，跨会话恢复会造成
 * 「在 A 程序打的字被发到 B 进程」这类危险后果。
 */
export interface DesktopFrozenFrame {
  frame: DesktopFrame | null;
  snapshot: DesktopSnapshot | null;
  /** 该帧最后一次成功采集的时刻（ms），驱动「已定格 N 秒前」提示 */
  capturedAt: number | null;
}
