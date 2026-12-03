import type { BrowserPanelSnapshot, Session } from "../types";

/**
 * 浏览器调试面板的内容分页（与 BrowserInspector 内部一致）。
 * 抽到独立类型文件供受控组件与独立窗口 store 共用，避免循环依赖。
 */
export type BrowserContentTab = "view" | "elements" | "data" | "console" | "network" | "journal";

/**
 * BrowserInspector 的宿主注入契约（2026-12-03 独立窗口化改造）。
 *
 * 设计动机：
 * 面板原本直接 `useStore(...)` 读取主窗口 zustand。一旦要把它放进独立的
 * Tauri 窗口（另一个 JS 上下文、独立 zustand 实例），这些取值会取到**空值**。
 * 因此把「面板需要的状态与动作」抽象成这个接口，由两种宿主分别实现：
 *   · 主窗口浮窗：由 src/store.ts 的浏览器面板 slice 适配（见 App.tsx）
 *   · 独立窗口：由 src/browser-panel/store.ts 的 panelStore 适配
 *
 * 注意：业务 IPC（get_browser_debug_state 等）不在此接口内 ——
 * 它们本就自带 sessionId 参数，两种宿主直接调用即可，无需注入。
 */
export interface BrowserPanelApi {
  /** 只读状态 */
  tabSessions: string[];
  activeSessionId: string | null;
  allSessions: Session[];
  contentTab: BrowserContentTab;
  snapshotCache: Record<string, BrowserPanelSnapshot>;

  /** 变更动作 */
  setActive: (sessionId: string) => void;
  closeTab: (sessionId: string) => void;
  setContentTab: (tab: BrowserContentTab) => void;
  cacheSnapshot: (sessionId: string, patch: Partial<BrowserPanelSnapshot>) => void;
  /**
   * 轻量提示。主窗口转接 store.pushToast（全局 toast 队列），
   * 独立窗口使用面板内的本地 toast（独立窗口没有主窗口的 toast 容器）。
   */
  notify: (text: string, type?: "success" | "error" | "info" | "warning") => void;

  /**
   * 是否处于「嵌入独立窗口」模式。
   * true 时组件跳过浮窗几何 / 拖拽 / 缩放 / 最大化 / 关闭按钮，
   * 这些能力改由操作系统窗口 + WindowHeader 承担。
   */
  embedded?: boolean;

  /**
   * 唤醒令牌（2026-12-03 新增）。
   *
   * Agent 调用 browser_* 工具时由宿主自增。面板监听该值变化后
   * **先自检轮询健康度**：健康则完全不干预（保持常规轮询节奏），
   * 不健康才执行 forceRevive（丢弃卡死的在飞请求 + 立即重拉）。
   *
   * 设计成"值"而非"回调"的原因：面板可能运行在独立窗口（另一个 JS 上下文），
   * 主窗口无法直接调用其函数，只能通过状态传递信号。
   */
  wakeToken?: number;

  /**
   * 浮窗几何（仅 embedded=false 时有意义）。
   * 放在 api 内的原因：组件不得再直接依赖主窗口 store，
   * 否则在独立窗口上下文里会取到空值。
   */
  geometry?: { left: number; top: number; width: number; height: number } | null;
  setGeometry?: (geo: { left: number; top: number; width: number; height: number } | null) => void;

  /**
   * 关闭面板。浮窗模式下置 showBrowserInspector=false；
   * 独立窗口模式下由 WindowHeader 执行 window.close()，此函数可为空实现。
   */
  onClose?: () => void;

  /**
   * 打开独立窗口。仅浮窗模式提供；嵌入模式为 undefined（避免自己再开自己）。
   */
  onOpenDetached?: () => void;
}

/**
 * 跨窗口状态同步载荷。
 *
 * 只同步「白名单 / 激活会话 / 内容分页」——这三者是用户可见的视图状态。
 * **不同步** snapshotCache（含 base64 截图，体积大且各窗口按需自行拉取）
 * 与 allSessions（独立窗口启动时自行 listSessions 拉取）。
 */
export interface BrowserPanelSyncPayload {
  sessions: string[];
  active: string | null;
  contentTab: BrowserContentTab;
  /**
   * 唤醒令牌（2026-12-03 新增）。
   * 主窗口检测到 browser_* 工具活动时自增，独立窗口据此唤醒面板；
   * 面板收到后先自检健康度，健康则不干预。
   */
  wakeToken?: number;
  /**
   * 发送方标识，用于过滤「自己发出的广播被自己收到」的回环。
   * Tauri 的 emit 是全局广播，窗口会收到自己发的同一事件；
   * 虽因接收端只 setState 不 emit 而不构成死循环，但会产生一次多余渲染。
   */
  source?: "main" | "panel";
}
