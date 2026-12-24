import { create } from "zustand";
import { ipc } from "./ipc";
import { normalizeAttachments } from "./utils/image";
import { DRAFT_ID, isSessionNonTerminal, resolveActiveModel, samePath, sortMessages, type ApprovalReq, type ApprovalRule, type Attachment, type CollaboratorCreateInput, type CollaboratorUpdateInput, type CompactionReq, type CurrentBoard, type DataStatus, type GrowthItem, type ActiveStepState, type Message, type Project, type QueuedItem, type Session, type SessionCompaction, type SessionModelsUpdateInput, type Settings, type TempAlloc, type TempInfo, type ToolEvent, type ToolRetryGuidanceEvent, type ToolRetryStatus, type TruncationNotice, type LongTask, type SubagentsWaitHeartbeat, type TaskCheckpoint, type TaskSubItem, type FocusFloatingTarget, type PlanSummary, type IntentAlignmentEvent, type IntentInterventionRequest, type SidebarPendingItem } from "./types";


export interface EditingMessageTarget {
  messageId: string;
  sessionId: string;
  text: string;
  attachments: Attachment[];
}

export type ToastType = "success" | "error" | "warning" | "info";

export interface Toast {
  id: string;
  text: string;
  type: ToastType;
}

export function inferToastType(text: string): ToastType {
  const t = text.trim();
  if (t.startsWith("✅")) return "success";
  if (t.startsWith("❌")) return "error";
  if (t.startsWith("⚠️")) return "warning";
  if (t.startsWith("ℹ️")) return "info";

  // Error patterns (checked before success/warning to avoid ambiguous matches like "删除失败")
  if (
    /失败|错误|异常|未果|\berror\b|\bfailed\b|\bfaile(d)?\b|\bexception\b|\brejected\b|\bdenied\b|\btimeout\b|\binvalid\b/i.test(
      t
    )
  ) {
    return "error";
  }

  // Warning patterns
  if (
    /警告|\bwarning\b|未通过|自愈|自省|受阻|超限|请[输选填]|未[选设]|不能|不可|已关联/i.test(
      t
    )
  ) {
    return "warning";
  }

  // Success patterns
  if (
    /成功|通过|已保存|已采纳|已启用|已停用|已删除|已终止|已重启|已创建|已复制|已恢复|已开启|已切换|已提交|已更新|已就绪|已确认|\bsuccess\b/i.test(
      t
    )
  ) {
    return "success";
  }

  if (/\b\w+Error\b|\b\w+Exception\b/i.test(t)) {
    return "error";
  }

  return "info";
}


/** 记住上次查看的会话 id：页面重载（如开发热更新）后回到原位，而不是跳到列表第一个 */
const LAST_SESSION_KEY = "harness_mini.lastSessionId";
const SESSION_DRAFTS_KEY = "harness_mini.sessionDrafts";
const SUBAGENT_WIDTH_KEY = "harness_mini.subagentPanelWidth";
export const MAIN_PANEL_MIN_WIDTH = 460;
export const SUBAGENT_MIN_PANEL_WIDTH = 380;
export const SUBAGENT_DEFAULT_PANEL_WIDTH = 480;
export const INITIAL_MESSAGES_LIMIT = 100;
export const LOAD_MORE_LIMIT = 100;
let latestSelectSessionToken = 0;

function loadSessionDrafts(): Record<string, string> {
  try {
    const raw = localStorage.getItem(SESSION_DRAFTS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

let saveDraftsTimer: any = null;
function persistSessionDrafts(drafts: Record<string, string>) {
  if (saveDraftsTimer) clearTimeout(saveDraftsTimer);
  saveDraftsTimer = setTimeout(() => {
    try {
      const cleaned: Record<string, string> = {};
      for (const [k, v] of Object.entries(drafts)) {
        if (v && v.trim().length > 0) {
          cleaned[k] = v;
        }
      }
      localStorage.setItem(SESSION_DRAFTS_KEY, JSON.stringify(cleaned));
    } catch {}
  }, 300);
}

function persistSessionDraftsImmediate(drafts: Record<string, string>) {
  if (saveDraftsTimer) clearTimeout(saveDraftsTimer);
  try {
    const cleaned: Record<string, string> = {};
    for (const [k, v] of Object.entries(drafts)) {
      if (v && v.trim().length > 0) {
        cleaned[k] = v;
      }
    }
    localStorage.setItem(SESSION_DRAFTS_KEY, JSON.stringify(cleaned));
  } catch {}
}

// ============================================================================
// 浏览器调试面板持久化（2026-12-03 多会话 tab 改造）
// ============================================================================
const BROWSER_PANEL_KEY = "harness_browser_inspector_v1";

export type BrowserContentTab = "view" | "elements" | "data" | "console" | "network" | "journal";

interface BrowserPanelPersisted {
  /** 显式白名单：用户手动点过「浏览器调试」的会话 id 列表（顺序即 tab 顺序） */
  sessions: string[];
  /** 当前激活的会话 id */
  active: string | null;
  /** 浮窗是否打开 */
  open: boolean;
  /** 内容分页 tab */
  contentTab: BrowserContentTab;
  /** 浮窗几何（拖动/resize 后的位置与尺寸） */
  geometry: { left: number; top: number; width: number; height: number } | null;
}

const BROWSER_PANEL_DEFAULT: BrowserPanelPersisted = {
  sessions: [],
  active: null,
  open: false,
  contentTab: "view",
  geometry: null,
};

function loadBrowserPanel(): BrowserPanelPersisted {
  try {
    const raw = localStorage.getItem(BROWSER_PANEL_KEY);
    if (!raw) return { ...BROWSER_PANEL_DEFAULT };
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return { ...BROWSER_PANEL_DEFAULT };
    const sessions: string[] = Array.isArray(parsed.sessions)
      ? Array.from(new Set<string>(parsed.sessions.filter((x: any) => typeof x === "string" && x.length > 0)))
      : [];
    const contentTab: BrowserContentTab =
      typeof parsed.contentTab === "string" &&
      ["view", "elements", "data", "console", "network", "journal"].includes(parsed.contentTab)
        ? parsed.contentTab
        : "view";
    const geometry =
      parsed.geometry &&
      typeof parsed.geometry.left === "number" &&
      typeof parsed.geometry.top === "number" &&
      typeof parsed.geometry.width === "number" &&
      typeof parsed.geometry.height === "number"
        ? {
            left: parsed.geometry.left,
            top: parsed.geometry.top,
            width: parsed.geometry.width,
            height: parsed.geometry.height,
          }
        : null;
    return {
      sessions,
      active: typeof parsed.active === "string" && sessions.includes(parsed.active) ? parsed.active : null,
      open: parsed.open === true,
      contentTab,
      geometry,
    };
  } catch {
    return { ...BROWSER_PANEL_DEFAULT };
  }
}

let saveBrowserPanelTimer: any = null;
function persistBrowserPanel(payload: BrowserPanelPersisted) {
  if (saveBrowserPanelTimer) clearTimeout(saveBrowserPanelTimer);
  saveBrowserPanelTimer = setTimeout(() => {
    writeBrowserPanelNow(payload);
  }, 300);
  // 【2026-12-03 独立窗口化】把主窗口的视图状态广播给可能存在的独立调试窗口。
  // 放在这里而不是各个 action 里的原因：所有面板状态变更最终都会汇聚到本函数，
  // 一处广播即可覆盖全部入口，避免遗漏。
  // emit 失败（非 Tauri 环境 / 无独立窗口）静默忽略，不影响主窗口功能。
  void broadcastBrowserPanel(payload);
}

/**
 * 向独立窗口广播面板视图状态。
 * 动态 import 是为了避免把 Tauri event API 拉进 store 的静态依赖链
 * （store 在纯浏览器调试环境下也会被加载）。
 */
async function broadcastBrowserPanel(payload: BrowserPanelPersisted, wakeToken?: number) {
  try {
    const { emit } = await import("@tauri-apps/api/event");
    await emit("browser_panel:sync", {
      sessions: payload.sessions,
      active: payload.active,
      contentTab: payload.contentTab,
      // 唤醒令牌：独立窗口据此感知 browser_* 活动并自检健康度。
      // 未显式传入时按 0 处理（独立窗口不会因此误唤醒）。
      wakeToken: wakeToken ?? 0,
      source: "main",
    });
  } catch {
    /* 非 Tauri 环境或没有独立窗口时忽略 */
  }
}

/**
 * 立即落盘 + 立即广播（不走 300ms debounce）。
 *
 * 使用场景（2026-12-03）：打开独立窗口前必须同步完成，因为
 *   ① 新窗口一加载就从 localStorage 读初值，debounce 内的写入它还看不到；
 *   ② 事件只发给「已存在」的 webview，窗口刚建好时可能还没挂上监听。
 * 因此这里同步写盘，并在窗口创建完成后再调用一次 broadcastBrowserPanel 补发。
 */
function flushBrowserPanelNow(payload: BrowserPanelPersisted) {
  writeBrowserPanelNow(payload);
  void broadcastBrowserPanel(payload);
}

function writeBrowserPanelNow(payload: BrowserPanelPersisted) {
  if (saveBrowserPanelTimer) {
    clearTimeout(saveBrowserPanelTimer);
    saveBrowserPanelTimer = null;
  }
  try {
    localStorage.setItem(BROWSER_PANEL_KEY, JSON.stringify(payload));
  } catch {}
}

/** 模块加载时读取一次持久化面板状态（作为 store 初值） */
const startedBrowserPanel: BrowserPanelPersisted = loadBrowserPanel();

/** 唤醒节流定时器表（按会话隔离，避免互相合并） */
const wakeThrottleRef: Record<string, number> = {};

/** 从当前 store 快照中抽取可持久化的面板状态片段 */
function readBrowserPanelState(st: {
  browserInspectorSessions: string[];
  browserInspectorActive: string | null;
  showBrowserInspector: boolean;
  browserInspectorContentTab: BrowserContentTab;
  browserInspectorGeometry: { left: number; top: number; width: number; height: number } | null;
}): BrowserPanelPersisted {
  return {
    sessions: st.browserInspectorSessions,
    active: st.browserInspectorActive,
    open: st.showBrowserInspector,
    contentTab: st.browserInspectorContentTab,
    geometry: st.browserInspectorGeometry,
  };
}

interface Store {
  ready: boolean;
  settings: Settings;
  projects: Project[];
  sessions: Session[];
  currentId: string | null; // 会话 id 或 DRAFT_ID
  /** 各会话的未发送输入草稿，按会话 id 或 DRAFT_ID 隔离 */
  sessionDrafts: Record<string, string>;
  setSessionDraft: (id: string, text: string) => void;
  draft: {
    projectId: string | null;
    workspacePath: string | null;
    temp?: TempAlloc | null;
    /** 访问模式（会话级）：新建草稿时继承“上一条对话”，首次发送时随会话落库 */
    accessMode: "confirm" | "full_access";
    /** 会话专属上下文上限（草稿阶段设置，落库时随会话持久化） */
    contextTokenLimit?: number | null;
    /** 草稿专属主对话模型 */
    providerId?: string | null;
    modelId?: string | null;
    /** 草稿专属生图模型配置 */
    imageProviderId?: string | null;
    imageModelId?: string | null;
    /** 草稿专属视觉感知模型配置 */
    visionProviderId?: string | null;
    visionModelId?: string | null;
    /** 草稿专属决策模型配置 */
    decisionProviderId?: string | null;
    decisionModelId?: string | null;
    /** 草稿专属思考程度 */
    reasoningEffort?: string | null;
  } | null;
  setDraftModel: (providerId: string | null, modelId: string | null) => void;
  setDraftContextTokenLimit: (limit: number | null) => void;
  setDraftReasoningEffort: (effort: string | null) => void;
  setDraftCapabilityModels: (input: {
    imageProviderId?: string | null;
    imageModelId?: string | null;
    visionProviderId?: string | null;
    visionModelId?: string | null;
    decisionProviderId?: string | null;
    decisionModelId?: string | null;
  }) => void;
  /** 临时空间运行时状态（临时目录是否存在 / 是否有变更 / 合并状态），按会话 id 缓存 */
  tempInfo: Record<string, TempInfo>;
  currentProjectId: string | null; // 当前进入的项目（项目视图下发送空对话时落库到该项目）
  messages: Record<string, Message[]>;
  messagesLoaded: Record<string, boolean>;
  hasMore: Record<string, boolean>;
  dirtySessions: Record<string, boolean>;
  markSessionDirty: (id: string) => void;
  queues: Record<string, QueuedItem[]>;
  runStatus: Record<string, "idle" | "running">;
  activeStepMap: Record<string, ActiveStepState | null>;
  lastRunOutcome: Record<string, string>;
  approvals: Record<string, ApprovalReq>;
  intentAlignments: Record<string, IntentAlignmentEvent>;
  pendingIntentIntervention: IntentInterventionRequest | null;
  pendingCompactions: Record<string, CompactionReq>;
  /** 统一审批侧栏待办缓存（按归属根会话 ID 索引，服务端 list_sidebar_pending 为权威源） */
  sidebarPending: Record<string, SidebarPendingItem[]>;
  sessionCompactions: Record<string, SessionCompaction[]>;
  /** 上下文硬截断提醒列表（不阻塞对话，用户可手动逐条关闭或批量关闭） */
  truncationNotices: TruncationNotice[];
  toolOutputs: Record<string, string>;
  toasts: Toast[];
  readOnly: boolean;
  showSettings: boolean;
  showArchive: boolean;
  /** Token 消耗统计看板弹窗 */
  showTokenStatsModal: boolean;
  tokenStatsFromSettings: boolean;
  /** 工具调用日志与异常审计弹窗 */
  showLogViewerModal: boolean;
  logViewerFromSettings: boolean;
  logViewerFilter: Partial<import("./types").ToolLogFilter> | null;
  /** 成长档案看板弹窗 */
  showGrowthModal: boolean;
  growthModalProjectId: string | null;
  /** 经验反思提炼状态（按会话 id 记录） */
  growthStatus: Record<string, { status: "idle" | "analyzing" | "proposed"; message: string }>;
  /** 各会话产生的成长提案卡片，按会话 id 缓存 */
  activeProposals: Record<string, GrowthItem[]>;
  /** 所有的成长经验列表 */
  growths: GrowthItem[];
  growthsLoading: boolean;
  /** 临时空间变更列表弹窗（仅临时空间对话可用） */
  showChanges: boolean;
  /** 临时空间清空进行中：对话区显示「删除中」遮罩，期间屏蔽交互 */
  tempClearing: boolean;
  /** 项目设置弹窗当前打开的项目 id；null = 关闭 */
  projectSettingsId: string | null;
  /** 会话设置弹窗当前打开的会话 id；null = 关闭 */
  sessionSettingsId: string | null;
  /** 各对话的审批规则（会话级：仅对所属对话生效），按会话 id 缓存 */
  sessionRules: Record<string, ApprovalRule[]>;
  /** 会话方案计划清单，按会话 id 缓存 */
  sessionPlans: Record<string, PlanSummary[]>;
  /** 会话单一权威看板（方案或最新待办清单），按会话 id 缓存 */
  currentBoards: Record<string, CurrentBoard | null>;
  /** 程序数据目录状态；pending=true 时启动拦截对话框等待用户选择 */
  dataStatus: DataStatus | null;
  /** 项目协作者列表，按父会话 ID 缓存 */
  collaborators: Record<string, Session[]>;
  /** 当前选中的常驻协作者 ID */
  activeCollaboratorId: string | null;
  /** 是否打开「创建协作者」弹窗 */
  showCreateCollaboratorModal: boolean;
  /** 临时子进程列表，按父会话 ID 缓存 */
  subprocesses: Record<string, Session[]>;
  /** 当前在分屏中打开查看的临时子进程 ID（null = 未打开） */
  activeSubprocessId: string | null;
  /** 子 Agent 进程列表，按父会话 ID 缓存（保持向下兼容） */
  subagents: Record<string, Session[]>;
  /** 当前在分屏中打开查看的子 Agent ID（null = 未打开） */
  activeSubagentId: string | null;
  /** 协作者/子 Agent 对话窗体宽度（px），支持拖动并持久化记忆 */
  subagentPanelWidth: number;
  /** 是否打开「创建子Agent」弹窗 */
  showCreateSubagentModal: boolean;
  view: "list" | "project";
  lightboxImage: { src: string; alt?: string; title?: string } | null;
  lightboxDiagram: { svgHtml: string; title?: string; code?: string } | null;
  setLightboxDiagram: (d: { svgHtml: string; title?: string; code?: string } | null) => void;
  setLightboxImage: (img: { src: string; alt?: string; title?: string } | null) => void;
  /** 外部（如对话卡片）请求聚焦右侧浮窗的特定任务或方案标识 */
  focusFloatingTaskId: string | FocusFloatingTarget | null;
  setFocusFloatingTaskId: (target: string | FocusFloatingTarget | null) => void;
  /** 网页调试检查器浮窗显隐（多会话 tab 模型，2026-12-03 改造） */
  showBrowserInspector: boolean;
  setShowBrowserInspector: (open: boolean) => void;
  /**
   * 面板内会话 tab 白名单（顺序即 tab 顺序）。
   * ⚠️ 唯一写入路径是 openBrowserInspectorFor —— 即用户主动点击「浏览器调试」。
   * Agent 在任意会话调用 browser_* 都不会让会话自动出现在这里。
   */
  browserInspectorSessions: string[];
  /** 当前激活的会话 id：只有它会跑 2.5s 轮询刷新截图与状态 */
  browserInspectorActive: string | null;
  /** 面板内内容分页 tab */
  browserInspectorContentTab: BrowserContentTab;
  /** 非激活会话的冻结快照（不持久化） */
  browserSnapshotCache: Record<string, import("./types").BrowserPanelSnapshot>;
  /** 未加入白名单的会话发生浏览器活动的时间戳（TopBar 红点提示，不自动加 tab） */
  browserActivityHint: Record<string, number>;
  /**
   * 面板轮询唤醒令牌（2026-12-03 新增）。
   *
   * 语义：Agent 调用 browser_* 工具时自增，面板监听该值变化后
   * **先检查自身轮询健康度，只有不健康时才 forceRevive**。
   * 健康时不做任何干预 —— 保持常规 2.5s 轮询节奏不被工具事件打乱。
   *
   * 为什么用令牌而不直接调函数：面板可能运行在独立窗口（另一个 JS 上下文），
   * 主窗口 store 无法直接调用它的函数，只能通过状态 + 事件传递信号。
   */
  browserPanelWakeToken: Record<string, number>;
  /** 记录一次「浏览器工具活动」唤醒信号（内部 400ms 节流合并） */
  wakeBrowserPanel: (sessionId: string) => void;
  /** 浮窗几何（拖动/resize 结果，持久化） */
  browserInspectorGeometry: { left: number; top: number; width: number; height: number } | null;
  setBrowserInspectorGeometry: (geo: { left: number; top: number; width: number; height: number } | null) => void;
  /** 【唯一入口】在指定会话打开浏览器调试面板：写入白名单 + 设为激活 + 打开浮窗 */
  openBrowserInspectorFor: (sessionId: string, contentTab?: BrowserContentTab) => void;
  /**
   * 【主入口】在指定会话打开浏览器调试**独立窗口**（2026-12-03 需求纠偏）。
   *
   * 为什么不复用 openBrowserInspectorFor：
   * 独立窗口有额外步骤 —— 必须先确保状态落盘（新窗口从 localStorage 读初值），
   * 再 await 窗口创建，最后补发同步事件（窗口加载完成可能晚于 emit，会漏收）。
   * 这套时序无法塞进同步 action，故单列一个 action。
   */
  openBrowserDetachedFor: (sessionId: string, contentTab?: BrowserContentTab) => Promise<void>;
  /** 关闭某个会话 tab（仅移出面板，不关闭浏览器进程） */
  closeBrowserInspectorSession: (sessionId: string) => void;
  /** 切换激活的会话 tab */
  setBrowserInspectorActive: (sessionId: string) => void;
  /** 纯内容分页切换（不影响白名单与浮窗显隐） */
  setBrowserInspectorContentTab: (tab: BrowserContentTab) => void;
  /** 写入/更新某会话的冻结快照 */
  cacheBrowserSnapshot: (
    sessionId: string,
    patch: Partial<import("./types").BrowserPanelSnapshot>,
  ) => void;
  /** 标记某会话发生了后台浏览器活动（仅在未加入白名单时置红点） */
  markBrowserActivity: (sessionId: string) => void;
  clearBrowserActivity: (sessionId: string) => void;
  /** 与当前会话列表求交集，剔除已删除会话的 tab（启动/会话变动时调用） */
  reconcileBrowserInspectorSessions: (validIds: string[]) => void;
  /**
   * @deprecated 兼容别名：等价于 openBrowserInspectorFor + setBrowserInspectorContentTab。
   * 新代码请改用 openBrowserInspectorFor。
   */
  setBrowserInspectorTab: (tab: BrowserContentTab) => void;

  /* ---------------- 虚拟桌面调试面板（2026-12-16 骨架阶段） ----------------
   * 与浏览器面板同构的最小 slice：只有「显隐 + 当前观察会话」两项。
   * 刻意不做多 tab 白名单 —— 虚拟桌面会话由 Agent 侧 desktop_launch 产生，
   * 数量少且生命周期与进程绑定，多 tab 模型暂无需求，等后端联调后再评估。
   */
  /** 虚拟桌面调试浮窗显隐 */
  showDesktopInspector: boolean;
  setShowDesktopInspector: (open: boolean) => void;
  /** 面板当前观察的虚拟桌面会话键；null = 尚未选择（面板显示空态） */
  desktopInspectorSession: string | null;
  /**
   * 推荐写入口：`pin` 表示「这是用户手动选的会话」。
   * 事件与探活兜底一律用 pin=false，用户主动切换必须 pin=true。
   */
  setDesktopInspectorSession: (sessionKey: string | null, pin?: boolean) => void;
  /**
   * 用户是否已手动指定过要观察的会话（「不强制覆盖」开关）。
   * true = 用户自己选的，Agent 再启动新程序时**不得**把画面切走。
   */
  desktopInspectorSessionPinned: boolean;
  /** 收到 desktop:session_started：仅在未 pin 时自动接管面板 */
  onDesktopSessionStarted: (p: { sessionKey: string | null }) => void;
  /** 收到 desktop:session_closed：关的正是当前会话则清空并解除 pin */
  onDesktopSessionClosed: (sessionKey: string | null) => void;

  bootstrap: () => Promise<void>;
  /** 拉取全局运行中的会话，恢复各会话的“运行中”状态显示（启动/界面刷新后调用） */
  refreshRunStatus: () => Promise<void>;
  /** 同步会话的实时快照（流式文字、思考流、活跃工具事件、待审批），支持刷新重连无缝恢复 */
  syncSessionActiveState: (sessionId: string) => Promise<void>;
  /** 请求停止会话当前运行：乐观置为空闲，后端会补发 run:status 事件兜底 */
  stopRun: (sessionId: string) => void;
  /** 重试当前会话最后一步 */
  retryTurn: (sessionId: string) => Promise<void>;
  /** 继续推进当前会话任务 */
  continueTurn: (sessionId: string) => Promise<void>;
  /** 收到流式回滚重置事件 */
  onMessageReset: (p: { sessionId: string; messageId: string }) => void;
  /** 收到网络重试通知事件 */
  onRunRetry: (p: { sessionId: string; messageId: string; attempt: number; maxRetries: number; reason: string }) => void;
  /** 手动关闭指定正在运行的控制台进程 */
  killCommand: (eventId: string) => Promise<void>;
  refreshSessions: () => Promise<void>;
  refreshProjects: () => Promise<void>;
  toggleProjectPinned: (id: string) => Promise<void>;
  setView: (v: "list" | "project") => void;
  enterProject: (projectId: string) => void;
  newDraft: (projectId?: string | null, inherit?: boolean) => void;
  /** 临时空间对话：向项目要一个临时空间计划（仅地址不建目录），以草稿形式打开 */
  newTempDraft: (projectId: string) => Promise<void>;
  setDraftWorkspace: (p: string | null, projectId?: string | null) => void;
  /** 顶栏切换未保存对话的访问模式（仅改草稿，首次发送时落库） */
  setDraftAccessMode: (mode: "confirm" | "full_access") => void;
  selectSession: (id: string, readOnly?: boolean) => Promise<void>;
  forkSession: (
    sessionId: string,
    messageId: string,
    customTitle?: string,
    includeTarget?: boolean,
  ) => Promise<Session | null>;
  forkAndEditUserMessage: (
    sessionId: string,
    message: Message,
  ) => Promise<Session | null>;
  loadEarlier: (id: string) => Promise<void>;
  reloadMessages: (id: string) => Promise<void>;
  setCurrent: (id: string | null) => void;
  setShowSettings: (v: boolean) => void;
  setShowArchive: (v: boolean) => void;
  setShowTokenStatsModal: (v: boolean, fromSettings?: boolean) => void;
  openLogViewer: (options?: { fromSettings?: boolean; filter?: Partial<import("./types").ToolLogFilter> }) => void;
  closeLogViewer: () => void;
  setShowGrowthModal: (v: boolean, projectId?: string | null) => void;
  loadGrowths: (projectId?: string | null, status?: string | null) => Promise<void>;
  acceptGrowth: (id: string) => Promise<void>;
  rejectGrowth: (id: string) => Promise<void>;
  toggleGrowth: (id: string, enabled: boolean) => Promise<void>;
  updateGrowthRule: (id: string, title: string, ruleContent: string, category: string) => Promise<void>;
  deleteGrowth: (id: string) => Promise<void>;
  triggerManualGrowth: (sessionId: string, userInstruction?: string) => Promise<void>;
  setShowChanges: (v: boolean) => void;
  setTempClearing: (v: boolean) => void;
  setProjectSettings: (id: string | null) => void;
  /** 打开/关闭会话设置弹窗（打开时顺带拉取该对话的审批规则） */
  setSessionSettings: (id: string | null) => void;
  refreshSessionRules: (id: string) => Promise<void>;
  onSessionRules: (p: { sessionId: string; rules: ApprovalRule[] }) => void;
  setSettingsLocal: (s: Settings) => void;
  onSettingsChanged: (s: Settings) => void;
  pushToast: (text: string, type?: ToastType) => void;
  dismissToast: (id: string) => void;

  // 事件处理
  onMessageDelta: (p: any) => void;
  onMessageReasoningDelta: (p: any) => void;
  onStepStarted: (p: any) => void;
  onToolPreparing: (p: any) => void;
  onToolPreparingDelta: (p: any) => void;
  onMessageFinal: (m: Message) => void;
  onMessageUpdate: (m: Message) => void;
  onToolUpdate: (p: any) => void;
  onToolOutput: (p: any) => void;
  onApprovalRequest: (r: ApprovalReq) => void;
  approvalDone: (eventId: string) => void;
  onCompactionRequest: (r: CompactionReq) => void;
  compactionDone: (eventId: string) => void;
  onCompactionTimeout: (eventId: string) => void;
  /** 拉取并全量替换某归属会话的侧栏待办（权威源） */
  loadSidebarPending: (ownerSessionId: string) => Promise<void>;
  /** 未读变更（后端 unread:changed 事件）：同步侧栏蓝点/黄点 */
  onUnreadChanged: (p: { sessionId?: string | null; unreadKind?: "completed" | "aborted" | null; anyUnread?: boolean }) => void;
  /** 上报当前前台会话（窗口失焦传 null），使正在查看的会话不被点亮未读 */
  setActiveSession: (sessionId: string | null) => Promise<void>;
  /** 标记会话已读（清除后端点） */
  markSessionRead: (sessionId: string) => Promise<void>;
  /** 暂停压缩倒计时（打开详情弹窗时调用），转手动模式：后端不再自动应用 */
  pauseCompaction: (eventId: string) => Promise<void>;
  /** 确认 settled（已自动应用/自动通过）条目，从侧栏移除 */
  acknowledgeSettled: (eventId: string) => Promise<void>;
  onCompactionApplied: (c: SessionCompaction) => void;
  onSessionCompacted: (sessionId?: string) => Promise<void>;
  refreshSessionCompactions: (sessionId: string) => Promise<void>;
  onTruncationNotice: (notice: TruncationNotice) => void;
  dismissTruncationNotice: (id: string) => void;
  clearSessionTruncationNotices: (sessionId: string) => void;
  onRunStatus: (p: any) => void;
  onQueueUpdate: (p: any) => void;
  onSessionUpdate: (s: Session) => void;
  onSessionsChanged: (p?: { deleted?: string; archived?: string; unarchived?: string; created?: string }) => Promise<void>;
  onTempUpdate: (p: { sessionId: string; info: TempInfo }) => void;
  planRefreshTick: number;
  triggerPlansRefresh: () => void;
  loadPlans: (sessionId?: string) => Promise<void>;
  onSessionPlans: (p: { sessionId: string; activePlanId?: string | null }) => void;
  loadCurrentBoard: (sessionId?: string) => Promise<void>;
  onBoardUpdated: (p: { sessionId: string; board: CurrentBoard | null }) => void;
  onProjectsChanged: () => Promise<void>;
  onGrowthProposed: (item: GrowthItem) => void;
  onGrowthStatus: (p: { sessionId: string; status: "idle" | "analyzing" | "proposed"; message?: string; growthId?: string }) => void;
  onGrowthUpdated: (item: GrowthItem) => void;
  onGrowthDeleted: (id: string) => void;
  sopStatus: Record<string, { status: "checking" | "passed" | "failed" | "error"; command: string; output?: string }>;
  onSopStatus: (p: { sessionId: string; status: "checking" | "passed" | "failed" | "error"; command: string; output?: string }) => void;
  onIntentAlignment: (ev: IntentAlignmentEvent) => void;
  onIntentInterventionRequired: (req: IntentInterventionRequest) => void;
  respondIntentIntervention: (action: "adopt" | "adopt_plan_1" | "adopt_plan_2" | "hint" | "skip", hint?: string, interventionId?: string) => Promise<void>;
  clearIntentAlignment: (sessionId: string) => void;
  toolRetryStatus: Record<string, ToolRetryStatus>;
  dismissToolRetry: (sessionId: string) => void;
  onToolRetryGuidance: (p: ToolRetryGuidanceEvent) => void;
  loadSubagents: (parentSessionId: string) => Promise<void>;
  loadCollaborators: (parentSessionId: string) => Promise<void>;
  loadSubprocesses: (parentSessionId: string) => Promise<void>;
  /** 一次性拉取全部衍生子会话并按类型分桶（替代上述三路重复查询） */
  loadChildSessions: (parentSessionId: string) => Promise<void>;
  setActiveSubprocessId: (id: string | null) => void;
  setActiveCollaboratorId: (id: string | null) => void;
  setShowCreateCollaboratorModal: (open: boolean) => void;
  showEditCollaboratorModal: boolean;
  setShowEditCollaboratorModal: (open: boolean) => void;
  editingCollaboratorId: string | null;
  setEditingCollaboratorId: (id: string | null) => void;
  /** 当前正在编辑重发的消息目标 */
  editingMessage: EditingMessageTarget | null;
  setEditingMessage: (target: EditingMessageTarget | null) => void;
  turnRevertAndEdit: (messageId: string, force?: boolean) => Promise<void>;
  turnReapply: (messageId: string, force?: boolean) => Promise<void>;
  revertToMessage: (messageId: string, force?: boolean) => Promise<void>;
  reapplyFromMessage: (messageId: string, force?: boolean) => Promise<void>;
  /** 物理删除会话中所有已撤回内容（不可恢复） */
  purgeWithdrawn: (sessionId: string) => Promise<void>;
  /** 能力模型分配矩阵弹窗 */
  showModelMatrixModal: boolean;
  modelMatrixSessionId: string | null;
  openModelMatrixModal: (sessionId?: string | null) => void;
  closeModelMatrixModal: () => void;
  setSessionModels: (input: SessionModelsUpdateInput) => Promise<boolean>;
  createCollaborator: (input: CollaboratorCreateInput) => Promise<Session | null>;
  updateCollaborator: (input: CollaboratorUpdateInput) => Promise<Session | null>;
  deleteCollaborator: (collaboratorId: string) => Promise<void>;
  setCollaboratorAutoReport: (collaboratorId: string, autoReport: boolean) => Promise<void>;
  reportCollaboratorIncrement: (collaboratorId: string) => Promise<void>;
  onCollaboratorsChanged: (p: any) => Promise<void>;
  onCollaboratorUpdate: (p: any) => void;
  onCollaboratorCreated: (collab: Session) => void;
  onCollaboratorReported: (p: any) => void;
  setActiveSubagentId: (id: string | null) => void;
  setSubagentPanelWidth: (width: number) => void;
  setShowCreateSubagentModal: (open: boolean) => void;
  createSubagent: (input: { parentSessionId: string; role: string; taskPrompt: string; title?: string; subpath?: string | null; workspacePath?: string | null }) => Promise<Session | null>;
  stopSubagent: (subagentId: string) => Promise<void>;
  restartSubagent: (subagentId: string) => Promise<void>;
  restartAllSubagents: (parentSessionId: string) => Promise<void>;
  deleteSubagent: (subagentId: string) => Promise<void>;
  reportSubagentToParent: (subagentId: string) => Promise<void>;
  onSubagentsChanged: (p: any) => Promise<void>;
  onSubagentCreated: (subagent: Session) => void;
  onSubagentUpdate: (payload: any) => void;
  onSubprocessUpdate: (payload: any) => void;

  /** 长任务（按会话 id 索引） */
  activeTasks: Record<string, LongTask | null>;
  /** 任务检查点（按 taskId 索引） */
  taskCheckpoints: Record<string, TaskCheckpoint[]>;
  /** 是否打开长任务详情弹窗 */

  startLongTask: (sessionId: string, goal: string, maxBudgetTokens?: number | null) => Promise<LongTask | null>;
  pauseLongTask: (taskId: string) => Promise<void>;
  resumeLongTask: (taskId: string) => Promise<LongTask | null>;
  cancelLongTask: (taskId: string) => Promise<void>;
  completeLongTask: (taskId: string, summary?: string | null, evidence?: string | null) => Promise<LongTask | null>;
  fetchActiveTask: (sessionId: string) => Promise<LongTask | null>;
  fetchTaskCheckpoints: (taskId: string) => Promise<TaskCheckpoint[]>;
  rollbackToCheckpoint: (checkpointId: string) => Promise<LongTask | null>;
  updateTaskSubtasks: (taskId: string, subtasks: TaskSubItem[]) => Promise<LongTask | null>;
  subagentsWaitHeartbeat: Record<string, SubagentsWaitHeartbeat | null>;
  onWaitHeartbeat: (ev: SubagentsWaitHeartbeat) => void;
  onTaskUpdate: (task: LongTask) => void;
  onTaskCheckpoint: (checkpoint: TaskCheckpoint) => void;

  onError: (p: any) => void;
}

function upsertMessage(list: Message[], m: Message): Message[] {
  const idx = list.findIndex((x) => x.id === m.id);
  let next: Message[];
  if (idx >= 0) {
    next = list.slice();
    next[idx] = { ...next[idx], ...m, toolEvents: m.toolEvents && m.toolEvents.length ? m.toolEvents : next[idx].toolEvents };
  } else {
    next = [...list, m];
  }
  return sortMessages(next);
}

export interface UpsertToolEventContext {
  isRunning?: boolean;
  messagesLoaded?: boolean;
  activeStep?: ActiveStepState | null;
  messageSeq?: number;
}

export function upsertToolEvent(
  list: Message[],
  ev: ToolEvent,
  sessionId: string,
  ctx?: UpsertToolEventContext
): Message[] {
  const idx = list.findIndex((m) => m.id === ev.messageId);
  if (idx < 0) {
    const activeStep = ctx?.activeStep;
    const matchesActiveStep = Boolean(activeStep && activeStep.messageId === ev.messageId);
    const msgSeq =
      typeof ctx?.messageSeq === "number"
        ? ctx.messageSeq
        : matchesActiveStep && typeof activeStep?.seq === "number"
        ? activeStep.seq
        : undefined;

    // 1. 分页窗口外历史消息保护：若已知宿主消息 seq 小于当前已加载窗口首条消息 seq，
    //    说明事件属于更早未加载轮次，绝不在时间线尾部伪造占位消息。
    if (msgSeq !== undefined && list.length > 0 && msgSeq < list[0].seq) {
      return list;
    }

    // 2. 非活跃/未加载会话保护：仅当会话正在运行且匹配当前活跃步骤或正在运行/审批的工具时才允许占位
    const isActiveStreaming =
      matchesActiveStep ||
      (Boolean(ctx?.isRunning) && (ev.status === "running" || ev.status === "pending_approval"));
    if (!isActiveStreaming) {
      return list;
    }
    if (ctx?.messagesLoaded === false && !matchesActiveStep) {
      return list;
    }

    // 模型首次回复即工具调用（无思考/正文增量）时，tool:update 先于消息到达，
    // 以 messageId 创建占位 assistant 消息承载工具卡片，并优先复用后端真实 seq 与 runId
    const msg: Message = {
      id: ev.messageId,
      sessionId,
      runId: matchesActiveStep ? activeStep?.runId : undefined,
      seq: msgSeq ?? Number.MAX_SAFE_INTEGER,
      role: "assistant",
      content: "",
      reasoning: null,
      queued: false,
      createdAt: ev.createdAt ?? new Date().toISOString(),
      toolEvents: [ev],
    };
    return sortMessages([...list, msg]);
  }
  const next = list.slice();
  const msg = { ...next[idx] };
  const evIdx = msg.toolEvents.findIndex((e) => e.id === ev.id);
  const events = msg.toolEvents.slice();
  if (evIdx >= 0) events[evIdx] = { ...events[evIdx], ...ev };
  else events.push(ev);
  msg.toolEvents = events;
  next[idx] = msg;
  return next;
}

function mergeToolEvents(localEvs: ToolEvent[] = [], fetchedEvs: ToolEvent[] = []): ToolEvent[] {
  if (!localEvs || localEvs.length === 0) return fetchedEvs || [];
  if (!fetchedEvs || fetchedEvs.length === 0) return localEvs;

  const localMap = new Map(localEvs.map((e) => [e.id, e]));
  const merged: ToolEvent[] = [];

  for (const f of fetchedEvs) {
    const l = localMap.get(f.id);
    if (!l) {
      merged.push(f);
    } else {
      localMap.delete(f.id);
      const isLocalPending = l.status === "running" || l.status === "pending_approval";
      const isFetchedTerminal = f.status !== "running" && f.status !== "pending_approval";
      if (isLocalPending && isFetchedTerminal) {
        merged.push({ ...l, ...f });
      } else {
        merged.push({ ...f, ...l });
      }
    }
  }

  for (const l of localMap.values()) {
    merged.push(l);
  }

  return merged;
}

/**
 * 消息附件契约归一化：后端返回的 Message.attachments 可能带 snake_case 旧拼写，
 * 在所有消息落库入口统一收敛为 Attachment camelCase 契约（isImage / mimeType）。
 */
export function normalizeMessageAttachments<T extends { attachments?: any[] | null }>(msgs: T[]): T[] {
  if (!Array.isArray(msgs) || msgs.length === 0) return msgs;
  let changed = false;
  const out = msgs.map((m) => {
    if (!m || !Array.isArray(m.attachments) || m.attachments.length === 0) return m;
    const normalized = normalizeAttachments(m.attachments);
    changed = true;
    return { ...m, attachments: normalized };
  });
  return changed ? out : msgs;
}

/**
 * 用库中消息合并本地消息后作为会话消息列表：
 * - 流式占位消息的内容领先于库里定期落库的内容（且可能尚未落库），合并时取较新一侧，避免刷新瞬间文字闪断
 * - 本地独有的消息（正在流式、尚未落库）保持在末尾，所有消息按 seq 强制单调递增排序，杜绝前后倒置
 */
export function mergeSessionMessages(
  local: Message[] | undefined,
  fetched: Message[],
  options?: { isRunning?: boolean; activeMessageId?: string | null }
): Message[] {
  if (!local || local.length === 0) return sortMessages(fetched);
  const byId = new Map(local.map((m) => [m.id, m]));
  const mergedMap = new Map<string, Message>();

  for (const m of fetched) {
    const l = byId.get(m.id);
    if (!l) {
      mergedMap.set(m.id, m);
    } else {
      mergedMap.set(m.id, {
        ...m,
        content: (l.content?.length ?? 0) >= (m.content?.length ?? 0) ? l.content : m.content,
        reasoning: (l.reasoning?.length ?? 0) >= (m.reasoning?.length ?? 0) ? l.reasoning : m.reasoning,
        toolEvents: mergeToolEvents(l.toolEvents, m.toolEvents),
        toolCalls: (m.toolCalls?.length ?? 0) > 0 ? m.toolCalls : l.toolCalls,
        revertedAt: m.revertedAt ?? l.revertedAt,
      });
    }
  }

  for (const l of local) {
    if (!mergedMap.has(l.id)) {
      // 未落库的无真实序号尾部占位消息，仅在当前仍处于运行态且命中活跃步时保留
      if (l.seq === Number.MAX_SAFE_INTEGER && !(options?.isRunning && options?.activeMessageId === l.id)) {
        continue;
      }
      mergedMap.set(l.id, l);
    }
  }

  return sortMessages(Array.from(mergedMap.values()));
}

/**
 * 解析新建对话（草稿）的基础运行与模型配置：
 * 1. 优先使用同项目内最新一条对话的配置（按最后消息/创建时间倒序第一条）
 * 2. 同项目无对话（或纯对话）时，使用 全局默认能力模型 的 主对话模型
 * 3. 全局未设置时，显示未选择模型（null），不默认选中列表第一个模型
 */
export function resolveNewDraftConfig(
  st: { sessions: Session[]; settings: Settings },
  projectId: string | null
) {
  // 1. 同项目内最新一条对话
  if (projectId) {
    const projectSessions = st.sessions.filter(
      (s) =>
        s.projectId === projectId &&
        !s.parentSessionId &&
        s.sessionType !== "subagent" &&
        s.sessionType !== "subprocess" &&
        s.sessionType !== "collaborator"
    );
    if (projectSessions.length > 0) {
      projectSessions.sort((a, b) =>
        (b.lastMessageAt ?? b.createdAt).localeCompare(a.lastMessageAt ?? a.createdAt)
      );
      const latest = projectSessions[0];
      const pid = latest.providerId || latest.provider_id || null;
      const mid = latest.modelId || latest.model_id || null;
      const isModelValid = Boolean(
        pid &&
          mid &&
          st.settings.providers?.some((p) => p.id === pid && (p.models ?? []).includes(mid))
      );

      // 若最新会话的模型在当前列表中仍然有效，直接继承；若已失效则走第 2 步全局兜底
      const globalActive = !isModelValid ? resolveActiveModel(st.settings) : null;
      return {
        providerId: isModelValid ? pid : globalActive?.provider.id ?? null,
        modelId: isModelValid ? mid : globalActive?.model ?? null,
        imageProviderId: latest.imageProviderId ?? latest.image_provider_id ?? null,
        imageModelId: latest.imageModelId ?? latest.image_model_id ?? null,
        visionProviderId: latest.visionProviderId ?? latest.vision_provider_id ?? null,
        visionModelId: latest.visionModelId ?? latest.vision_model_id ?? null,
        decisionProviderId: latest.decisionProviderId ?? latest.decision_provider_id ?? null,
        decisionModelId: latest.decisionModelId ?? latest.decision_model_id ?? null,
        contextTokenLimit: latest.contextTokenLimit ?? null,
        accessMode: latest.accessMode ?? st.settings.globalAccessMode,
        reasoningEffort:
          latest.reasoningEffort ?? latest.reasoning_effort ?? st.settings.reasoningEffort ?? null,
      };
    }
  }

  // 2. 同一项目内无对话 / 纯对话：使用全局默认能力模型的主对话模型
  const globalActive = resolveActiveModel(st.settings);

  // 3. 全局也未设置时返回 null（未选择模型）
  return {
    providerId: globalActive?.provider.id ?? null,
    modelId: globalActive?.model ?? null,
    imageProviderId: null,
    imageModelId: null,
    visionProviderId: null,
    visionModelId: null,
    decisionProviderId: null,
    decisionModelId: null,
    contextTokenLimit: null,
    accessMode: st.settings.globalAccessMode,
    reasoningEffort: st.settings.reasoningEffort ?? null,
  };
}

interface StreamDeltaBuffer {
  sessionId: string;
  messageId: string;
  contentDelta: string;
  reasoningDelta: string;
}

let activeStreamBuffer: StreamDeltaBuffer | null = null;
let streamFlushTimer: any = null;

function flushStreamBuffer(
  get: () => any,
  set: (fn: (st: any) => any) => void
) {
  if (streamFlushTimer) {
    clearTimeout(streamFlushTimer);
    streamFlushTimer = null;
  }
  if (!activeStreamBuffer) return;
  const { sessionId, messageId, contentDelta, reasoningDelta } = activeStreamBuffer;
  activeStreamBuffer = null;

  if (!contentDelta && !reasoningDelta) return;

  set((st: any) => {
    const list = st.messages[sessionId] ?? [];
    const idx = list.findIndex((m: any) => m.id === messageId);
    if (idx < 0) {
      const activeStep = st.activeStepMap?.[sessionId];
      const matchesActive = activeStep?.messageId === messageId;
      const placeholder: Message = {
        id: messageId,
        sessionId,
        runId: matchesActive ? activeStep.runId : undefined,
        seq: matchesActive && typeof activeStep.seq === "number" ? activeStep.seq : Number.MAX_SAFE_INTEGER,
        role: "assistant",
        content: contentDelta,
        reasoning: reasoningDelta || null,
        queued: false,
        createdAt: new Date().toISOString(),
        toolEvents: [],
      };
      return { messages: { ...st.messages, [sessionId]: sortMessages([...list, placeholder]) } };
    }
    const next = list.slice();
    const curr = next[idx];
    next[idx] = {
      ...curr,
      content: contentDelta ? (curr.content ?? "") + contentDelta : curr.content,
      reasoning: reasoningDelta ? (curr.reasoning ?? "") + reasoningDelta : curr.reasoning,
    };
    return { messages: { ...st.messages, [sessionId]: next } };
  });
}

function scheduleStreamFlush(
  get: () => any,
  set: (fn: (st: any) => any) => void
) {
  if (streamFlushTimer) return;
  streamFlushTimer = setTimeout(() => {
    streamFlushTimer = null;
    flushStreamBuffer(get, set);
  }, 48); // ~20 FPS 节流聚合：保障视觉平滑流式，大幅降低超长 Markdown 重析与高频渲染带来的界面卡顿
}

export const useStore = create<Store>((set, get) => ({
  ready: false,
  settings: {
    providers: [],
    activeProviderId: null,
    activeModelId: null,
    activeModel: null,
    globalAccessMode: "confirm",
    maxSteps: 100,
    taskSubtaskMaxSteps: 50,
    commandTimeoutSecs: 120,
    contextTokenLimit: 64000,
    lastWorkspacePath: null,
    disabledTools: [],
    proxyEnabled: false,
    proxyUrl: "http://127.0.0.1:7890",
    jev: {
      enabled: false,
      baseUrl: "https://api.typesafe.ai",
      model: "jev-latest",
      apiKey: "",
      timeoutMs: 800,
      minConfidence: 0.6,
      features: {
        memoryGate: true,
        thinkingDepth: true,
        commandGuard: true,
        planReviewManual: true,
        planReviewAuto: false,
      },
    },
  },
  projects: [],
  sessions: [],
  currentId: null,
  sessionDrafts: loadSessionDrafts(),
  draft: null,
  tempInfo: {},
  currentProjectId: null,
  messages: {},
  messagesLoaded: {},
  hasMore: {},
  dirtySessions: {},
  queues: {},
  runStatus: {},
  activeStepMap: {},
  lastRunOutcome: {},
  approvals: {},
  intentAlignments: {},
  pendingIntentIntervention: null,
  pendingCompactions: {},
  sidebarPending: {},
  sessionCompactions: {},
  truncationNotices: [],
  toolOutputs: {},
  toasts: [],
  readOnly: false,
  showSettings: false,
  showArchive: false,
  showTokenStatsModal: false,
  tokenStatsFromSettings: false,
  showLogViewerModal: false,
  logViewerFromSettings: false,
  logViewerFilter: null,
  showGrowthModal: false,
  growthModalProjectId: null,
  growthStatus: {},
  activeProposals: {},
  growths: [],
  growthsLoading: false,
  sopStatus: {},
  toolRetryStatus: {},
  showChanges: false,
  tempClearing: false,
  projectSettingsId: null,
  sessionSettingsId: null,
  sessionRules: {},
  sessionPlans: {},
  currentBoards: {},
  dataStatus: null,
  collaborators: {},
  activeCollaboratorId: null,
  showCreateCollaboratorModal: false,
  showEditCollaboratorModal: false,
  editingCollaboratorId: null,
  editingMessage: null,
  showModelMatrixModal: false,
  modelMatrixSessionId: null,
  subprocesses: {},
  activeSubprocessId: null,
  subagents: {},
  activeSubagentId: null,
  subagentPanelWidth: Math.max(SUBAGENT_MIN_PANEL_WIDTH, Number(localStorage.getItem(SUBAGENT_WIDTH_KEY)) || SUBAGENT_DEFAULT_PANEL_WIDTH),
  showCreateSubagentModal: false,
  // 启动默认进入项目视图
  view: "project",
  lightboxImage: null,
  lightboxDiagram: null,
  setLightboxDiagram: (d) => set({ lightboxDiagram: d }),
  setLightboxImage: (img) => set({ lightboxImage: img }),
  focusFloatingTaskId: null,
  setFocusFloatingTaskId: (target) => set({ focusFloatingTaskId: target }),

  activeTasks: {},
  taskCheckpoints: {},
  subagentsWaitHeartbeat: {},
  showBrowserInspector: startedBrowserPanel.open,
  setShowBrowserInspector: (v) => {
    set({ showBrowserInspector: v });
    persistBrowserPanel({ ...readBrowserPanelState(get()), open: v });
  },

  // ---------------- 浏览器调试面板：多会话 tab（2026-12-03 改造） ----------------
  browserInspectorSessions: startedBrowserPanel.sessions,
  browserInspectorActive: startedBrowserPanel.active,
  browserInspectorContentTab: startedBrowserPanel.contentTab,
  browserSnapshotCache: {},
  browserActivityHint: {},
  browserPanelWakeToken: {},
  /**
   * 唤醒信号（400ms 节流合并）。
   *
   * 防唤醒风暴：一轮对话里可能连续调用多个 browser_*，逐个唤醒没有意义
   * （面板健康时本来就不该被打断），只需保证「最后若干次调用后有一次唤醒检查」。
   * 节流窗口内只保留最后一次，窗口结束后自增一次令牌。
   */
  wakeBrowserPanel: (sessionId) => {
    if (!sessionId) return;
    const pending = wakeThrottleRef[sessionId];
    if (pending) window.clearTimeout(pending);
    wakeThrottleRef[sessionId] = window.setTimeout(() => {
      delete wakeThrottleRef[sessionId];
      const nextToken = (get().browserPanelWakeToken[sessionId] ?? 0) + 1;
      set((st) => ({
        browserPanelWakeToken: {
          ...st.browserPanelWakeToken,
          [sessionId]: nextToken,
        },
      }));
      // 【2026-12-03】同步广播一次，让独立窗口也能收到唤醒信号。
      // 独立窗口是另一个 JS 上下文，读不到主窗口的 store 变化，只能靠事件。
      const st2 = get();
      void broadcastBrowserPanel(
        {
          ...readBrowserPanelState(st2),
          sessions: st2.browserInspectorSessions,
          active: st2.browserInspectorActive,
          open: st2.showBrowserInspector,
          contentTab: st2.browserInspectorContentTab,
        },
        st2.browserInspectorActive === sessionId ? nextToken : 0,
      );
    }, 400);
  },
  browserInspectorGeometry: startedBrowserPanel.geometry,
  setBrowserInspectorGeometry: (geo) => {
    set({ browserInspectorGeometry: geo });
    persistBrowserPanel({ ...readBrowserPanelState(get()), geometry: geo });
  },

  openBrowserInspectorFor: (sessionId, contentTab) => {
    if (!sessionId) return;
    const st = get();
    const sessions = st.browserInspectorSessions.includes(sessionId)
      ? st.browserInspectorSessions
      : [...st.browserInspectorSessions, sessionId];
    const nextTab = contentTab ?? st.browserInspectorContentTab;
    set({
      browserInspectorSessions: sessions,
      browserInspectorActive: sessionId,
      showBrowserInspector: true,
      browserInspectorContentTab: nextTab,
    });
    // 【2026-12-03 独立窗口化】浮窗与独立窗口互斥：
    // 若独立窗口还开着，先关掉它，避免两处同时对同一 CDP 轮询截图。
    // 幂等调用，窗口不存在时后端直接返回 Ok。
    void ipc.closeBrowserPanel().catch(() => {});
    // 用户已经看到该会话，红点使命结束
    if (st.browserActivityHint[sessionId] !== undefined) {
      const hint = { ...st.browserActivityHint };
      delete hint[sessionId];
      set({ browserActivityHint: hint });
    }
    persistBrowserPanel({
      ...readBrowserPanelState(get()),
      sessions,
      active: sessionId,
      open: true,
      contentTab: nextTab,
    });
  },

  /**
   * 【主入口】打开独立窗口（2026-12-03 需求纠偏）。
   *
   * 执行顺序不可调换，每一步都有明确理由：
   *   ① 先把白名单/激活会话写进 state 并**同步落盘**
   *      —— 新窗口一加载就从 localStorage 读初值，debounce 里的写入它读不到；
   *   ② 立即关掉主窗口浮窗（showBrowserInspector=false）
   *      —— 避免两个宿主同时轮询同一 CDP；注意**不清白名单**，独立窗口要用；
   *   ③ await 后端创建/聚焦窗口；
   *   ④ 窗口就绪后再补发一次同步事件
   *      —— webview 加载完成可能晚于事件发出，只靠 ① 的 emit 会漏收。
   */
  openBrowserDetachedFor: async (sessionId, contentTab) => {
    if (!sessionId) return;
    const st = get();
    const sessions = st.browserInspectorSessions.includes(sessionId)
      ? st.browserInspectorSessions
      : [...st.browserInspectorSessions, sessionId];
    const nextTab = contentTab ?? st.browserInspectorContentTab;

    set({
      browserInspectorSessions: sessions,
      browserInspectorActive: sessionId,
      showBrowserInspector: false, // ② 主窗口浮窗收起，防止双轮询
      browserInspectorContentTab: nextTab,
    });

    // 清除该会话的红点（用户即将看到它）
    if (st.browserActivityHint[sessionId] !== undefined) {
      const hint = { ...st.browserActivityHint };
      delete hint[sessionId];
      set({ browserActivityHint: hint });
    }

    // ① 同步落盘 + 广播（不 debounce）
    const snapshot = {
      ...readBrowserPanelState(get()),
      sessions,
      active: sessionId,
      open: false,
      contentTab: nextTab,
    };
    flushBrowserPanelNow(snapshot);

    // ③ 创建/聚焦独立窗口
    try {
      await ipc.openBrowserPanel();
    } catch (e: any) {
      get().pushToast(`打开独立窗口失败：${String(e?.message ?? e)}`, "error");
      return;
    }

    // ④ 窗口就绪后补发一次，兜住「webview 加载晚于首次 emit」的时序缺口
    await broadcastBrowserPanel(snapshot);
  },

  closeBrowserInspectorSession: (sessionId) => {
    const st = get();
    const idx = st.browserInspectorSessions.indexOf(sessionId);
    if (idx < 0) return;
    const sessions = st.browserInspectorSessions.filter((s) => s !== sessionId);
    let active = st.browserInspectorActive;
    if (active === sessionId) {
      // 优先激活右邻，否则左邻，否则空
      active = sessions[idx] ?? sessions[idx - 1] ?? null;
    }
    // 一并清掉该会话的冻结快照，避免内存堆积
    const cache = { ...st.browserSnapshotCache };
    delete cache[sessionId];
    set({
      browserInspectorSessions: sessions,
      browserInspectorActive: active,
      browserSnapshotCache: cache,
    });
    persistBrowserPanel({ ...readBrowserPanelState(get()), sessions, active });
  },

  setBrowserInspectorActive: (sessionId) => {
    if (!sessionId) return;
    const st = get();
    if (!st.browserInspectorSessions.includes(sessionId)) return;
    set({ browserInspectorActive: sessionId });
    persistBrowserPanel({ ...readBrowserPanelState(get()), active: sessionId });
  },

  setBrowserInspectorContentTab: (tab) => {
    set({ browserInspectorContentTab: tab });
    persistBrowserPanel({ ...readBrowserPanelState(get()), contentTab: tab });
  },

  cacheBrowserSnapshot: (sessionId, patch) => {
    if (!sessionId) return;
    set((st) => {
      const prev = st.browserSnapshotCache[sessionId];
      return {
        browserSnapshotCache: {
          ...st.browserSnapshotCache,
          [sessionId]: {
            debugState: patch.debugState !== undefined ? patch.debugState : prev?.debugState ?? null,
            screenshotUrl:
              patch.screenshotUrl !== undefined ? patch.screenshotUrl : prev?.screenshotUrl ?? null,
            scrollPos: patch.scrollPos !== undefined ? patch.scrollPos : prev?.scrollPos ?? { x: 0, y: 0 },
            manualUrl: patch.manualUrl !== undefined ? patch.manualUrl : prev?.manualUrl ?? "",
            capturedAt: Date.now(),
          },
        },
      };
    });
  },

  markBrowserActivity: (sessionId) => {
    if (!sessionId) return;
    const st = get();
    // 已在白名单里的会话无需红点（用户已经能看到它）
    if (st.browserInspectorSessions.includes(sessionId)) return;
    set({ browserActivityHint: { ...st.browserActivityHint, [sessionId]: Date.now() } });
  },

  clearBrowserActivity: (sessionId) => {
    const st = get();
    if (st.browserActivityHint[sessionId] === undefined) return;
    const hint = { ...st.browserActivityHint };
    delete hint[sessionId];
    set({ browserActivityHint: hint });
  },

  reconcileBrowserInspectorSessions: (validIds) => {
    const st = get();
    const valid = new Set(validIds);
    const sessions = st.browserInspectorSessions.filter((s) => valid.has(s));
    if (sessions.length === st.browserInspectorSessions.length) return; // 无变化
    const active =
      st.browserInspectorActive && sessions.includes(st.browserInspectorActive)
        ? st.browserInspectorActive
        : sessions[0] ?? null;
    set({ browserInspectorSessions: sessions, browserInspectorActive: active });
    persistBrowserPanel({ ...readBrowserPanelState(get()), sessions, active });
  },

  /**
   * @deprecated 兼容别名。旧语义 = 「设置内容分页 + 强制打开面板」，
   * 现拆为「打开指定会话面板（需 sessionId）」与「纯分页切换」。
   * 为不破坏既有调用点，这里退化为：打开当前会话的面板并切到指定分页。
   */
  setBrowserInspectorTab: (tab) => {
    const st = get();
    const target = st.browserInspectorActive || st.currentId || "";
    if (target && target !== DRAFT_ID) {
      st.openBrowserInspectorFor(target, tab);
    } else {
      st.setBrowserInspectorContentTab(tab);
      set({ showBrowserInspector: true });
    }
  },

  /* ---------------- 虚拟桌面调试面板（2026-12-16 骨架阶段） ----------------
   * 刻意为「无持久化」：虚拟桌面会话是进程级临时资源，
   * 重启后 sessionKey 必然失效，持久化只会让下次启动打开一个死面板。
   */
  showDesktopInspector: false,
  setShowDesktopInspector: (open) => set({ showDesktopInspector: open }),
  desktopInspectorSession: null,
  /**
   * 为什么默认 false：默认应当听从 Agent（自动接管面板），
   * 一旦用户手动切过会话就转为 true，此后新事件不再覆盖他的选择。
   */
  desktopInspectorSessionPinned: false,
  setDesktopInspectorSession: (sessionKey, pin = false) =>
    set(
      pin
        ? { desktopInspectorSession: sessionKey, desktopInspectorSessionPinned: true }
        : // 清空会话（含会话关闭）时必须解除 pin，否则下次 Agent 启动程序面板又不动了
          sessionKey === null
          ? { desktopInspectorSession: null, desktopInspectorSessionPinned: false }
          : { desktopInspectorSession: sessionKey },
    ),

  /**
   * Agent 启动了新的虚拟桌面会话。
   *
   * 🚨 「不强制覆盖」是这里的核心约束：只有当前没有在看的会话（null）、
   * 或用户从未手动选过（pinned=false），才自动接管并把面板弹出来。
   * 反例（必须避免）：用户正盯着程序 A 的画面排查问题，
   * Agent 顺手启动了程序 B —— 画面瞬间被切走，用户看到的东西凭空消失，
   * 排查节奏被打断且没有任何提示。
   */
  onDesktopSessionStarted: (p) => {
    if (!p?.sessionKey) return; // 无效事件（缺 key）直接忽略，不能把面板切成空 key
    const st = get();
    if (st.desktopInspectorSessionPinned) return; // 用户已手动选过 → 尊重用户
    // 注意：这里**不覆盖**已有的非 null 会话，只在「尚未选择」时填入。
    // 理由同上：Agent 连续启动多个程序时，第一个已经显示出来的画面不该被第二个顶掉。
    if (st.desktopInspectorSession !== null) return;
    set({ desktopInspectorSession: p.sessionKey, showDesktopInspector: true });
  },

  /**
   * 会话已关闭（desktop_close 或进程退出）。
   * 只处理「关的正是当前观察的会话」这一种情况；否则会误清别的会话。
   * 清空后必须解除 pin —— 会话都没了，pin 没有任何意义，
   * 保留 true 会导致下次 Agent 启动程序时面板仍然不自动接管。
   */
  onDesktopSessionClosed: (sessionKey) => {
    if (!sessionKey) return;
    const st = get();
    if (st.desktopInspectorSession !== sessionKey) return;
    // 面板保持打开但切到空态（而不是 setShow(false)）：
    // 用户可能想看到「会话已关闭」这个事实，自动关窗反而像面板崩了。
    set({ desktopInspectorSession: null, desktopInspectorSessionPinned: false });
  },


  async bootstrap() {
    // 数据目录状态优先获取：pending 时启动拦截对话框要在其余数据加载前就绪
    try {
      set({ dataStatus: await ipc.getDataStatus() });
    } catch {
      // 状态获取失败不阻塞启动
    }
    try {
      const [rawSettings, sessions, projects] = await Promise.all([
        ipc.getSettings(),
        ipc.listSessions(),
        ipc.listProjects(),
      ]);
      const activeModelId = rawSettings.activeModelId ?? rawSettings.activeModel ?? null;
      const settings = { ...rawSettings, activeModelId, activeModel: activeModelId };
      const initialOutcomes: Record<string, string> = {};
      for (const s of sessions) {
        if (s.lastRunStatus) {
          initialOutcomes[s.id] = s.lastRunStatus;
        }
      }
      set((st) => ({
        settings,
        sessions,
        projects,
        ready: true,
        lastRunOutcome: { ...st.lastRunOutcome, ...initialOutcomes },
      }));
      // 恢复各会话的运行状态（运行状态不持久化在前端，以后端权威内存源为准）。
      // 必须 await：否则下面的 selectSession / newDraft 会与之竞态，
      // 侧栏可能在运行态恢复完成前就用空 runStatus 渲染一次。
      await get().refreshRunStatus();
      // 【2026-12-03】清洗持久化的浏览器调试 tab：剔除已删除/归档会话，
      // 避免重启后点开一个指向不存在会话的 tab。
      get().reconcileBrowserInspectorSessions(sessions.map((s) => s.id));
      // 恢复上次查看的会话；已被删除/归档则回落到列表第一个
      const lastId = localStorage.getItem(LAST_SESSION_KEY);
      const last = lastId ? sessions.find((s) => s.id === lastId) : null;
      if (last) {
        await get().selectSession(last.id);
      } else if (sessions.length > 0) {
        await get().selectSession(sessions[0].id);
      } else {
        // 无任何会话时也保持右侧为一个可发送的空对话（发送后自动落库）
        get().newDraft(null);
      }
    } catch (e) {
      set({ ready: true });
      get().pushToast(String(e));
    }
  },

  async refreshRunStatus() {
    try {
      const runs = await ipc.listRunningSessions();
      const running: Record<string, "running"> = {};
      for (const r of runs) running[r.sessionId] = "running";
      set((st) => {
        // 以权威结果做「全量替换」：过去用 { ...st.runStatus, ...running } 的纯并集，
        // 只增不减 → 已结束的会话会永久残留 running（刷新后侧栏假运行中）。
        const nextRunStatus: Record<string, "idle" | "running"> = { ...running };
        // 长任务守护对齐 onRunStatus（见 onRunStatus 内 effectiveRunStatus 的计算）：
        // 长任务处于活跃态时，即使后端权威列表里没有该会话，主状态也必须保持 running。
        for (const [sid, task] of Object.entries(st.activeTasks)) {
          if (
            task &&
            (task.status === "running" ||
              task.status === "planning" ||
              task.status === "waiting_subagents")
          ) {
            nextRunStatus[sid] = "running";
          }
        }
        return { runStatus: nextRunStatus };
      });
      const cur = get().currentId;
      if (cur && (running[cur] || get().runStatus[cur] === "running")) {
        void get().syncSessionActiveState(cur);
      }
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  async syncSessionActiveState(sessionId: string) {
    try {
      const activeState = await ipc.getSessionActiveState(sessionId);
      if (!activeState) return;

      set((st) => {
        const nextRunStatus = { ...st.runStatus };
        // 反向幽灵态修复：后端已结束（isRunning=false）时必须能把 running 摘掉，
        // 否则会话一旦被置 running 就永久卡在「运行中」。
        // 但需与 onRunStatus 的长任务守护对齐：长任务活跃期间主状态保持 running。
        const activeTaskForSession = st.activeTasks[sessionId];
        const longTaskActive =
          !!activeTaskForSession &&
          (activeTaskForSession.status === "running" ||
            activeTaskForSession.status === "planning" ||
            activeTaskForSession.status === "waiting_subagents");
        if (activeState.isRunning || longTaskActive) {
          nextRunStatus[sessionId] = "running";
        } else {
          delete nextRunStatus[sessionId];
        }

        let nextApprovals = st.approvals;
        if (activeState.pendingApproval) {
          nextApprovals = {
            ...st.approvals,
            [activeState.pendingApproval.eventId]: activeState.pendingApproval,
          };
        }

        let nextCompactions = st.pendingCompactions;
        if (activeState.pendingCompaction) {
          nextCompactions = {
            ...st.pendingCompactions,
            [activeState.pendingCompaction.eventId]: activeState.pendingCompaction,
          };
        }

        const prevStep = st.activeStepMap[sessionId];
        const nextStep = activeState.activeStep
          ? {
              ...activeState.activeStep,
              seq:
                activeState.activeStep.seq ??
                (prevStep?.messageId === activeState.activeStep.messageId ? prevStep?.seq : undefined),
            }
          : null;
        const nextStepMap = {
          ...st.activeStepMap,
          [sessionId]: nextStep,
        };

        const list = st.messages[sessionId] ? [...st.messages[sessionId]] : [];
        if (activeState.currentMessageId && activeState.isRunning) {
          const idx = list.findIndex((m) => m.id === activeState.currentMessageId);
          if (idx >= 0) {
            const updated = { ...list[idx] };
            if (
              activeState.streamingContent &&
              (!updated.content || activeState.streamingContent.length >= updated.content.length)
            ) {
              updated.content = activeState.streamingContent;
            }
            if (
              activeState.streamingReasoning &&
              (!updated.reasoning || activeState.streamingReasoning.length >= updated.reasoning.length)
            ) {
              updated.reasoning = activeState.streamingReasoning;
            }
            if (activeState.activeToolEvents && activeState.activeToolEvents.length > 0) {
              const mergedEvents = [...updated.toolEvents];
              for (const ev of activeState.activeToolEvents) {
                const eIdx = mergedEvents.findIndex((e) => e.id === ev.id);
                if (eIdx >= 0) {
                  mergedEvents[eIdx] = ev;
                } else {
                  mergedEvents.push(ev);
                }
              }
              updated.toolEvents = mergedEvents;
            }
            list[idx] = updated;
          }
        }

        return {
          runStatus: nextRunStatus,
          approvals: nextApprovals,
          pendingCompactions: nextCompactions,
          activeStepMap: nextStepMap,
          messages: { ...st.messages, [sessionId]: list },
        };
      });
    } catch {
      // 优雅降级，静默忽略快照获取失败
    }
  },

  stopRun(sessionId: string) {
    // 乐观置为空闲（按钮立即恢复“发送”）；后端收到后补发 run:status(idle) 兜底，
    // 队列未空时后端会自动继续消费并重新进入运行态；同时收敛本地 running toolEvents 避免幽灵卡片残留
    set((st) => {
      const list = st.messages[sessionId];
      let nextMessages = st.messages;
      let nextOutputs = st.toolOutputs;
      if (list) {
        let changed = false;
        const updatedList = list.map((m) => {
          if (!m.toolEvents?.some((e) => e.status === "running" || e.status === "pending_approval")) return m;
          changed = true;
          return {
            ...m,
            toolEvents: m.toolEvents.map((e) =>
              e.status === "running" || e.status === "pending_approval"
                ? { ...e, status: "failed" as const, resultText: e.resultText ?? "[任务已终止]" }
                : e
            ),
          };
        });
        if (changed) {
          nextMessages = { ...st.messages, [sessionId]: updatedList };
          const outs = { ...st.toolOutputs };
          for (const m of list) {
            m.toolEvents?.forEach((e) => {
              if (e.status === "running") delete outs[e.id];
            });
          }
          nextOutputs = outs;
        }
      }
      const nextRetry = { ...st.toolRetryStatus };
      if (nextRetry[sessionId] && nextRetry[sessionId].status === "retrying") {
        nextRetry[sessionId] = {
          ...nextRetry[sessionId],
          status: "cancelled",
          message: "会话已停止，未完成的工具自纠已取消",
        };
      }
      // ==== 级联乐观停止子会话 / 子进程 / 协作者 ====
      const nextRunStatus = { ...st.runStatus, [sessionId]: "idle" as const };
      const nextLastRunOutcome = { ...st.lastRunOutcome, [sessionId]: "cancelled" };

      const childProcs = st.subprocesses[sessionId] ?? [];
      const childAgents = st.subagents[sessionId] ?? [];
      const childCollabs = st.collaborators[sessionId] ?? [];

      const cancelSession = (s: Session) => (s.status === "completed" ? s : { ...s, status: "cancelled" });

      for (const c of [...childProcs, ...childAgents, ...childCollabs]) {
        if (c.status !== "completed") {
          nextRunStatus[c.id] = "idle";
          nextLastRunOutcome[c.id] = "cancelled";
        }
      }

      const nextSubprocesses = childProcs.length > 0 ? {
        ...st.subprocesses,
        [sessionId]: childProcs.map(cancelSession),
      } : st.subprocesses;

      const nextSubagents = childAgents.length > 0 ? {
        ...st.subagents,
        [sessionId]: childAgents.map(cancelSession),
      } : st.subagents;

      const nextCollaborators = childCollabs.length > 0 ? {
        ...st.collaborators,
        [sessionId]: childCollabs.map(cancelSession),
      } : st.collaborators;

      return {
        runStatus: nextRunStatus,
        lastRunOutcome: nextLastRunOutcome,
        toolRetryStatus: nextRetry,
        messages: nextMessages,
        toolOutputs: nextOutputs,
        subprocesses: nextSubprocesses,
        subagents: nextSubagents,
        collaborators: nextCollaborators,
      };
    });
    void ipc.stopRun(sessionId).catch((e) => get().pushToast(String(e)));
  },

  async retryTurn(sessionId) {
    try {
      set((st) => {
        const curMsgs = st.messages[sessionId] ?? [];
        const lastUserIdx = curMsgs.map((m) => m.role).lastIndexOf("user");
        const nextMsgs = lastUserIdx >= 0 ? curMsgs.slice(0, lastUserIdx + 1) : curMsgs;
        return {
          runStatus: { ...st.runStatus, [sessionId]: "running" },
          lastRunOutcome: { ...st.lastRunOutcome, [sessionId]: "running" },
          messages: { ...st.messages, [sessionId]: nextMsgs },
        };
      });
      await ipc.retryTurn(sessionId);
      get().pushToast("正在重新执行本轮...", "info");
    } catch (e: any) {
      get().pushToast(`重试失败: ${e}`, "error");
    }
  },

  async continueTurn(sessionId) {
    try {
      set((st) => ({
        runStatus: { ...st.runStatus, [sessionId]: "running" },
        lastRunOutcome: { ...st.lastRunOutcome, [sessionId]: "running" },
      }));
      await ipc.continueTurn(sessionId);
      get().pushToast("正在继续推进任务...", "info");
    } catch (e: any) {
      get().pushToast(`继续失败: ${e}`, "error");
    }
  },

  async killCommand(eventId: string) {
    try {
      await ipc.killCommand(eventId);
      get().pushToast("已终止控制台进程");
      // 乐观更新：将当前消息列表中的该 toolEvent 置为 failed 并清理输出，
      // 确保界面列表中该进程立刻消失，避免残留可再次点击的困惑；
      // 后续后端 tool:update 到达时会做最终状态与输出文本的对齐。
      set((st) => {
        let changed = false;
        const nextMessages = { ...st.messages };
        for (const [sid, list] of Object.entries(nextMessages)) {
          const mIdx = list.findIndex((m) => m.toolEvents?.some((e) => e.id === eventId && e.status === "running"));
          if (mIdx >= 0) {
            const m = list[mIdx];
            const nextEvents = m.toolEvents.map((e) =>
              e.id === eventId && e.status === "running"
                ? { ...e, status: "failed" as const, resultText: e.resultText ?? "[控制台进程已终止]" }
                : e
            );
            const nextList = [...list];
            nextList[mIdx] = { ...m, toolEvents: nextEvents };
            nextMessages[sid] = nextList;
            changed = true;
          }
        }
        if (!changed) return st;
        const nextOutputs = { ...st.toolOutputs };
        delete nextOutputs[eventId];
        return { messages: nextMessages, toolOutputs: nextOutputs };
      });
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  async refreshSessions() {
    try {
      const sessions = await ipc.listSessions();
      set({ sessions });
      // 剔除已删除会话的浏览器调试 tab（防止 tab 指向已消失会话）
      get().reconcileBrowserInspectorSessions(sessions.map((s) => s.id));
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  async refreshProjects() {
    try {
      set({ projects: await ipc.listProjects() });
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  async toggleProjectPinned(id: string) {
    const target = get().projects.find((p) => p.id === id);
    if (!target) return;
    const nextPinned = !target.pinned;
    // 乐观更新：本地立即切换，无需等后端 IPC 往返和刷新页面，界面瞬间呈现置顶效果
    set((st) => ({
      projects: st.projects.map((p) => (p.id === id ? { ...p, pinned: nextPinned } : p)),
    }));
    try {
      await ipc.setProjectPinned(id, nextPinned);
    } catch (e) {
      // 失败回滚
      set((st) => ({
        projects: st.projects.map((p) => (p.id === id ? { ...p, pinned: target.pinned } : p)),
      }));
      get().pushToast(`置顶状态切换失败: ${e}`);
    }
  },

  setView(v) {
    set({ view: v, ...(v === "list" ? { currentProjectId: null } : {}) });
  },

  // 进入项目：右侧切换为该项目下的空对话，发送首条消息后自动落库到该项目
  enterProject(projectId) {
    set({ currentProjectId: projectId });
    get().newDraft(projectId);
  },

  newDraft(projectId, inherit = true) {
    // 工作区即项目：从项目新建空对话时，草稿直接绑定该项目的目录；
    // 其余新对话（inherit=true）继承上一条对话所在工作区；
    // inherit=false 用于“新建纯对话”：工作区始终为空。
    const st = get();
    const explicit = projectId ? st.projects.find((p) => p.id === projectId) ?? null : null;
    let workspacePath: string | null;
    let boundProjectId: string | null;
    if (explicit) {
      workspacePath = explicit.path ?? null;
      boundProjectId = explicit.id;
    } else if (inherit) {
      const prev = currentSession(st);
      workspacePath = prev && !prev.isTemp ? prev.workspacePath || null : null;
      boundProjectId = workspacePath
        ? st.projects.find((p) => samePath(p.path, workspacePath))?.id ?? null
        : null;
    } else {
      workspacePath = null;
      boundProjectId = null;
    }
    localStorage.removeItem(LAST_SESSION_KEY); // 草稿不可恢复，清除记住的会话

    // 默认配置按三级优先级解析：同项目最新对话 -> 全局主对话能力模型 -> 未选择模型(null)
    const config = resolveNewDraftConfig(st, boundProjectId);

    set({
      draft: {
        projectId: boundProjectId,
        workspacePath,
        temp: null,
        ...config,
      },
      // 草稿的项目归属必须回写 currentProjectId，保持二者恒等。
      // 否则「新建纯对话 / 清除工作区」后 currentProjectId 仍留着上一个进入的项目，
      // 会成为发送消息时错误的项目归属来源。
      currentProjectId: boundProjectId,
      currentId: DRAFT_ID,
      readOnly: false,
      editingMessage: null,
      messages: { ...get().messages, [DRAFT_ID]: [] },
      sessionPlans: { ...get().sessionPlans, [DRAFT_ID]: [] },
      focusFloatingTaskId: null,
      activeCollaboratorId: null,
      activeSubprocessId: null,
      activeSubagentId: null,
    });
  },

  async newTempDraft(projectId) {
    try {
      // 后端生成唯一随机码与计划路径，不创建目录；git 缺失时在此报错提示
      const temp = await ipc.allocTempCode(projectId);
      const st = get();
      const config = resolveNewDraftConfig(st, projectId);
      set({
        draft: {
          projectId,
          workspacePath: temp.mainTemp,
          temp,
          ...config,
        },
        // 临时草稿同样把项目归属同步到 currentProjectId，维持与 draft 恒等
        currentProjectId: projectId,
        currentId: DRAFT_ID,
        readOnly: false,
        editingMessage: null,
        messages: { ...get().messages, [DRAFT_ID]: [] },
        sessionPlans: { ...get().sessionPlans, [DRAFT_ID]: [] },
        focusFloatingTaskId: null,
        activeCollaboratorId: null,
        activeSubprocessId: null,
        activeSubagentId: null,
      });
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  setDraftWorkspace(p, projectId) {
    const st = get();
    const d = st.draft;
    if (!d) return;
    const nextProjectId = projectId === undefined ? d.projectId : projectId;
    const projectChanged = nextProjectId !== d.projectId;
    // 【必须同步 currentProjectId】草稿的项目归属一旦变化（含「清除工作区 → 纯对话」时置空），
    // 必须让 currentProjectId 与之对齐。否则残留的项目 id 会在发送消息时被
    // Composer 的 `draft?.projectId ?? st.currentProjectId` 兜底捡回，导致
    // 已清空工作区的纯对话仍按旧 projectId 落库，侧栏把它归回原项目组（不再进「对话」组）。
    const projectBinding = { currentProjectId: nextProjectId };

    if (projectChanged) {
      // 切换工作区项目时，重新依照目标项目的默认配置初始化模型与参数
      const config = resolveNewDraftConfig(st, nextProjectId);
      set({
        draft: {
          ...d,
          workspacePath: p,
          projectId: nextProjectId,
          ...config,
        },
        ...projectBinding,
      });
      return;
    }

    set({
      draft: { ...d, workspacePath: p, projectId: nextProjectId },
      ...projectBinding,
    });
  },

  setDraftAccessMode(mode) {
    const d = get().draft;
    if (!d) return;
    set({ draft: { ...d, accessMode: mode } });
  },

  setDraftModel(providerId, modelId) {
    const d = get().draft;
    if (!d) return;
    set({ draft: { ...d, providerId, modelId } });
  },

  setDraftContextTokenLimit(limit) {
    const d = get().draft;
    if (!d) return;
    set({ draft: { ...d, contextTokenLimit: limit } });
  },

  setDraftReasoningEffort(effort) {
    const d = get().draft;
    if (!d) return;
    set({ draft: { ...d, reasoningEffort: effort } });
  },

  setDraftCapabilityModels(input) {
    const d = get().draft;
    if (!d) return;
    set({
      draft: {
        ...d,
        imageProviderId: input.imageProviderId !== undefined ? input.imageProviderId : d.imageProviderId,
        imageModelId: input.imageModelId !== undefined ? input.imageModelId : d.imageModelId,
        visionProviderId: input.visionProviderId !== undefined ? input.visionProviderId : d.visionProviderId,
        visionModelId: input.visionModelId !== undefined ? input.visionModelId : d.visionModelId,
        decisionProviderId: input.decisionProviderId !== undefined ? input.decisionProviderId : d.decisionProviderId,
        decisionModelId: input.decisionModelId !== undefined ? input.decisionModelId : d.decisionModelId,
      },
    });
  },

  async selectSession(id, readOnly = false) {
    const currentToken = ++latestSelectSessionToken;
    const curSession = get().sessions.find((s) => s.id === id);
    const initialOutcome = curSession?.lastRunStatus;
    const isTemp = Boolean(curSession?.isTemp);

    // 1. 立即乐观切换：侧边栏高亮、标题栏秒级同步，若内存已有缓存直出渲染
    set((st) => {
      const nextDirty = { ...st.dirtySessions };
      delete nextDirty[id];
      return {
        currentId: id,
        readOnly,
        editingMessage: null,
        focusFloatingTaskId: null,
        lastRunOutcome: initialOutcome ? { ...st.lastRunOutcome, [id]: initialOutcome } : st.lastRunOutcome,
        dirtySessions: nextDirty,
      };
    });
    localStorage.setItem(LAST_SESSION_KEY, id);
    // 上报前台会话 + 清除该会话未读：用户点进来即视为「已查看」。
    // 上报必须在清理之后仍保留（后续 run 完成时后端以此判定前置豁免）。
    void get().setActiveSession(id);
    void get().markSessionRead(id);

    // 2. 交互轮次语义分页：默认只拉取最后 2 轮对话
    try {
      const page = await ipc.getSessionTurns(id, undefined, 2);
      if (currentToken !== latestSelectSessionToken) return;
      const pageMessages = normalizeMessageAttachments(page.messages);

      set((st) => ({
        messages: {
          ...st.messages,
          [id]: mergeSessionMessages(st.messages[id], pageMessages, {
            isRunning: st.runStatus[id] === "running",
            activeMessageId: st.activeStepMap[id]?.messageId,
          }),
        },
        messagesLoaded: { ...st.messagesLoaded, [id]: true },
        hasMore: { ...st.hasMore, [id]: page.hasMore },
      }));
    } catch (e) {
      if (currentToken === latestSelectSessionToken) {
        set((st) => ({
          messagesLoaded: { ...st.messagesLoaded, [id]: true },
        }));
        get().pushToast(String(e));
      }
    }

    if (currentToken !== latestSelectSessionToken) return;

    // 3. 并行拉取其他辅助状态并单次聚合提交，消除连续触发的频繁 re-render
    void Promise.allSettled([
      ipc.getSession(id),
      ipc.listQueued(id),
      isTemp ? ipc.getTempInfo(id) : Promise.resolve(null),
      ipc.listGrowths(undefined, "proposed"),
    ]).then(([sessRes, qRes, tempRes, growthsRes]) => {
      if (currentToken !== latestSelectSessionToken) return;
      if (sessRes.status === "fulfilled" && sessRes.value) {
        get().onSessionUpdate(sessRes.value);
      }
      set((st) => {
        const next: Partial<Store> = {};
        if (qRes.status === "fulfilled" && Array.isArray(qRes.value)) {
          next.queues = {
            ...st.queues,
            [id]: qRes.value.filter((m) => m.queued).map((m) => ({ id: m.id, content: m.content ?? "", createdAt: m.createdAt })),
          };
        }
        if (tempRes.status === "fulfilled" && tempRes.value) {
          next.tempInfo = { ...st.tempInfo, [id]: tempRes.value };
        }
        if (growthsRes.status === "fulfilled" && Array.isArray(growthsRes.value)) {
          const forThis = growthsRes.value.filter((g) => g.sessionId === id);
          if (forThis.length > 0) {
            next.activeProposals = { ...st.activeProposals, [id]: forThis };
          }
        }
        return next as Store;
      });
    });

    // 4. 静默拉取/刷新运行态快照与子会话列表
    // 【列表减负】原此处为 loadCollaborators + loadSubprocesses + loadSubagents 三路重复查询，
    // 现合并为一次 list_child_sessions（内部轻量列投影），分桶由 loadChildSessions 完成。
    void get().loadSidebarPending(id);
    void get().refreshSessionCompactions(id);
    void get().syncSessionActiveState(id);
    void get().loadChildSessions(id);
    void get().fetchActiveTask(id);
    void get().loadPlans(id);
    void get().loadCurrentBoard(id);

    // 5. 切换主会话时，如果分屏中的协作者/子 Agent 不属于当前会话，则关闭分屏
    const curCollabId = get().activeCollaboratorId;
    if (curCollabId) {
      const collabs = get().collaborators[id] ?? [];
      if (!collabs.some((s) => s.id === curCollabId)) {
        set({ activeCollaboratorId: null });
      }
    }
    const curSubprocId = get().activeSubprocessId;
    if (curSubprocId) {
      const subprocs = get().subprocesses[id] ?? [];
      if (!subprocs.some((s) => s.id === curSubprocId)) {
        set({ activeSubprocessId: null });
      }
    }
    const curSubId = get().activeSubagentId;
    if (curSubId) {
      const subs = get().subagents[id] ?? [];
      if (!subs.some((s) => s.id === curSubId)) {
        set({ activeSubagentId: null });
      }
    }
  },

  async forkSession(sessionId, messageId, customTitle, includeTarget = true) {
    try {
      const newSession = await ipc.forkSessionAtMessage(sessionId, messageId, customTitle, includeTarget);
      await get().refreshSessions();
      await get().selectSession(newSession.id);
      get().pushToast(`已创建分支「${newSession.title}」`, "success");
      return newSession;
    } catch (e) {
      get().pushToast(`创建分支失败: ${e}`, "error");
      return null;
    }
  },

  async forkAndEditUserMessage(sessionId, message) {
    try {
      const newSession = await ipc.forkSessionAtMessage(sessionId, message.id, undefined, false);
      await get().refreshSessions();
      await get().selectSession(newSession.id);
      get().setSessionDraft(newSession.id, message.content ?? "");
      get().pushToast(`已创建分支，提问内容已预填入输入框`, "success");
      return newSession;
    } catch (e) {
      get().pushToast(`创建分支失败: ${e}`, "error");
      return null;
    }
  },

  async loadEarlier(id) {
    const msgs = get().messages[id] ?? [];
    if (msgs.length === 0) return;
    const oldest = msgs[0].seq;
    try {
      const page = await ipc.getSessionTurns(id, oldest, 2);
      const pageMessages = normalizeMessageAttachments(page.messages);
      set((st) => ({
        messages: {
          ...st.messages,
          [id]: mergeSessionMessages(st.messages[id], pageMessages, {
            isRunning: st.runStatus[id] === "running",
            activeMessageId: st.activeStepMap[id]?.messageId,
          }),
        },
        hasMore: { ...st.hasMore, [id]: page.hasMore },
      }));
    } catch (e) {
      get().pushToast(String(e));
    }
  },

  setCurrent(id) {
    flushStreamBuffer(get, set);
    if (!id) {
      set({ currentId: null, readOnly: false });
      return;
    }
    const isDirty = Boolean(get().dirtySessions[id]);
    set((st) => {
      const nextDirty = { ...st.dirtySessions };
      delete nextDirty[id];
      return { currentId: id, readOnly: false, dirtySessions: nextDirty };
    });
    if (isDirty) {
      void get().reloadMessages(id);
    }
  },

  markSessionDirty(id: string) {
    if (!id) return;
    set((st) => (st.dirtySessions[id] ? st : { dirtySessions: { ...st.dirtySessions, [id]: true } }));
  },

  async reloadMessages(id) {
    try {
      // 覆盖前先落盘内存里的流式增量：DB 只在「步骤结束」才一次性写 reasoning/content，
      // 而 messages:changed 触发的整表替换会用 DB 旧值盖掉屏幕上正在生长的文字，
      // 表现为「思考过程突然消失」（2026-12-23 修复）。
      const streamingId = activeStreamBuffer?.sessionId === id
        ? activeStreamBuffer.messageId
        : undefined;
      if (streamingId) flushStreamBuffer(get, set);

      const msgs = await ipc.getMessages(id, undefined, 200);
      set((st) => {
        const prev = st.messages[id] ?? [];
        const next = sortMessages(normalizeMessageAttachments(msgs)) as Message[];
        // 仍在流式接收的那条消息：若内存版本内容更长（DB 尚未落库或只落了半截），保留内存版本。
        if (streamingId) {
          const inMem = prev.find((m) => m.id === streamingId);
          if (inMem) {
            const idx = next.findIndex((m) => m.id === streamingId);
            const sizeOf = (m: Message) => (m.content?.length ?? 0) + (m.reasoning?.length ?? 0);
            if (idx >= 0) {
              if (sizeOf(inMem) > sizeOf(next[idx])) {
                next[idx] = { ...next[idx], content: inMem.content, reasoning: inMem.reasoning };
              }
            } else {
              // DB 里还没这条占位消息，绝不能丢掉
              next.push(inMem);
            }
          }
        }
        return { messages: { ...st.messages, [id]: sortMessages(next) } };
      });
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  setShowSettings(v) {
    set({ showSettings: v });
  },
  setShowArchive(v) {
    set({ showArchive: v });
  },
  setShowTokenStatsModal(v, fromSettings) {
    set({
      showTokenStatsModal: v,
      tokenStatsFromSettings: v ? (fromSettings ?? false) : false,
    });
  },
  openLogViewer(options) {
    set({
      showLogViewerModal: true,
      logViewerFromSettings: options?.fromSettings ?? false,
      logViewerFilter: options?.filter ?? null,
    });
  },
  closeLogViewer() {
    const fromSettings = get().logViewerFromSettings;
    set({ showLogViewerModal: false, logViewerFromSettings: false, logViewerFilter: null });
    if (fromSettings) {
      set({ showSettings: true });
    }
  },
  setShowGrowthModal(v, projectId) {
    set({ showGrowthModal: v, growthModalProjectId: projectId ?? null });
    if (v) void get().loadGrowths(projectId ?? undefined);
  },
  async loadGrowths(projectId, status) {
    set({ growthsLoading: true });
    try {
      const list = await ipc.listGrowths(projectId, status);
      set({ growths: list });
    } catch (e) {
      get().pushToast(String(e));
    } finally {
      set({ growthsLoading: false });
    }
  },
  async acceptGrowth(id) {
    try {
      await ipc.updateGrowthStatus(id, "accepted");
      get().pushToast("已采纳并固化为项目经验");
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  async rejectGrowth(id) {
    try {
      await ipc.updateGrowthStatus(id, "rejected");
      get().pushToast("已忽略该经验");
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  async toggleGrowth(id, enabled) {
    try {
      await ipc.updateGrowthStatus(id, enabled ? "accepted" : "disabled");
      get().pushToast(enabled ? "已启用该经验" : "已停用该经验");
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  async updateGrowthRule(id, title, ruleContent, category) {
    try {
      await ipc.updateGrowthRule(id, title, ruleContent, category);
      get().pushToast("规则修改已保存");
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  async deleteGrowth(id) {
    try {
      await ipc.deleteGrowth(id);
      get().pushToast("经验已删除");
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  async triggerManualGrowth(sessionId, userInstruction) {
    try {
      await ipc.triggerGrowthReflection(sessionId, userInstruction);
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  setShowChanges(v) {
    set({ showChanges: v });
  },
  setTempClearing(v) {
    set({ tempClearing: v });
  },
  setSessionDraft(id, text) {
    const next = { ...get().sessionDrafts, [id]: text };
    set({ sessionDrafts: next });
    persistSessionDrafts(next);
  },
  setProjectSettings(id) {
    set({ projectSettingsId: id });
  },
  setSessionSettings(id) {
    set({ sessionSettingsId: id });
    if (id) void get().refreshSessionRules(id);
  },
  async refreshSessionRules(id) {
    try {
      const rules = await ipc.listSessionRules(id);
      set((st) => ({ sessionRules: { ...st.sessionRules, [id]: rules } }));
    } catch (e) {
      get().pushToast(String(e));
    }
  },
  onSessionRules(p) {
    set((st) => ({ sessionRules: { ...st.sessionRules, [p.sessionId]: p.rules ?? [] } }));
  },
  setSettingsLocal(s) {
    const activeModelId = s.activeModelId ?? s.activeModel ?? null;
    set({ settings: { ...s, activeModelId, activeModel: activeModelId } });
  },

  /** 后端设置变更时同步刷新缓存 */
  onSettingsChanged(s) {
    const activeModelId = s.activeModelId ?? s.activeModel ?? null;
    set({ settings: { ...s, activeModelId, activeModel: activeModelId } });
  },

  pushToast(text, type) {
    const id = Math.random().toString(36).slice(2);
    const resolvedType = type ?? inferToastType(text);
    set((st) => ({ toasts: [...st.toasts, { id, text, type: resolvedType }] }));
    setTimeout(() => get().dismissToast(id), 6000);
  },
  dismissToast(id) {
    set((st) => ({ toasts: st.toasts.filter((t) => t.id !== id) }));
  },

  // ---------- 事件 ----------

  onMessageDelta(p) {
    const { sessionId, messageId, delta } = p;
    if (sessionId !== get().currentId) {
      get().markSessionDirty(sessionId);
      return;
    }
    if (activeStreamBuffer && (activeStreamBuffer.sessionId !== sessionId || activeStreamBuffer.messageId !== messageId)) {
      flushStreamBuffer(get, set);
    }
    if (!activeStreamBuffer) {
      activeStreamBuffer = { sessionId, messageId, contentDelta: delta, reasoningDelta: "" };
    } else {
      activeStreamBuffer.contentDelta += delta;
    }
    scheduleStreamFlush(get, set);
  },

  onMessageReasoningDelta(p) {
    const { sessionId, messageId, delta } = p;
    if (sessionId !== get().currentId) {
      get().markSessionDirty(sessionId);
      return;
    }
    if (activeStreamBuffer && (activeStreamBuffer.sessionId !== sessionId || activeStreamBuffer.messageId !== messageId)) {
      flushStreamBuffer(get, set);
    }
    if (!activeStreamBuffer) {
      activeStreamBuffer = { sessionId, messageId, contentDelta: "", reasoningDelta: delta };
    } else {
      activeStreamBuffer.reasoningDelta += delta;
    }
    scheduleStreamFlush(get, set);
  },

  onStepStarted(p) {
    flushStreamBuffer(get, set);
    const { sessionId, runId, stepIndex, messageId, seq } = p;
    set((st) => ({
      activeStepMap: {
        ...st.activeStepMap,
        [sessionId]: {
          sessionId,
          runId,
          stepIndex,
          messageId,
          seq: typeof seq === "number" ? seq : undefined,
          phase: { type: "connecting" },
          updatedAtMs: Date.now(),
        },
      },
    }));
  },

  onToolPreparing(p) {
    const { sessionId, callId, toolName, messageId } = p;
    // 【2026-12-03】浏览器后台活动红点：
    // 复用既有 tool:preparing 事件判定，而不是后端新增 emit —— 该事件本就携带
    // sessionId 与 toolName，条件完全够用，且避免动 Rust 侧事件契约。
    // markBrowserActivity 内部会跳过已加入白名单的会话（用户已能看到它）。
    if (typeof toolName === "string" && toolName.startsWith("browser_")) {
      get().markBrowserActivity(sessionId);
      // 【2026-12-03 新增】向面板发出「浏览器有新活动」的唤醒信号。
      // 面板收到后**先自检轮询健康度**：健康则完全不动（保持 2.5s 节奏），
      // 只有判定为停滞/卡死时才丢弃卡死的在飞请求并立即重拉。
      // 这样既解决了「新一轮对话后界面不动」的问题，又不会干扰正常轮询。
      get().wakeBrowserPanel(sessionId);
    }
    set((st) => {
      const cur = st.activeStepMap[sessionId];
      return {
        activeStepMap: {
          ...st.activeStepMap,
          [sessionId]: {
            sessionId,
            runId: cur?.runId || "",
            stepIndex: cur?.stepIndex || 0,
            messageId: messageId || cur?.messageId || "",
            seq: messageId && cur?.messageId && messageId !== cur.messageId ? undefined : cur?.seq,
            phase: {
              type: "tool_preparing",
              callId,
              toolName,
              partialArgs: "",
              bytesReceived: 0,
            },
            updatedAtMs: Date.now(),
          },
        },
      };
    });
  },

  onToolPreparingDelta(p) {
    const { sessionId, delta } = p;
    set((st) => {
      const cur = st.activeStepMap[sessionId];
      if (!cur || cur.phase.type !== "tool_preparing") return st;
      const prevArgs = cur.phase.partialArgs || cur.phase.partial_args || "";
      const prevBytes = cur.phase.bytesReceived || cur.phase.bytes_received || 0;
      const addLen = delta ? delta.length : 0;
      return {
        activeStepMap: {
          ...st.activeStepMap,
          [sessionId]: {
            ...cur,
            phase: {
              ...cur.phase,
              partialArgs: prevArgs + (delta || ""),
              bytesReceived: prevBytes + addLen,
            },
            updatedAtMs: Date.now(),
          },
        },
      };
    });
  },

  onMessageReset(p) {
    set((st) => {
      const list = st.messages[p.sessionId] ?? [];
      const idx = list.findIndex((m) => m.id === p.messageId);
      if (idx < 0) return st;
      const next = list.slice();
      next[idx] = { ...next[idx], content: "", reasoning: "" };
      return { messages: { ...st.messages, [p.sessionId]: next } };
    });
  },

  onRunRetry(p) {
    get().pushToast(`网络波动，正在进行第 ${p.attempt}/${p.maxRetries} 次自动重试...`, "warning");
  },

  onMessageUpdate(m) {
    get().onMessageFinal(m);
  },

  onMessageFinal(m) {
    if (activeStreamBuffer && activeStreamBuffer.messageId === m.id) {
      if (streamFlushTimer) {
        clearTimeout(streamFlushTimer);
        streamFlushTimer = null;
      }
      activeStreamBuffer = null;
    }
    if (m.queued) return; // 待执行列表消息由 queue:update 呈现
    set((st) => {
      const list = st.messages[m.sessionId] ?? [];
      const updatedList = upsertMessage(list, m);
      return {
        messages: { ...st.messages, [m.sessionId]: updatedList },
      };
    });
  },

  onToolUpdate(p) {
    const ev: ToolEvent = p.event;
    const messageSeq = typeof p.messageSeq === "number" ? p.messageSeq : undefined;
    set((st) => {
      const list = st.messages[p.sessionId] ?? [];
      const nextList = upsertToolEvent(list, ev, p.sessionId, {
        isRunning: st.runStatus[p.sessionId] === "running",
        messagesLoaded: Boolean(st.messagesLoaded[p.sessionId]),
        activeStep: st.activeStepMap[p.sessionId],
        messageSeq,
      });
      if (nextList === list) return st;
      return { messages: { ...st.messages, [p.sessionId]: nextList } };
    });
    if (ev.status !== "running" && ev.status !== "pending_approval") {
      set((st) => {
        const outs = { ...st.toolOutputs };
        delete outs[ev.id];
        return { toolOutputs: outs };
      });
    }
    // 方案工具更新时刷新方案清单
    if (
      (ev.toolName === "create_plan" || ev.toolName === "update_plan" || ev.toolName === "switch_plan") &&
      ev.status === "success"
    ) {
      void get().loadPlans(p.sessionId);
    }
  },

  onToolOutput(p) {
    set((st) => ({
      toolOutputs: { ...st.toolOutputs, [p.eventId]: (st.toolOutputs[p.eventId] ?? "") + p.line + "\n" },
    }));
  },

  onApprovalRequest(r) {
    set((st) => ({ approvals: { ...st.approvals, [r.eventId]: r } }));
    // 事件到达后按归属会话刷新侧栏权威列表（子任务审批也能在父会话侧栏出现）
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  approvalDone(eventId) {
    set((st) => {
      const a = { ...st.approvals };
      delete a[eventId];
      return { approvals: a };
    });
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  onCompactionRequest(r) {
    set((st) => ({
      pendingCompactions: {
        ...st.pendingCompactions,
        [r.eventId]: {
          ...r,
          timeoutSeconds: r.timeoutSeconds ?? 30,
          createdAt: r.createdAt ?? Date.now(),
          timedOut: false,
        },
      },
    }));
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  compactionDone(eventId) {
    set((st) => {
      const a = { ...st.pendingCompactions };
      delete a[eventId];
      return { pendingCompactions: a };
    });
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  onCompactionTimeout(eventId) {
    // v1.0：后端超时自动应用后条目仍保留在 map 中（settled=true），此处仅本地打标记，
    // 条目常驻直到用户点「我知道了」（acknowledgeSettled），严格满足 R7。
    set((st) => {
      const existing = st.pendingCompactions[eventId];
      const syncSidebar = (list: SidebarPendingItem[] | undefined) =>
        list?.map((it) =>
          it.type === "compaction" && it.eventId === eventId ? { ...it, settled: true, timedOut: true } : it,
        );
      const nextSidebar: Record<string, SidebarPendingItem[]> = {};
      for (const [owner, list] of Object.entries(st.sidebarPending)) {
        const nextList = syncSidebar(list);
        if (nextList) nextSidebar[owner] = nextList;
      }
      return {
        pendingCompactions: existing
          ? { ...st.pendingCompactions, [eventId]: { ...existing, timedOut: true, settled: true } }
          : st.pendingCompactions,
        sidebarPending: nextSidebar,
      };
    });
    // 超时后以服务端为权威再对齐一次（保证 owner 分桶正确）
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  async loadSidebarPending(ownerSessionId) {
    if (!ownerSessionId || ownerSessionId === DRAFT_ID) return;
    try {
      const list = await ipc.listSidebarPending(ownerSessionId);
      // 服务端 map 是权威源，会自然剔除已处理项 → 全量替换该 owner 的数组
      set((st) => ({
        sidebarPending: { ...st.sidebarPending, [ownerSessionId]: Array.isArray(list) ? list : [] },
      }));
    } catch {
      // 容错：后端不可用时保留本地缓存
    }
  },

  /**
   * 未读变更同步：镜像后端 `sessions.unread_kind` 到本地 sessions 列表。
   *
   * `sessionId` 为 null 时（启动对账广播）不做增量处理 —— 启动时 `listSessions`
   * 拉取的结果本身就带 unreadKind，无需额外拼装，避免重复渲染。
   */
  onUnreadChanged: (p) => {
    const sid = p?.sessionId;
    if (!sid) return;
    const next = p.unreadKind ?? null;
    set((st) => {
      const idx = st.sessions.findIndex((s) => s.id === sid);
      if (idx < 0) return {};
      const cur = st.sessions[idx];
      if ((cur.unreadKind ?? null) === next) return {};
      const sessions = st.sessions.slice();
      sessions[idx] = { ...cur, unreadKind: next };
      return { sessions };
    });
  },

  /**
   * 上报前台会话：后端据此做「前置豁免」（正在查看的会话不被点亮未读）。
   *
   * 会话切换时上报 id，窗口失焦 / 离开会话时上报 null。
   */
  async setActiveSession(sessionId) {
    try {
      await ipc.setActiveSession(sessionId);
    } catch {
      // 静默失败：上报失败只影响单次置位判定，下一次切换会重新对齐
    }
  },

  /**
   * 标记会话已读（清除后端未读标记）。
   *
   * 本地同步清除以保证 UI 立即响应，随后由后端 `unread:changed` 事件对齐权威状态。
   */
  async markSessionRead(sessionId) {
    if (!sessionId || sessionId === DRAFT_ID) return;
    // 1. 本地乐观清除
    get().onUnreadChanged({ sessionId, unreadKind: null });
    // 2. 通知后端
    try {
      await ipc.markSessionRead(sessionId);
    } catch {
      // 忽略：后端不可用时保持本地清除态，下次拉取会纠正
    }
  },

  async pauseCompaction(eventId) {
    try {
      await ipc.pauseCompaction(eventId);
    } catch {
      // 条目可能已被处理（超时自动应用等），忽略错误
    }
    // 本地标记为「手动模式」：不再展示倒计时
    set((st) => {
      const nextSidebar: Record<string, SidebarPendingItem[]> = {};
      for (const [owner, list] of Object.entries(st.sidebarPending)) {
        nextSidebar[owner] = list.map((it) =>
          it.type === "compaction" && it.eventId === eventId ? { ...it, deadlineMs: 0 } : it,
        );
      }
      const existing = st.pendingCompactions[eventId];
      return {
        sidebarPending: nextSidebar,
        pendingCompactions: existing
          ? { ...st.pendingCompactions, [eventId]: { ...existing, deadlineMs: 0 } }
          : st.pendingCompactions,
      };
    });
  },

  async acknowledgeSettled(eventId) {
    // 乐观更新：先本地移除，再通知后端（后端移除后广播 resolved）
    get().approvalDone(eventId);
    get().compactionDone(eventId);
    set((st) => {
      const nextSidebar: Record<string, SidebarPendingItem[]> = {};
      for (const [owner, list] of Object.entries(st.sidebarPending)) {
        nextSidebar[owner] = list.filter((it) => it.eventId !== eventId);
      }
      return { sidebarPending: nextSidebar };
    });
    try {
      await ipc.acknowledgeSettled(eventId);
    } catch {
      // 条目已被处理，忽略
    }
    const cur = get().currentId;
    if (cur) void get().loadSidebarPending(cur);
  },

  onCompactionApplied(c) {
    set((st) => {
      const list = st.sessionCompactions[c.sessionId] ?? [];
      const nextList = [...list.filter((x) => x.id !== c.id), c].sort((a, b) => a.startSeq - b.startSeq);
      return {
        sessionCompactions: { ...st.sessionCompactions, [c.sessionId]: nextList },
      };
    });
  },

  async onSessionCompacted(sessionId) {
    if (!sessionId) return;
    await get().refreshSessionCompactions(sessionId);
    await get().reloadMessages(sessionId);
  },

  async refreshSessionCompactions(sessionId) {
    try {
      const list = await ipc.listSessionCompactions(sessionId);
      set((st) => ({
        sessionCompactions: { ...st.sessionCompactions, [sessionId]: list },
      }));
    } catch {
      // 容错
    }
  },

  onTruncationNotice(notice) {
    set((st) => ({
      truncationNotices: [notice, ...st.truncationNotices.filter((n) => n.id !== notice.id)],
    }));
  },

  dismissTruncationNotice(id) {
    set((st) => ({
      truncationNotices: st.truncationNotices.filter((n) => n.id !== id),
    }));
  },

  clearSessionTruncationNotices(sessionId) {
    set((st) => ({
      truncationNotices: st.truncationNotices.filter((n) => n.sessionId !== sessionId),
    }));
  },

  planRefreshTick: 0,
  triggerPlansRefresh() {
    set((st) => ({ planRefreshTick: st.planRefreshTick + 1 }));
    const sid = get().currentId;
    if (sid) void get().loadPlans(sid);
  },
  async loadPlans(sessionId) {
    const id = sessionId ?? get().currentId;
    if (!id || id === DRAFT_ID) return;
    const sess = get().sessions.find((s) => s.id === id);
    const workspace =
      sess?.workspacePath ||
      get().draft?.workspacePath ||
      get().projects.find((p) => p.id === (sess?.projectId || get().draft?.projectId))?.path ||
      "";
    if (!workspace) return;

    try {
      const summaries = await ipc.listWorkspacePlans(workspace, id, true);
      set((st) => ({
        sessionPlans: { ...st.sessionPlans, [id]: summaries },
      }));
    } catch (e) {
      console.error("加载方案清单失败:", e);
    }
  },
  onSessionPlans(p) {
    set((st) => ({ planRefreshTick: st.planRefreshTick + 1 }));
    if (p?.sessionId) {
      void get().loadPlans(p.sessionId);
    } else {
      const cur = get().currentId;
      if (cur) void get().loadPlans(cur);
    }
  },

  async loadCurrentBoard(sessionId) {
    const id = sessionId ?? get().currentId;
    if (!id || id === DRAFT_ID) return;
    try {
      const board = await ipc.getCurrentBoard(id);
      set((st) => ({
        currentBoards: { ...st.currentBoards, [id]: board },
      }));
    } catch (e) {
      console.error("加载当前看板失败:", e);
    }
  },
  onBoardUpdated(p) {
    if (p?.sessionId) {
      set((st) => ({
        currentBoards: { ...st.currentBoards, [p.sessionId]: p.board ?? null },
      }));
    }
  },

  onRunStatus(p) {
    set((st) => {
      const nextRetry = { ...st.toolRetryStatus };
      const nextActiveStepMap = p.status === "running" ? st.activeStepMap : { ...st.activeStepMap, [p.sessionId]: null };
      if (p.status === "running") {
        // 新一轮会话启动时，自动清除上一轮残留的已中止或已完结的自纠提示
        if (nextRetry[p.sessionId] && nextRetry[p.sessionId].status !== "retrying") {
          delete nextRetry[p.sessionId];
        }
      } else {
        if (nextRetry[p.sessionId] && nextRetry[p.sessionId].status === "retrying") {
          nextRetry[p.sessionId] = {
            ...nextRetry[p.sessionId],
            status: "cancelled",
            message: "会话运行结束，自纠已中止",
          };
        }
      }
      // 若当前会话关联长任务且运行被中止/失败，立即将长任务及进行中的子步骤置为 interrupted/failed，严禁变为 completed
      let nextActiveTasks = st.activeTasks;
      // 明确收到取消/失败事件时，将进行中的长任务标记为 cancelled/failed；正常单轮结束不篡改长任务状态
      if ((p.status === "cancelled" || p.status === "failed") && st.activeTasks[p.sessionId]) {
        const curTask = st.activeTasks[p.sessionId]!;
        if (curTask.status === "running" || curTask.status === "planning" || curTask.status === "waiting_subagents") {
          const mappedTaskStatus = p.status === "failed" ? "failed" : "cancelled";
          const updatedSubtasks = (curTask.subtasks || []).map((sub) =>
            sub.status === "running" || sub.status === "verifying"
              ? { ...sub, status: mappedTaskStatus }
              : sub
          );
          nextActiveTasks = {
            ...st.activeTasks,
            [p.sessionId]: {
              ...curTask,
              status: mappedTaskStatus,
              subtasks: updatedSubtasks,
            },
          };
        }
      }

      // 同步检查是否为某个父会话的子任务/子进程运行结束，立即同步内存状态
      let nextSubprocesses = st.subprocesses;
      let nextSubagents = st.subagents;
      if (p.status !== "running") {
        const mappedStatus =
          p.status === "done" ? "completed" : p.status === "failed" ? "failed" : "cancelled";
        for (const [pid, list] of Object.entries(st.subprocesses)) {
          if (list.some((s) => s.id === p.sessionId)) {
            nextSubprocesses = {
              ...nextSubprocesses,
              [pid]: list.map((s) => {
                if (s.id !== p.sessionId) return s;
                if (s.status === "completed" && mappedStatus === "cancelled") return s;
                return { ...s, status: mappedStatus };
              }),
            };
            break;
          }
        }
        for (const [pid, list] of Object.entries(st.subagents)) {
          if (list.some((s) => s.id === p.sessionId)) {
            nextSubagents = {
              ...nextSubagents,
              [pid]: list.map((s) => {
                if (s.id !== p.sessionId) return s;
                if (s.status === "completed" && mappedStatus === "cancelled") return s;
                return { ...s, status: mappedStatus };
              }),
            };
            break;
          }
        }

        // 若被中止的是父会话自身，将其下所有执行中/待推进的子任务在内存中同步置为 cancelled
        if (p.status === "cancelled" || p.status === "interrupted") {
          if (nextSubprocesses[p.sessionId]) {
            nextSubprocesses = {
              ...nextSubprocesses,
              [p.sessionId]: nextSubprocesses[p.sessionId].map((s) =>
                isSessionNonTerminal(s.status)
                  ? { ...s, status: "cancelled" }
                  : s
              ),
            };
          }
          if (nextSubagents[p.sessionId]) {
            nextSubagents = {
              ...nextSubagents,
              [p.sessionId]: nextSubagents[p.sessionId].map((s) =>
                isSessionNonTerminal(s.status)
                  ? { ...s, status: "cancelled" }
                  : s
              ),
            };
          }
        }
      }

      let effectiveRunStatus = p.status === "running" ? ("running" as const) : ("idle" as const);
      const activeTaskForSession = nextActiveTasks[p.sessionId];
      if (activeTaskForSession && (activeTaskForSession.status === "running" || activeTaskForSession.status === "planning" || activeTaskForSession.status === "waiting_subagents")) {
        // 守护进程治理：主对话与守护进程绑定，长任务处于活跃态（running/waiting_subagents）时，主状态保持 running
        effectiveRunStatus = "running" as const;
      }

      return {
        runStatus: { ...st.runStatus, [p.sessionId]: effectiveRunStatus },
        activeStepMap: nextActiveStepMap,
        lastRunOutcome: { ...st.lastRunOutcome, [p.sessionId]: p.status },
        sessions: st.sessions.map((s) => (s.id === p.sessionId ? { ...s, lastRunStatus: p.status } : s)),
        toolRetryStatus: nextRetry,
        activeTasks: nextActiveTasks,
        subprocesses: nextSubprocesses,
        subagents: nextSubagents,
      };
    });

    if (p.status !== "running") {
      void get().refreshSessions();
      for (const [pid, list] of Object.entries(get().subprocesses)) {
        if (list.some((s) => s.id === p.sessionId)) {
          void get().loadSubprocesses(pid);
          void get().loadSubagents(pid);
          break;
        }
      }
      void get().loadCurrentBoard(p.sessionId);
    }
  },

  onQueueUpdate(p) {
    set((st) => ({ queues: { ...st.queues, [p.sessionId]: p.items ?? [] } }));
  },

  onSessionUpdate(s) {
    if (s.status === "archived") {
      set((st) => ({
        sessions: st.sessions.filter((x) => x.id !== s.id),
        subagents: Object.fromEntries(
          Object.entries(st.subagents).map(([pid, list]) => [
            pid,
            list.filter((x) => x.id !== s.id),
          ])
        ),
        subprocesses: Object.fromEntries(
          Object.entries(st.subprocesses).map(([pid, list]) => [
            pid,
            list.filter((x) => x.id !== s.id),
          ])
        ),
      }));
      return;
    }
    set((st) => {
      // 若为子 Agent 会话，同步更新至 subagents 和 subprocesses 映射中，绝不可混入主会话列表 sessions
      let parentId = s.parentSessionId;
      if (!parentId) {
        for (const [pid, list] of Object.entries(st.subagents)) {
          if (list.some((x) => x.id === s.id)) {
            parentId = pid;
            break;
          }
        }
        if (!parentId) {
          for (const [pid, list] of Object.entries(st.subprocesses)) {
            if (list.some((x) => x.id === s.id)) {
              parentId = pid;
              break;
            }
          }
        }
      }

      if (parentId || s.sessionType === "subagent" || s.sessionType === "subprocess" || s.sessionType === "collaborator") {
        if (!parentId) return st;
        const existingSubagents = st.subagents[parentId] ?? [];
        const nextSubagents = existingSubagents.some((x) => x.id === s.id)
          ? existingSubagents.map((x) => (x.id === s.id ? { ...x, ...s } : x))
          : [...existingSubagents, s];

        const existingSubprocs = st.subprocesses[parentId] ?? [];
        const nextSubprocs = existingSubprocs.some((x) => x.id === s.id)
          ? existingSubprocs.map((x) => (x.id === s.id ? { ...x, ...s } : x))
          : [...existingSubprocs, s];

        const existingCollabs = st.collaborators[parentId] ?? [];
        const nextCollabs = existingCollabs.some((x) => x.id === s.id)
          ? existingCollabs.map((x) => (x.id === s.id ? { ...x, ...s } : x))
          : [...existingCollabs, s];

        return {
          subagents: { ...st.subagents, [parentId]: nextSubagents },
          subprocesses: { ...st.subprocesses, [parentId]: nextSubprocs },
          collaborators: { ...st.collaborators, [parentId]: nextCollabs },
        };
      }

      const idx = st.sessions.findIndex((x) => x.id === s.id);
      if (idx >= 0) {
        const next = st.sessions.slice();
        next[idx] = s;
        return { sessions: next };
      }
      return { sessions: [s, ...st.sessions] };
    });
  },

  async onSessionsChanged(p) {
    await get().refreshSessions();
    const deleted = p?.deleted;
    if (!deleted) return;
    // 被删的会话可能正展示在右侧（如从归档中心删除只读查看中的会话），
    // 后端各删除入口都会广播 sessions:changed {"deleted": id}，在此统一收尾
    set((st) => {
      const messages = { ...st.messages };
      const queues = { ...st.queues };
      const runStatus = { ...st.runStatus };
      const tempInfo = { ...st.tempInfo };
      const sessionDrafts = { ...st.sessionDrafts };
      delete messages[deleted];
      delete queues[deleted];
      delete runStatus[deleted];
      delete tempInfo[deleted];
      delete sessionDrafts[deleted];
      persistSessionDraftsImmediate(sessionDrafts);
      const nextSubagents: Record<string, Session[]> = {};
      for (const [pid, list] of Object.entries(st.subagents)) {
        nextSubagents[pid] = list.filter((s) => s.id !== deleted);
      }
      const nextCollaborators: Record<string, Session[]> = {};
      for (const [pid, list] of Object.entries(st.collaborators)) {
        nextCollaborators[pid] = list.filter((s) => s.id !== deleted);
      }
      const nextSubprocesses: Record<string, Session[]> = {};
      for (const [pid, list] of Object.entries(st.subprocesses)) {
        nextSubprocesses[pid] = list.filter((s) => s.id !== deleted);
      }

      return {
        messages,
        queues,
        runStatus,
        tempInfo,
        sessionDrafts,
        subagents: nextSubagents,
        collaborators: nextCollaborators,
        subprocesses: nextSubprocesses,
        activeSubagentId: st.activeSubagentId === deleted ? null : st.activeSubagentId,
        activeCollaboratorId: st.activeCollaboratorId === deleted ? null : st.activeCollaboratorId,
        activeSubprocessId: st.activeSubprocessId === deleted ? null : st.activeSubprocessId,
        editingMessage: st.editingMessage?.sessionId === deleted ? null : st.editingMessage,
        ...(st.currentId === deleted ? { currentId: null, readOnly: false } : {}),
      };
    });
    // 当前会话被删后落回一个可发送的空对话，而不是不可输入的空白态
    if (useStore.getState().currentId === null) {
      get().newDraft(get().currentProjectId);
    }
  },

  async onProjectsChanged() {
    await get().refreshProjects();
  },

  onTempUpdate(p) {
    set((st) => ({ tempInfo: { ...st.tempInfo, [p.sessionId]: p.info } }));
  },

  onGrowthProposed(item) {
    const sid = item.sessionId ?? "";
    set((st) => {
      const currentList = st.activeProposals[sid] ?? [];
      if (currentList.some((x) => x.id === item.id)) return st;
      return {
        activeProposals: {
          ...st.activeProposals,
          [sid]: [...currentList, item],
        },
        growths: [item, ...st.growths.filter((x) => x.id !== item.id)],
      };
    });
  },

  onGrowthStatus(p) {
    set((st) => ({
      growthStatus: {
        ...st.growthStatus,
        [p.sessionId]: { status: p.status, message: p.message ?? "" },
      },
    }));
  },

  onGrowthUpdated(item) {
    const sid = item.sessionId ?? "";
    set((st) => {
      const sidProposals = (st.activeProposals[sid] ?? []).map((x) => (x.id === item.id ? item : x));
      const nextGrowths = st.growths.map((x) => (x.id === item.id ? item : x));
      return {
        activeProposals: {
          ...st.activeProposals,
          [sid]: sidProposals,
        },
        growths: nextGrowths,
      };
    });
  },

  onGrowthDeleted(id) {
    set((st) => {
      const nextProposals: Record<string, GrowthItem[]> = {};
      for (const [k, v] of Object.entries(st.activeProposals)) {
        nextProposals[k] = v.filter((x) => x.id !== id);
      }
      return {
        activeProposals: nextProposals,
        growths: st.growths.filter((x) => x.id !== id),
      };
    });
  },

  onSopStatus(p) {
    set((st) => ({
      sopStatus: {
        ...st.sopStatus,
        [p.sessionId]: { status: p.status, command: p.command, output: p.output },
      },
    }));
    if (p.status === "passed") {
      get().pushToast(`交付前 SOP 自检通过 (${p.command})`, "success");
    } else if (p.status === "failed") {
      get().pushToast(`交付前 SOP 自检未通过 (${p.command})，Agent 正在自愈修复...`, "warning");
    }
  },

  dismissToolRetry(sessionId) {
    set((st) => {
      const nextRetry = { ...st.toolRetryStatus };
      if (nextRetry[sessionId]) {
        nextRetry[sessionId] = { ...nextRetry[sessionId], dismissed: true };
      }
      return { toolRetryStatus: nextRetry };
    });
  },

  onToolRetryGuidance(p) {
    const status = p.status ?? "retrying";
    const attempt = p.attempt ?? 1;
    const maxRetries = p.maxRetries ?? 2;
    set((st) => ({
      toolRetryStatus: {
        ...st.toolRetryStatus,
        [p.sessionId]: {
          toolName: p.toolName,
          attempt,
          maxRetries,
          status,
          error: p.error,
          message: p.message,
          dismissed: false,
        },
      },
    }));
    if (status === "retrying") {
      get().pushToast(`工具 ${p.toolName} 执行受阻，Agent 正在自省排查并重试 (${attempt}/${maxRetries})...`, "warning");
    } else if (status === "success") {
      get().pushToast(`工具 ${p.toolName} 自纠成功，已恢复执行`, "success");
    } else if (status === "failed") {
      get().pushToast(`工具 ${p.toolName} 自纠未果（已达重试上限）`, "error");
    }
  },

  /**
   * 【列表减负·2026-12-04】一次性拉取父会话下全部衍生子会话并按类型分桶。
   *
   * 原实现（selectSession 内）并发调用 loadCollaborators / loadSubprocesses /
   * loadSubagents 三条命令，各自 `state.db.lock()` 串行、且三路重复查询父子会话行。
   * 现改为单次 `list_child_sessions` 查询后在前端分桶，语义与三个 load* 完全一致：
   * - collaborators：sessionType === "collaborator"；
   * - subprocesses / subagents：sessionType ∈ {subprocess, subagent}（两者同源）；
   * - 仍保留「活跃分屏会话若不在新列表则关闭」与「消息懒加载」原语义。
   */
  async loadChildSessions(parentSessionId: string) {
    try {
      const list = await ipc.listChildSessions(parentSessionId);
      const collabs = list.filter((s) => s.sessionType === "collaborator");
      const subprocs = list.filter(
        (s) => s.sessionType === "subprocess" || s.sessionType === "subagent"
      );
      set((st) => ({
        collaborators: { ...st.collaborators, [parentSessionId]: collabs },
        // ⚠️ 严格保持原语义：`list_subagents` 后端查询**没有** session_type 过滤，
        // 返回父会话下全部衍生子会话（含 collaborator）。`subagents` 与 `subprocesses`
        // 两个 map 在后端 `onSessionUpdate` 中本就同源混写，故此处 subagents 用全量。
        subprocesses: { ...st.subprocesses, [parentSessionId]: subprocs },
        subagents: { ...st.subagents, [parentSessionId]: list },
      }));

      // 活跃分屏会话：仍存在则确保消息已加载（懒加载语义不变），不存在则关闭分屏
      const activeCollabId = get().activeCollaboratorId;
      if (activeCollabId) {
        if (collabs.some((s) => s.id === activeCollabId)) {
          if (!get().messages[activeCollabId]) {
            const msgs = await ipc.getMessages(activeCollabId, undefined, 200);
            set((st) => ({ messages: { ...st.messages, [activeCollabId]: normalizeMessageAttachments(msgs) } }));
          }
        } else {
          set({ activeCollaboratorId: null });
        }
      }
      const activeSubprocId = get().activeSubprocessId;
      if (activeSubprocId && !subprocs.some((s) => s.id === activeSubprocId)) {
        set({ activeSubprocessId: null });
      }
      const activeSubagentId = get().activeSubagentId;
      if (activeSubagentId && !subprocs.some((s) => s.id === activeSubagentId)) {
        set({ activeSubagentId: null });
      }
    } catch (e) {
      console.error("loadChildSessions error", e);
    }
  },

  async loadCollaborators(parentSessionId: string) {
    try {
      const list = await ipc.listCollaborators(parentSessionId);
      set((st) => ({
        collaborators: { ...st.collaborators, [parentSessionId]: list },
      }));
      const activeId = get().activeCollaboratorId;
      if (activeId) {
        if (list.some((s) => s.id === activeId)) {
          if (!get().messages[activeId]) {
            const msgs = await ipc.getMessages(activeId, undefined, 200);
            set((st) => ({
              messages: { ...st.messages, [activeId]: normalizeMessageAttachments(msgs) },
            }));
          }
        } else {
          set({ activeCollaboratorId: null });
        }
      }
    } catch (e) {
      console.error("loadCollaborators error", e);
    }
  },

  async loadSubprocesses(parentSessionId: string) {
    try {
      const list = await ipc.listSubprocesses(parentSessionId);
      set((st) => ({
        subprocesses: { ...st.subprocesses, [parentSessionId]: list },
      }));
    } catch (e) {
      console.error("loadSubprocesses error", e);
    }
  },

  setActiveSubprocessId(id: string | null) {
    set({ activeSubprocessId: id, activeCollaboratorId: null, activeSubagentId: id });
    if (id) {
      ipc.getSessionTurns(id, undefined, 2).then((page) => {
        const pageMessages = normalizeMessageAttachments(page.messages);
        set((st) => ({
          messages: {
            ...st.messages,
            [id]: mergeSessionMessages(st.messages[id], pageMessages, {
              isRunning: st.runStatus[id] === "running",
              activeMessageId: st.activeStepMap[id]?.messageId,
            }),
          },
          messagesLoaded: { ...st.messagesLoaded, [id]: true },
          hasMore: { ...st.hasMore, [id]: page.hasMore },
        }));
      }).catch((e) => {
        set((st) => ({ messagesLoaded: { ...st.messagesLoaded, [id]: true } }));
        get().pushToast(String(e));
      });
      void get().syncSessionActiveState(id);
    }
  },

  setActiveCollaboratorId(id: string | null) {
    set({ activeCollaboratorId: id, activeSubagentId: id, activeSubprocessId: null });
    if (id) {
      ipc.getSessionTurns(id, undefined, 2).then((page) => {
        const pageMessages = normalizeMessageAttachments(page.messages);
        set((st) => ({
          messages: {
            ...st.messages,
            [id]: mergeSessionMessages(st.messages[id], pageMessages, {
              isRunning: st.runStatus[id] === "running",
              activeMessageId: st.activeStepMap[id]?.messageId,
            }),
          },
          messagesLoaded: { ...st.messagesLoaded, [id]: true },
          hasMore: { ...st.hasMore, [id]: page.hasMore },
        }));
      }).catch((e) => {
        set((st) => ({ messagesLoaded: { ...st.messagesLoaded, [id]: true } }));
        get().pushToast(String(e));
      });
      void get().syncSessionActiveState(id);
    }
  },

  setShowCreateCollaboratorModal(open: boolean) {
    set({ showCreateCollaboratorModal: open });
  },

  setShowEditCollaboratorModal(open: boolean) {
    set({ showEditCollaboratorModal: open });
  },

  setEditingCollaboratorId(id: string | null) {
    set({ editingCollaboratorId: id, showEditCollaboratorModal: id !== null });
  },

  setEditingMessage(target: EditingMessageTarget | null) {
    set({ editingMessage: target });
  },

  async turnRevertAndEdit(messageId: string, force?: boolean) {
    const st = get();
    try {
      const res = await ipc.revertMessageTurn(messageId, force);
      if (!res.success && res.hasConflict && !force) {
        const proceed = window.confirm(`${res.message}\n\n是否强制覆盖撤回本轮对话与所有代码修改？`);
        if (proceed) {
          return await get().turnRevertAndEdit(messageId, true);
        }
        return;
      }
      if (!res.success) {
        st.pushToast(res.message || "撤回失败", "error");
        return;
      }

      const activeSessionId = st.currentId;
      if (activeSessionId) {
        const msgs = st.messages[activeSessionId] ?? [];
        const targetIdx = msgs.findIndex((m) => m.id === messageId);
        let userMsg: Message | undefined;

        if (targetIdx >= 0) {
          const targetMsg = msgs[targetIdx];
          if (targetMsg.role === "user") {
            userMsg = targetMsg;
          } else {
            if (targetMsg.runId) {
              userMsg = msgs.find((m) => m.runId === targetMsg.runId && m.role === "user");
            }
            if (!userMsg) {
              for (let i = targetIdx; i >= 0; i--) {
                if (msgs[i].role === "user") {
                  userMsg = msgs[i];
                  break;
                }
              }
            }
          }
        }

        if (userMsg) {
          st.setEditingMessage({
            messageId: userMsg.id,
            sessionId: activeSessionId,
            text: userMsg.content || "",
            attachments: userMsg.attachments || [],
          });
        }

        await st.reloadMessages(activeSessionId);
      }
      st.triggerPlansRefresh();
      st.pushToast("已撤回本轮对话并带入编辑框");
    } catch (err: any) {
      st.pushToast(String(err) || "撤回失败", "error");
    }
  },

  async turnReapply(messageId: string, force?: boolean) {
    const st = get();
    try {
      const res = await ipc.reapplyMessageTurn(messageId, force);
      if (!res.success && res.hasConflict && !force) {
        const proceed = window.confirm(`${res.message}\n\n是否强制覆盖重新应用本轮修改？`);
        if (proceed) {
          return await get().turnReapply(messageId, true);
        }
        return;
      }
      if (!res.success) {
        st.pushToast(res.message || "重新应用失败", "error");
        return;
      }

      if (st.editingMessage) {
        st.setEditingMessage(null);
      }

      const activeSessionId = st.currentId;
      if (activeSessionId) {
        await st.reloadMessages(activeSessionId);
      }
      st.triggerPlansRefresh();
      st.pushToast("已重新应用本轮对话");
    } catch (err: any) {
      st.pushToast(String(err) || "重新应用失败", "error");
    }
  },

  async revertToMessage(messageId: string, force?: boolean) {
    const st = get();
    try {
      const res = await ipc.revertToMessage(messageId, force);
      if (!res.success && res.hasConflict && !force) {
        const proceed = window.confirm(`${res.message}\n\n是否强制覆盖撤回对话与所有后续代码修改？`);
        if (proceed) {
          return await get().revertToMessage(messageId, true);
        }
        return;
      }
      if (!res.success) {
        st.pushToast(res.message || "撤回失败", "error");
        return;
      }

      const activeSessionId = st.currentId;
      if (activeSessionId) {
        const msgs = st.messages[activeSessionId] ?? [];
        const targetMsg = msgs.find((m) => m.id === messageId);
        let userMsg: Message | undefined;

        if (targetMsg?.role === "user") {
          userMsg = targetMsg;
        } else {
          const targetIdx = msgs.findIndex((m) => m.id === messageId);
          for (let i = targetIdx; i >= 0; i--) {
            if (msgs[i].role === "user") {
              userMsg = msgs[i];
              break;
            }
          }
        }

        if (userMsg) {
          st.setEditingMessage({
            messageId: userMsg.id,
            sessionId: activeSessionId,
            text: userMsg.content || "",
            attachments: userMsg.attachments || [],
          });
        }

        await st.reloadMessages(activeSessionId);
      }
      st.triggerPlansRefresh();
      st.pushToast("已撤回对话到此处并带入输入框");
    } catch (err: any) {
      st.pushToast(String(err) || "撤回失败", "error");
    }
  },

  async reapplyFromMessage(messageId: string, force?: boolean) {
    const st = get();
    try {
      const res = await ipc.reapplyFromMessage(messageId, force);
      if (!res.success && res.hasConflict && !force) {
        const proceed = window.confirm(`${res.message}\n\n是否强制覆盖重新应用后续修改？`);
        if (proceed) {
          return await get().reapplyFromMessage(messageId, true);
        }
        return;
      }
      if (!res.success) {
        st.pushToast(res.message || "重新应用失败", "error");
        return;
      }

      if (st.editingMessage) {
        st.setEditingMessage(null);
      }

      const activeSessionId = st.currentId;
      if (activeSessionId) {
        await st.reloadMessages(activeSessionId);
      }
      st.triggerPlansRefresh();
      st.pushToast("已重新应用对话至最新状态");
    } catch (err: any) {
      st.pushToast(String(err) || "重新应用失败", "error");
    }
  },

  async purgeWithdrawn(sessionId: string) {
    const st = get();
    try {
      const res = await ipc.purgeWithdrawnMessages(sessionId);
      if (st.editingMessage) {
        st.setEditingMessage(null);
      }
      await st.reloadMessages(sessionId);
      st.triggerPlansRefresh();
      const total =
        res.deletedMessages +
        res.deletedToolEvents +
        res.deletedSnapshots +
        res.deletedRuns +
        res.deletedBlobs;
      st.pushToast(
        total > 0
          ? `已删除 ${res.deletedMessages} 条对话及 ${total - res.deletedMessages} 项关联记录/文件`
          : "没有可删除的已撤回内容"
      );
    } catch (err: any) {
      st.pushToast(String(err) || "删除已撤回内容失败", "error");
    }
  },

  openModelMatrixModal(sessionId) {
    set({ showModelMatrixModal: true, modelMatrixSessionId: sessionId ?? get().currentId ?? null });
  },

  closeModelMatrixModal() {
    set({ showModelMatrixModal: false, modelMatrixSessionId: null });
  },

  async setSessionModels(input) {
    try {
      const updated = await ipc.setSessionModels(input);
      get().onSessionUpdate(updated);
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => (c.id === updated.id ? updated : c));
        }
        return { collaborators: nextCollabs };
      });
      get().pushToast(`模型能力配置已生效`);
      return true;
    } catch (e) {
      get().pushToast(`更新模型配置失败: ${e}`);
      return false;
    }
  },

  async updateCollaborator(input) {
    try {
      const updated = await ipc.updateCollaborator(input);
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => (c.id === updated.id ? updated : c));
        }
        return {
          collaborators: nextCollabs,
          showEditCollaboratorModal: false,
          editingCollaboratorId: null,
        };
      });
      get().pushToast(`协作者「${updated.title}」配置已更新`);
      return updated;
    } catch (e) {
      get().pushToast(`更新协作者失败: ${e}`);
      return null;
    }
  },

  async createCollaborator(input) {
    try {
      let parentId = input.parentSessionId;
      if (!parentId || parentId === DRAFT_ID) {
        // 新对话尚未保存：先创建一个默认的主对话，设置为主进程和统筹协调者
        const st = get();
        const draft = st.draft;
        const newSession = await ipc.createSession({
          workspacePath: draft?.workspacePath || undefined,
          // 纯对话（draft 存在但 projectId 已清空）绝不回退到 currentProjectId，
          // 否则残留项目归属会污染落库结果，纯对话被错误归入原项目组
          projectId: draft ? draft.projectId || undefined : st.currentProjectId || undefined,
          title: "主进程与统筹协调者",
          accessMode: draft?.accessMode || undefined,
          contextTokenLimit: draft?.contextTokenLimit || undefined,
          temp: draft?.temp || undefined,
          providerId: draft?.providerId || undefined,
          modelId: draft?.modelId || undefined,
          imageProviderId: draft?.imageProviderId || undefined,
          imageModelId: draft?.imageModelId || undefined,
          visionProviderId: draft?.visionProviderId || undefined,
          visionModelId: draft?.visionModelId || undefined,
          decisionProviderId: draft?.decisionProviderId || undefined,
          decisionModelId: draft?.decisionModelId || undefined,
          reasoningEffort: draft?.reasoningEffort || undefined,
        });
        st.onSessionUpdate(newSession);
        await st.selectSession(newSession.id);
        parentId = newSession.id;
        input.parentSessionId = parentId;
      }
      const created = await ipc.createCollaborator(input);
      set((st) => {
        const existing = st.collaborators[parentId] ?? [];
        const nextList = [created, ...existing.filter((s) => s.id !== created.id)];
        return {
          collaborators: { ...st.collaborators, [parentId]: nextList },
          activeCollaboratorId: created.id,
          activeSubagentId: created.id,
          showCreateCollaboratorModal: false,
        };
      });
      get().pushToast(`协作者「${created.title}」已创建并进入就绪状态`);
      void get().syncSessionActiveState(created.id);
      return created;
    } catch (e) {
      get().pushToast(`创建协作者失败: ${e}`);
      return null;
    }
  },

  async deleteCollaborator(collaboratorId: string) {
    try {
      await ipc.deleteSubagent(collaboratorId);
      set((st) => {
        const nextCollaborators: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollaborators[pid] = list.filter((s) => s.id !== collaboratorId);
        }
        const nextSubagents: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.subagents)) {
          nextSubagents[pid] = list.filter((s) => s.id !== collaboratorId);
        }
        const nextSubprocesses: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.subprocesses)) {
          nextSubprocesses[pid] = list.filter((s) => s.id !== collaboratorId);
        }
        const messages = { ...st.messages };
        delete messages[collaboratorId];
        return {
          collaborators: nextCollaborators,
          subagents: nextSubagents,
          subprocesses: nextSubprocesses,
          messages,
          activeCollaboratorId: st.activeCollaboratorId === collaboratorId ? null : st.activeCollaboratorId,
          activeSubagentId: st.activeSubagentId === collaboratorId ? null : st.activeSubagentId,
          activeSubprocessId: st.activeSubprocessId === collaboratorId ? null : st.activeSubprocessId,
        };
      });
      get().pushToast("已移除协作者", "success");
    } catch (e) {
      get().pushToast(`移除协作者失败: ${e}`, "error");
    }
  },

  async setCollaboratorAutoReport(collaboratorId: string, autoReport: boolean) {
    try {
      await ipc.setCollaboratorAutoReport(collaboratorId, autoReport);
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => (c.id === collaboratorId ? { ...c, autoReport } : c));
        }
        return { collaborators: nextCollabs };
      });
      get().pushToast(autoReport ? "已开启任务完成自动汇报" : "已切换为手动汇报模式");
    } catch (e) {
      get().pushToast(`修改汇报设置失败: ${e}`);
    }
  },

  async reportCollaboratorIncrement(collaboratorId: string) {
    try {
      const res = await ipc.reportCollaboratorIncrement(collaboratorId);
      get().pushToast(res || "已向主会话提交增量汇报");
    } catch (e) {
      get().pushToast(`增量汇报失败: ${e}`);
    }
  },

  async onCollaboratorsChanged(p) {
    const pid = p?.parentSessionId || p?.parentId;
    if (pid) {
      await get().loadCollaborators(pid);
    }
  },

  onCollaboratorUpdate(p) {
    if (p?.id) {
      const updated = p as Session;
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => (c.id === updated.id ? { ...c, ...updated } : c));
        }
        return { collaborators: nextCollabs };
      });
      return;
    }
    const cid = p?.collaboratorId || p?.subagentId;
    const status = p?.status;
    if (cid && status) {
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => {
            if (c.id !== cid) return c;
            if (c.status === "completed" && status === "cancelled") return c;
            return { ...c, status };
          });
        }
        return {
          collaborators: nextCollabs,
          runStatus: {
            ...st.runStatus,
            [cid]: status === "running" ? "running" : "idle",
          },
        };
      });
    }
  },

  onCollaboratorCreated(collab) {
    const pid = collab.parentSessionId;
    if (!pid) return;
    set((st) => {
      const existing = st.collaborators[pid] ?? [];
      if (existing.some((c) => c.id === collab.id)) return st;
      return {
        collaborators: { ...st.collaborators, [pid]: [collab, ...existing] },
      };
    });
  },

  onCollaboratorReported(p) {
    const cid = p?.collaboratorId;
    const lastId = p?.lastReportedMsgId;
    if (cid && lastId) {
      set((st) => {
        const nextCollabs: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollabs[pid] = list.map((c) => (c.id === cid ? { ...c, lastReportedMsgId: lastId } : c));
        }
        return { collaborators: nextCollabs };
      });
    }
  },

  async loadSubagents(parentSessionId: string) {
    try {
      const list = await ipc.listSubagents(parentSessionId);
      set((st) => ({
        subagents: { ...st.subagents, [parentSessionId]: list },
      }));
      const activeId = get().activeSubagentId;
      if (activeId && list.some((s) => s.id === activeId)) {
        if (!get().messages[activeId]) {
          const msgs = await ipc.getMessages(activeId, undefined, 200);
          set((st) => ({
            messages: { ...st.messages, [activeId]: normalizeMessageAttachments(msgs) },
          }));
        }
      }
    } catch (e) {
      console.error("loadSubagents error", e);
    }
  },

  setActiveSubagentId(id: string | null) {
    set({ activeSubagentId: id });
    if (id) {
      ipc.getSessionTurns(id, undefined, 2).then((page) => {
        const pageMessages = normalizeMessageAttachments(page.messages);
        set((st) => ({
          messages: {
            ...st.messages,
            [id]: mergeSessionMessages(st.messages[id], pageMessages, {
              isRunning: st.runStatus[id] === "running",
              activeMessageId: st.activeStepMap[id]?.messageId,
            }),
          },
          messagesLoaded: { ...st.messagesLoaded, [id]: true },
          hasMore: { ...st.hasMore, [id]: page.hasMore },
        }));
      }).catch((e) => get().pushToast(String(e)));
      void get().syncSessionActiveState(id);
    }
  },

  setSubagentPanelWidth(width: number) {
    const minAllowed = SUBAGENT_MIN_PANEL_WIDTH;
    const maxAllowed = Math.max(minAllowed, window.innerWidth - 240 - MAIN_PANEL_MIN_WIDTH);
    const clamped = Math.max(minAllowed, Math.min(width, maxAllowed));
    localStorage.setItem(SUBAGENT_WIDTH_KEY, String(clamped));
    set({ subagentPanelWidth: clamped });
  },

  setShowCreateSubagentModal(open: boolean) {
    set({ showCreateSubagentModal: open });
  },

  async createSubagent(input) {
    try {
      const created = await ipc.spawnSubagent(input);
      set((st) => {
        const existing = st.subagents[input.parentSessionId] ?? [];
        const nextList = [created, ...existing.filter((s) => s.id !== created.id)];
        return {
          subagents: { ...st.subagents, [input.parentSessionId]: nextList },
          activeSubagentId: created.id,
          showCreateSubagentModal: false,
        };
      });
      get().pushToast(`子 Agent「${created.title}」已创建并开始运行`);
      void get().syncSessionActiveState(created.id);
      return created;
    } catch (e) {
      get().pushToast(`创建子 Agent 失败: ${e}`);
      return null;
    }
  },

  async stopSubagent(subagentId: string) {
    try {
      set((st) => ({
        runStatus: { ...st.runStatus, [subagentId]: "idle" },
      }));
      await ipc.stopSubagent(subagentId);
      get().pushToast("已停止子 Agent");
    } catch (e) {
      get().pushToast(`停止子 Agent 失败: ${e}`);
    }
  },

  async restartSubagent(subagentId: string) {
    try {
      set((st) => ({
        runStatus: { ...st.runStatus, [subagentId]: "running" },
      }));
      await ipc.restartSubagent(subagentId);
      const isCollab = Object.values(get().collaborators).some((arr) => arr.some((c) => c.id === subagentId));
      get().pushToast(isCollab ? "协作者已启用" : "子任务已启动");
      void get().syncSessionActiveState(subagentId);
    } catch (e) {
      get().pushToast(`启动失败: ${e}`);
    }
  },

  async restartAllSubagents(parentSessionId: string) {
    try {
      await ipc.restartAllSubagents(parentSessionId);
      get().pushToast("已发起所有子任务重启");
      const subs = [
        ...(get().subagents[parentSessionId] ?? []),
        ...(get().subprocesses[parentSessionId] ?? []),
      ];
      const seen = new Set<string>();
      for (const s of subs) {
        if (!seen.has(s.id)) {
          seen.add(s.id);
          void get().syncSessionActiveState(s.id);
        }
      }
    } catch (e) {
      get().pushToast(`批量重启子任务失败: ${e}`);
    }
  },

  async deleteSubagent(subagentId: string) {
    try {
      await ipc.deleteSubagent(subagentId);
      set((st) => {
        const nextSubagents: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.subagents)) {
          nextSubagents[pid] = list.filter((s) => s.id !== subagentId);
        }
        const nextCollaborators: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.collaborators)) {
          nextCollaborators[pid] = list.filter((s) => s.id !== subagentId);
        }
        const nextSubprocesses: Record<string, Session[]> = {};
        for (const [pid, list] of Object.entries(st.subprocesses)) {
          nextSubprocesses[pid] = list.filter((s) => s.id !== subagentId);
        }
        const messages = { ...st.messages };
        delete messages[subagentId];
        return {
          subagents: nextSubagents,
          collaborators: nextCollaborators,
          subprocesses: nextSubprocesses,
          messages,
          activeSubagentId: st.activeSubagentId === subagentId ? null : st.activeSubagentId,
          activeCollaboratorId: st.activeCollaboratorId === subagentId ? null : st.activeCollaboratorId,
          activeSubprocessId: st.activeSubprocessId === subagentId ? null : st.activeSubprocessId,
        };
      });
      get().pushToast("已删除", "success");
    } catch (e) {
      get().pushToast(`删除失败: ${e}`, "error");
    }
  },

  async reportSubagentToParent(subagentId: string) {
    try {
      const res = await ipc.reportSubagentToParent(subagentId);
      get().pushToast(res || "已向主 Agent 提交成果汇报");
    } catch (e) {
      get().pushToast(`汇报失败: ${e}`);
    }
  },

  async onSubagentsChanged(p) {
    const pid = p?.parentSessionId || p?.parentId;
    if (pid) {
      await Promise.all([get().loadSubagents(pid), get().loadSubprocesses(pid)]);
    }
  },

  onSubagentCreated(subagent) {
    const pid = subagent.parentSessionId || (subagent as any).parentId;
    if (!pid) return;
    set((st) => {
      const existing = st.subagents[pid] ?? [];
      const nextSubs = existing.some((s) => s.id === subagent.id)
        ? existing.map((s) => (s.id === subagent.id ? { ...s, ...subagent } : s))
        : [subagent, ...existing];

      const existingProcs = st.subprocesses[pid] ?? [];
      const nextProcs = existingProcs.some((s) => s.id === subagent.id)
        ? existingProcs.map((s) => (s.id === subagent.id ? { ...s, ...subagent } : s))
        : [subagent, ...existingProcs];

      return {
        subagents: { ...st.subagents, [pid]: nextSubs },
        subprocesses: { ...st.subprocesses, [pid]: nextProcs },
      };
    });
  },

  onSubprocessUpdate(payload) {
    const pid = payload?.parentSessionId || payload?.parentId;
    const sid = payload?.subprocessId || payload?.subagentId || payload?.id;
    if (!sid) return;

    let targetPid = pid;
    if (!targetPid) {
      const st = get();
      for (const [p, list] of Object.entries(st.subprocesses)) {
        if (list.some((s) => s.id === sid)) {
          targetPid = p;
          break;
        }
      }
      if (!targetPid) {
        for (const [p, list] of Object.entries(st.subagents)) {
          if (list.some((s) => s.id === sid)) {
            targetPid = p;
            break;
          }
        }
      }
    }

    if (payload.status) {
      set((st) => ({
        runStatus: {
          ...st.runStatus,
          [sid]: payload.status === "running" ? "running" : "idle",
        },
        subprocesses: targetPid
          ? {
              ...st.subprocesses,
              [targetPid]: (st.subprocesses[targetPid] ?? []).map((s) => {
                if (s.id !== sid) return s;
                if (s.status === "completed" && payload.status === "cancelled") return s;
                return { ...s, status: payload.status };
              }),
            }
          : st.subprocesses,
        subagents: targetPid
          ? {
              ...st.subagents,
              [targetPid]: (st.subagents[targetPid] ?? []).map((s) => {
                if (s.id !== sid) return s;
                if (s.status === "completed" && payload.status === "cancelled") return s;
                return { ...s, status: payload.status };
              }),
            }
          : st.subagents,
      }));
    }
    if (targetPid) {
      void get().loadSubprocesses(targetPid);
      void get().loadSubagents(targetPid);
    }
  },

  onSubagentUpdate(payload) {
    get().onSubprocessUpdate(payload);
  },

  async startLongTask(sessionId, goal, maxBudgetTokens) {
    try {
      const task = await ipc.startLongTask(sessionId, goal, maxBudgetTokens);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [sessionId]: task },
      }));
      get().pushToast(`长任务已启动: ${goal}`, "info");
      return task;
    } catch (e: any) {
      get().pushToast(`启动长任务失败: ${e}`, "error");
      return null;
    }
  },

  async pauseLongTask(taskId) {
    try {
      const cur = get().currentId;
      if (cur) {
        set((st) => {
          const existing = st.activeTasks[cur];
          const updatedTask = existing
            ? {
                ...existing,
                status: "paused" as const,
                subtasks: (existing.subtasks || []).map((s) =>
                  s.status === "running" || s.status === "in_progress" || s.status === "verifying"
                    ? { ...s, status: "paused" }
                    : s
                ),
              }
            : undefined;

          const updatedSubprocesses = { ...st.subprocesses };
          const updatedSubagents = { ...st.subagents };
          const nextRunStatus = { ...st.runStatus, [cur]: "idle" as const };

          if (updatedSubprocesses[cur]) {
            updatedSubprocesses[cur] = updatedSubprocesses[cur].map((p) => {
              if (isSessionNonTerminal(p.status)) {
                nextRunStatus[p.id] = "idle";
                return { ...p, status: "paused" };
              }
              return p;
            });
          }
          if (updatedSubagents[cur]) {
            updatedSubagents[cur] = updatedSubagents[cur].map((a) => {
              if (isSessionNonTerminal(a.status)) {
                nextRunStatus[a.id] = "idle";
                return { ...a, status: "paused" };
              }
              return a;
            });
          }

          return {
            runStatus: nextRunStatus,
            lastRunOutcome: { ...st.lastRunOutcome, [cur]: "idle" },
            activeTasks: updatedTask ? { ...st.activeTasks, [cur]: updatedTask } : st.activeTasks,
            subprocesses: updatedSubprocesses,
            subagents: updatedSubagents,
          };
        });
      }
      await ipc.pauseLongTask(taskId);
      get().pushToast("长任务已暂停", "warning");
    } catch (e: any) {
      get().pushToast(`暂停长任务失败: ${e}`, "error");
    }
  },

  async resumeLongTask(taskId) {
    try {
      const cur = get().currentId;
      if (cur) {
        set((st) => {
          const existing = st.activeTasks[cur];
          const updatedTask = existing
            ? { ...existing, status: "running" as const }
            : undefined;
          return {
            runStatus: { ...st.runStatus, [cur]: "running" },
            activeTasks: updatedTask ? { ...st.activeTasks, [cur]: updatedTask } : st.activeTasks,
          };
        });
      }
      const task = await ipc.resumeLongTask(taskId);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [task.sessionId]: task },
      }));
      get().pushToast("长任务已恢复继续推进", "info");
      return task;
    } catch (e: any) {
      get().pushToast(`恢复长任务失败: ${e}`, "error");
      return null;
    }
  },

  async cancelLongTask(taskId) {
    try {
      await ipc.cancelLongTask(taskId);
      const cur = get().currentId;
      if (cur) {
        set((st) => {
          const nextRunStatus = { ...st.runStatus, [cur]: "idle" as const };
          const cancelSession = (s: Session) => (s.status === "completed" ? s : { ...s, status: "cancelled" });
          const procs = st.subprocesses[cur] ?? [];
          const ags = st.subagents[cur] ?? [];
          for (const c of [...procs, ...ags]) {
            if (c.status !== "completed") {
              nextRunStatus[c.id] = "idle";
            }
          }
          return {
            runStatus: nextRunStatus,
            lastRunOutcome: { ...st.lastRunOutcome, [cur]: "cancelled" },
            subprocesses: procs.length > 0 ? { ...st.subprocesses, [cur]: procs.map(cancelSession) } : st.subprocesses,
            subagents: ags.length > 0 ? { ...st.subagents, [cur]: ags.map(cancelSession) } : st.subagents,
          };
        });
      }
      get().pushToast("长任务已终止", "info");
    } catch (e: any) {
      get().pushToast(`终止长任务失败: ${e}`, "error");
    }
  },

  async completeLongTask(taskId, summary, evidence) {
    try {
      const task = await ipc.completeLongTask(taskId, summary, evidence);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [task.sessionId]: task },
      }));
      get().pushToast("长任务已结案并标记完成", "success");
      return task;
    } catch (e: any) {
      get().pushToast(`完成长任务失败: ${e}`, "error");
      return null;
    }
  },

  async fetchActiveTask(sessionId) {
    try {
      const task = await ipc.getActiveTask(sessionId);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [sessionId]: task },
      }));
      if (task) {
        void get().fetchTaskCheckpoints(task.id);
      }
      return task;
    } catch {
      return null;
    }
  },

  async fetchTaskCheckpoints(taskId) {
    try {
      const list = await ipc.listTaskCheckpoints(taskId);
      set((st) => ({
        taskCheckpoints: { ...st.taskCheckpoints, [taskId]: list },
      }));
      return list;
    } catch {
      return [];
    }
  },

  async rollbackToCheckpoint(checkpointId) {
    try {
      const task = await ipc.rollbackToCheckpoint(checkpointId);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [task.sessionId]: task },
      }));
      // 重新获取该任务的检查点列表
      void get().fetchTaskCheckpoints(task.id);
      get().pushToast("已成功回退到指定历史检查点", "info");
      return task;
    } catch (e: any) {
      get().pushToast(`回退快照失败: ${e}`, "error");
      return null;
    }
  },

  async updateTaskSubtasks(taskId, subtasks) {
    try {
      const task = await ipc.updateTaskSubtasks(taskId, subtasks);
      set((st) => ({
        activeTasks: { ...st.activeTasks, [task.sessionId]: task },
      }));
      get().pushToast("子任务路线图已更新", "info");
      return task;
    } catch (e: any) {
      get().pushToast(`更新子任务失败: ${e}`, "error");
      return null;
    }
  },

  onTaskUpdate(task) {
    set((st) => {
      const isTaskActive = task.status === "running" || task.status === "planning" || task.status === "waiting_subagents";
      const nextRunStatus = isTaskActive
        ? { ...st.runStatus, [task.sessionId]: "running" as const }
        : (task.status === "completed" || task.status === "paused" || task.status === "cancelled" || task.status === "failed")
        ? { ...st.runStatus, [task.sessionId]: "idle" as const }
        : st.runStatus;

      return {
        activeTasks: { ...st.activeTasks, [task.sessionId]: task },
        runStatus: nextRunStatus,
      };
    });
  },

  onWaitHeartbeat(ev) {
    set((st) => {
      const curTask = st.activeTasks[ev.parentSessionId];
      const nextTasks = curTask && curTask.status === "running"
        ? {
            ...st.activeTasks,
            [ev.parentSessionId]: {
              ...curTask,
              status: "waiting_subagents" as const,
            },
          }
        : st.activeTasks;

      return {
        activeTasks: nextTasks,
        subagentsWaitHeartbeat: {
          ...st.subagentsWaitHeartbeat,
          [ev.parentSessionId]: ev,
        },
      };
    });
  },

  onTaskCheckpoint(checkpoint) {
    set((st) => {
      const prev = st.taskCheckpoints[checkpoint.taskId] ?? [];
      const exists = prev.some((c) => c.id === checkpoint.id);
      return {
        taskCheckpoints: {
          ...st.taskCheckpoints,
          [checkpoint.taskId]: exists
            ? prev.map((c) => (c.id === checkpoint.id ? checkpoint : c))
            : [...prev, checkpoint],
        },
      };
    });
  },

  onIntentAlignment(ev: IntentAlignmentEvent) {
    if (!ev || !ev.sessionId) return;
    set((st) => ({
      intentAlignments: {
        ...st.intentAlignments,
        [ev.sessionId]: ev,
        ...(ev.runId ? { [ev.runId]: ev } : {}),
      },
    }));
  },

  onIntentInterventionRequired(req: IntentInterventionRequest) {
    set({ pendingIntentIntervention: req });
  },

  async respondIntentIntervention(action: "adopt" | "adopt_plan_1" | "adopt_plan_2" | "hint" | "skip", hint?: string, interventionId?: string) {
    const cur = get().pendingIntentIntervention;
    const targetId = interventionId || cur?.id;
    if (!targetId) return;
    try {
      await ipc.respondIntentIntervention(targetId, action, hint);
      set({ pendingIntentIntervention: null });
    } catch (e) {
      get().pushToast(`回应干预请求失败: ${e}`);
    }
  },

  clearIntentAlignment(sessionId: string) {
    set((st) => {
      const copy = { ...st.intentAlignments };
      delete copy[sessionId];
      return { intentAlignments: copy };
    });
  },

  onError(p) {
    get().pushToast(`[${p.kind}] ${p.message}`);
  },
}));

export function currentSession(s: Store): Session | null {
  if (!s.currentId || s.currentId === DRAFT_ID) return null;
  return s.sessions.find((x) => x.id === s.currentId) ?? null;
}

const EMPTY_MESSAGES: Message[] = Object.freeze([]) as unknown as Message[];
const EMPTY_QUEUED: QueuedItem[] = Object.freeze([]) as unknown as QueuedItem[];

export function currentMessages(s: Store): Message[] {
  if (!s.currentId) return EMPTY_MESSAGES;
  const list = s.messages[s.currentId];
  if (!list || list.length === 0) return EMPTY_MESSAGES;
  return list;
}

export function currentQueue(s: Store): QueuedItem[] {
  if (!s.currentId) return EMPTY_QUEUED;
  return s.queues[s.currentId] ?? EMPTY_QUEUED;
}
