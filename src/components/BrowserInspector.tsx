import { useEffect, useState, useRef } from "react";
import { ipc } from "../ipc";
import type { BrowserPanelApi } from "../browser-panel/types";
import { BrowserJournalPanel } from "./BrowserJournalPanel";
import type { BrowserDebugState, InteractiveElement, FocusedElementInfo } from "../types";
import {
  Globe,
  X,
  RefreshCw,
  Camera,
  Trash2,
  Monitor,
  MousePointer,
  AlertTriangle,
  AlertCircle,
  Bug,
  Activity,
  Terminal,
  Search,
  ExternalLink,
  Send,
  Loader2,
  List,
  Maximize2,
  Settings,
  ChevronDown,
  ChevronUp,
  FileText,
  MoreHorizontal,
} from "./Icons";

type ActiveTab = "view" | "elements" | "data" | "console" | "network" | "journal";

/**
 * 给 IPC Promise 加超时兜底。
 *
 * 【2026-12-02 为什么必须有】后端 `browser_capture_screenshot` / `get_browser_debug_state`
 * 一旦因 CDP 挂起、浏览器进程卡死而不 resolve 也不 reject，前端 await 会永久悬停，
 * 导致 fetchState 的 finally 永不执行 → loading 永久 true → 刷新按钮被 disabled 永久置灰，
 * 表现为「点刷新永远没反应」。加超时后一定能走到 finally。
 */
function withTimeout<T>(p: Promise<T>, ms: number, label: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(
      () =>
        reject(
          new Error(
            `${label}超时（${Math.round(ms / 1000)}s 无响应）。可能是浏览器进程已卡死，可点「关闭浏览器」后重新导航。`,
          ),
        ),
      ms,
    );
    p.then(
      (v) => {
        window.clearTimeout(timer);
        resolve(v);
      },
      (e) => {
        window.clearTimeout(timer);
        reject(e);
      },
    );
  });
}

/* ============================================================================
 * 【2026-12-14 定格可见化】
 *
 * 背景（用户实测反馈）：浏览器弹窗在多轮对话后会**悄悄定格**在最后一帧。
 * 根因是下方 doFetchState 的静默失败分支既不清画面也不提示，于是「刚更新的画面」
 * 与「十分钟前的旧图」在界面上长得一模一样，用户完全无法判断。
 *
 * 🚨 设计红线（用户明确要求）：
 *   · 不新增任何周期性 IPC / CDP 请求；
 *   · 不引入「定时自检」——多 tab 场景下那会让无关页面也被刷新；
 *   · 既有语义不变：仍然只有「当前激活 tab」每 2.5s 轮询一次。
 * 因此下面只有一个**纯本地时钟**，只驱动「N 秒前」文案的重新渲染。
 * ========================================================================== */
const STALE_WARN_MS = 8_000;
const STALE_FROZEN_MS = 15_000;

/**
 * 纯本地时钟 tick：只为刷新「N 秒前」这类文案，绝不发起任何请求。
 *
 * `enabled=false` 时**不启动定时器** —— 没有画面可展示时不必每秒重渲染。
 * 刻意留在各叶子组件内部（而不是提升到 BrowserInspector 根）：
 * 叶片 setState 只重渲染自己，而根组件 setState 会重渲染整个面板
 * （含可能长达数百行的元素清单），每秒一次是明显的性能浪费。
 */
function useNowTicker(enabled: boolean, intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!enabled) return;
    // 重新启用时立刻对齐一次，避免用到停摆期间的陈旧值
    setNow(Date.now());
    const t = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(t);
  }, [enabled, intervalMs]);
  return now;
}

/**
 * 顶栏新鲜度徽标：把「已连接」这个永远在闪绿点的假象，换成真实的画面年龄。
 * 三档：正常（绿）/ 更新滞后（黄）/ 画面定格（红 + 一键抢救）。
 */
function FreshnessChip({
  hasState,
  lastSuccessAt,
  lastError,
  rescuing,
  onRescue,
}: {
  hasState: boolean;
  lastSuccessAt: number | null;
  lastError: string | null;
  rescuing: boolean;
  onRescue: () => void;
}) {
  const now = useNowTicker(hasState);
  const age = lastSuccessAt === null ? null : Math.max(0, now - lastSuccessAt);
  const ageText = age === null ? "" : age < 1000 ? "刚刚" : `${Math.floor(age / 1000)}s 前`;

  if (!hasState) {
    return (
      <span
        className="text-[11px] font-semibold text-inkdim bg-panel3 px-2 py-0.5 rounded border border-edge/60 shrink-0 flex items-center gap-1"
        title="当前会话还没有拿到任何浏览器画面"
      >
        <span className="w-1.5 h-1.5 rounded-full bg-inkdim/60" />
        未连接
      </span>
    );
  }

  const level: "pending" | "frozen" | "warn" | "ok" =
    age === null ? "pending" : age >= STALE_FROZEN_MS ? "frozen" : age >= STALE_WARN_MS ? "warn" : "ok";

  const cls =
    level === "frozen"
      ? "text-red-300 bg-red-500/15 border-red-500/40"
      : level === "warn" || level === "pending"
        ? "text-amber-300 bg-amber-500/15 border-amber-500/40"
        : "text-emerald-400 bg-emerald-500/15 border-emerald-500/30";
  const dot =
    level === "frozen" ? "bg-red-400" : level === "warn" || level === "pending" ? "bg-amber-400" : "bg-emerald-400";
  const label =
    level === "frozen" ? "画面定格 · " : level === "warn" ? "更新滞后 · " : level === "pending" ? "等待首次刷新" : "已同步 · ";

  return (
    <span
      className={`text-[11px] font-semibold px-2 py-0.5 rounded border shrink-0 flex items-center gap-1 ${cls}`}
      title={
        "画面新鲜度 = 最近一次「成功拿到 DOM + 截图」的时刻\n" +
        (lastSuccessAt ? `最近成功：${new Date(lastSuccessAt).toLocaleTimeString()}\n` : "本次会话尚未成功刷新过\n") +
        (lastError ? `最近失败：${lastError}\n` : "") +
        `超过 ${STALE_FROZEN_MS / 1000}s 未更新即判定定格；此时画面是旧图，不代表网页当前状态`
      }
    >
      <span className={`w-1.5 h-1.5 rounded-full ${dot}`} />
      <span>{label}</span>
      {level !== "pending" && <span className="font-mono">{ageText}</span>}
      {level === "frozen" && (
        <button
          onClick={onRescue}
          disabled={rescuing}
          className="ml-1 px-1.5 py-[1px] rounded bg-red-500/25 hover:bg-red-500/40 text-red-100 text-[10px] cursor-pointer disabled:opacity-50"
          title="强制丢弃卡死的在飞请求，立即重新拉取状态与截图"
        >
          {rescuing ? "抢救中…" : "抢救"}
        </button>
      )}
    </span>
  );
}

/**
 * 定格横幅：当画面年龄超过阈值时常驻一条明确提示。
 * 同样是纯本地时钟驱动，不触发任何刷新动作。
 */
function StaleBanner({
  hasState,
  lastSuccessAt,
  lastError,
  rescuing,
  onRescue,
  onReload,
}: {
  hasState: boolean;
  lastSuccessAt: number | null;
  lastError: string | null;
  rescuing: boolean;
  onRescue: () => void;
  onReload: () => void;
}) {
  const now = useNowTicker(hasState && lastSuccessAt !== null);
  if (!hasState || lastSuccessAt === null) return null;
  const age = Math.max(0, now - lastSuccessAt);
  if (age < STALE_FROZEN_MS) return null;
  return (
    <div className="px-4 py-2 bg-red-500/10 border-b border-red-500/30 flex items-center gap-2 flex-wrap shrink-0">
      <AlertTriangle size={14} className="text-red-400 shrink-0" />
      <span className="text-[12px] text-red-200 flex-1 min-w-[240px] leading-relaxed">
        画面已 <strong className="font-mono">{Math.floor(age / 1000)}s</strong> 未更新 ——
        下方显示的是定格旧图，<strong className="font-semibold">不是网页当前状态</strong>。
        {lastError ? (
          <span className="text-red-300/90">
            {" "}最近一次失败：<span className="font-mono">{lastError}</span>
          </span>
        ) : (
          " 轮询仍在重试中。"
        )}
      </span>
      <button
        onClick={onRescue}
        disabled={rescuing}
        className="px-2.5 py-1 rounded-lg bg-red-500/20 hover:bg-red-500/30 border border-red-500/40 text-red-100 text-[11.5px] cursor-pointer disabled:opacity-50 shrink-0"
        title="强制丢弃卡死的在飞请求并立即重新拉取（不重载页面）"
      >
        {rescuing ? "抢救中…" : "刷新快照抢救"}
      </button>
      <button
        onClick={onReload}
        className="px-2.5 py-1 rounded-lg border border-edge text-inkdim hover:text-ink hover:bg-panel3 text-[11.5px] cursor-pointer shrink-0"
        title="等价 F5，重新加载网页本身（会重置页面内容）"
      >
        重新加载页面
      </button>
    </div>
  );
}

export function BrowserInspector({ api }: { api: BrowserPanelApi }) {
  /**
   * 【2026-12-03 独立窗口化改造】受控组件化。
   *
   * 改造前：本组件直接 `useStore(...)` 读取主窗口 zustand。
   * 但独立 Tauri 窗口是另一个 JS 上下文，useStore 在那里取到的是空值，
   * 因此把「面板需要的状态与动作」抽象为 BrowserPanelApi 由宿主注入：
   *   · 主窗口浮窗 → App.tsx 从 useStore 构造
   *   · 独立窗口   → browser-panel/store.ts 的 panelStore
   *
   * 显隐也交给宿主：宿主决定是否挂载本组件（浮窗由 showBrowserInspector 控制，
   * 独立窗口则是窗口本身的生命周期），组件自身不再判断 show。
   */
  const embedded = api.embedded === true;
  const allSessions = api.allSessions;
  const notify = api.notify;

  // ---------------- 多会话 tab ----------------
  const tabSessions = api.tabSessions;
  const activeSessionId = api.activeSessionId;
  const closeSessionTab = api.closeTab;
  const activateSessionTab = api.setActive;
  const contentTab = api.contentTab;
  const setContentTab = api.setContentTab;
  const cacheSnapshot = api.cacheSnapshot;
  const snapshotCache = api.snapshotCache;
  // 浮窗几何：仅非嵌入模式使用，全部经 api 注入，组件不直接依赖主 store
  const geometry = api.geometry ?? null;
  const setGeometry = api.setGeometry ?? (() => {});
  const pushToast = notify;

  /**
   * 【核心改造点】会话 id 由白名单的激活项决定，
   * 不再是「当前对话会话」。下方所有 handler 均复用此变量，因此一处替换即全局生效。
   */
  const sessionId = activeSessionId || "";

  const [debugState, setDebugState] = useState<BrowserDebugState | null>(null);
  const [screenshotUrl, setScreenshotUrl] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  /** 抢救中（强制丢弃卡死在飞请求后重拉），与 loading 分开以免影响顶栏按钮禁用态 */
  const [rescuing, setRescuing] = useState(false);
  /** 最近一次失败原因：静默轮询失败也要记录，否则定格时用户看不到任何线索 */
  const [lastErrorMsg, setLastErrorMsg] = useState<string | null>(null);
  const [interacting, setInteracting] = useState(false);
  const [navigating, setNavigating] = useState(false);
  const [manualUrl, setManualUrl] = useState("");
  const [typeInput, setTypeInput] = useState("");
  const [elementSearch, setElementSearch] = useState("");
  const [clickRipple, setClickRipple] = useState<{ x: number; y: number } | null>(null);
  // 当前网页焦点元素（点中可输入元素时用于提示 + 自动聚焦面板输入框）
  const [focusedTarget, setFocusedTarget] = useState<FocusedElementInfo | null>(null);
  const typeInputRef = useRef<HTMLInputElement>(null);
  // 按键穿透节流锁：长按退格时浏览器约 30 次/秒重复触发 keydown，
  // 用布尔锁直接丢帧（比时间节流更跟手，且天然避免 IPC 堆积）。
  const keyInFlightRef = useRef(false);

  // 说明（2026-12-02）：登录态快照 (StorageState) 机制、以及浏览器 profile 缓存免登
  // 均已按需求整体取消。浏览器不保留任何登录态，每次启动均为全新临时 profile；
  // 视窗面板也不渲染「未登录态」提示横幅，登录与否由用户观察页面截图自行判断。

  // 【2026-12-03 改造】内容分页 tab 改为持久化到 store（而非组件内 useState），
  // 使浮窗关闭再打开、乃至应用重启后仍停留在同一分页；
  // 同时统一由 store 校验取值（历史遗留的 "auth"/"storage" 已在 loadBrowserPanel 中回落为 "view"）。
  const activeTab: ActiveTab = contentTab;
  const setActiveTab = setContentTab;

  const [zoomMode, setZoomMode] = useState<"fit" | "original">("fit");
  const [scrolling, setScrolling] = useState(false);
  const [capturingFull, setCapturingFull] = useState(false);
  // 视窗设置下拉菜单开关（把顶部/上翻/下翻/底部/长截图/1:1 收敛为一个入口）
  const [showViewMenu, setShowViewMenu] = useState(false);
  // 【2026-12-02】顶栏「更多」下拉菜单开关。
  // 顶栏原有 6 个并列按钮（调试日志 / 独立调试窗口 / 刷新 / 快照 / 关闭浏览器 / 关闭面板），
  // 在窄面板下会换行挤压地址栏。收敛为：主按钮「刷新」常驻 + 「更多」菜单承载低频操作。
  const [showToolbarMenu, setShowToolbarMenu] = useState(false);

  // 浏览器调试日志开关（默认关闭，后端每次启动强制归零）
  const [journalEnabled, setJournalEnabled] = useState(false);
  const [journalTotal, setJournalTotal] = useState(0);

  // 进入面板时同步一次开关与条数（后端可能因重启已归零）
  useEffect(() => {
    void (async () => {
      try {
        const st = await ipc.journalStats();
        setJournalEnabled(st.enabled);
        setJournalTotal(st.total);
      } catch {
        // 忽略：日志未初始化时保持默认关闭
      }
    })();
  }, []);

  const toggleJournal = async () => {
    const next = !journalEnabled;
    try {
      await ipc.journalSetEnabled(next);
      setJournalEnabled(next);
      pushToast(
        next
          ? "已开启浏览器调试日志：后续每次 Agent 浏览器交互都会记录"
          : "已关闭浏览器调试日志",
        "info",
      );
    } catch (e: any) {
      pushToast(`切换调试日志失败：${String(e?.message ?? e)}`, "error");
    }
  };

  // 切换 Tab 时关闭视窗设置菜单 / 更多菜单，避免菜单残留在其它 Tab 上
  useEffect(() => {
    setShowViewMenu(false);
    setShowToolbarMenu(false);
  }, [activeTab]);

  // Ctrl+拖动 本地平移截图：记录拖拽起点与容器初始滚动位置
  const panStateRef = useRef<{
    active: boolean;
    justPanned: boolean;
    startX: number;
    startY: number;
    scrollLeft: number;
    scrollTop: number;
  }>({
    active: false,
    justPanned: false,
    startX: 0,
    startY: 0,
    scrollLeft: 0,
    scrollTop: 0,
  });
  const [panning, setPanning] = useState(false);

  const viewportRef = useRef<HTMLDivElement>(null);
  const wheelThrottleTimer = useRef<number | null>(null);
  const wheelAccumRef = useRef<{ dx: number; dy: number }>({ dx: 0, dy: 0 });

  // 【2026-12-02 刷新按钮「点了没反应」修复】
  // 根因与对应处理，逐条对照：
  // ① 无 sessionId 时静默 return —— 改为给一次 info 提示，让用户知道要先去地址栏启动。
  // ② 截图 / 取状态两个 IPC 串行且无超时，后端 CDP 一挂起，finally 永不执行，
  //    loading 永久 true → 按钮被 disabled 永久置灰 =「始终没反应」。
  //    改为 withTimeout 兜底（状态 10s、截图 8s），finally 必达。
  // ③ 失败被 catch 静默吞掉 —— 非静默模式补 error toast。
  // ④ 手动刷新拿到的快照与 2.5s 轮询结果一致，视觉上「毫无变化」——
  //    补 success toast + 记录 lastRefreshAt（按钮 title 显示上次刷新时刻）。
  // ⑤ 手动刷新与静默轮询并发两次截图会互相拖慢 —— inFlightRef 去重：
  //    静默轮询见在飞直接跳过（顺带解决轮询请求堆积），手动刷新等前一次结束后再跑。
  // 【2026-12-03 多会话改造】inFlight 按 sessionId 分桶。
  // 单槽 Ref 会导致 A 会话的在飞请求阻塞（或反之被阻塞）B 会话的刷新。
  /**
   * 【2026-12-14 自愈改造】原值是裸 Promise，无法判断「这次在飞到底飞了多久」。
   * 现在连同 startedAt 一起记录，供 2.5s tick 内的自愈判断使用（见下方 fetchState）。
   */
  const inFlightRef = useRef<
    Record<string, { promise: Promise<void>; startedAt: number } | undefined>
  >({});
  /**
   * 【2026-12-14 序号守卫】同会话内的新旧请求守卫。
   *
   * targetRef 只守「会话切换」（A 的响应别写进 B），但**守不住同会话内的新旧交错**：
   * 自愈丢弃占位后，旧请求仍在底层飞；它晚于新请求返回时，会把**更旧**的画面覆盖到
   * 新画面上，表现为「画面回退一帧」。这里给每次请求发号，响应回来比对序号，
   * 只有最新号才允许写 state。
   */
  const reqSeqRef = useRef<Record<string, number>>({});
  /**
   * 【竞态守卫 · 必修】记录「当前激活会话」。
   * A 的请求在飞时用户切到 B，A 的响应回来仍会 setDebugState/setScreenshotUrl，
   * 表现为「B 的 tab 里显示 A 的页面」。故所有请求返回后必须校验目标是否仍是当前激活会话。
   */
  const targetRef = useRef<string>(sessionId);
  targetRef.current = sessionId;
  const [lastRefreshAt, setLastRefreshAt] = useState<number | null>(null);

  // ---------------------------------------------------------------------------
  // 【2026-12-03 新增】轮询健康度（按需唤醒的核心）
  //
  // 背景：一轮对话结束时若 CDP 侧尚有未收尾的请求，会有一个 Promise 永久
  // 残留在 inFlightRef 里；此后每轮静默轮询都在 `if (silently) return` 处
  // 空转 —— 定时器活着，但一次请求都不发，界面就此定格。
  // 只有手动点「刷新快照」（非静默路径会 await pending）才能靠串行化恢复。
  //
  // 方案：Agent 调用 browser_* 时主 store 自增 wakeToken，本组件监听变化后
  // **先判断健康度**：
  //   · 健康 → 什么都不做（用户要求：状态正常时不打断，保持 2.5s 节奏）
  //   · 不健康 → forceRevive：丢弃卡死的在飞请求 + 重置健康度 + 立即重拉
  // ---------------------------------------------------------------------------
  const POLL_INTERVAL_MS = 2500;
  const pollHealthRef = useRef<{
    lastSuccessAt: number;
    consecutiveFailures: number;
    inflightSince: number | null;
  }>({ lastSuccessAt: 0, consecutiveFailures: 0, inflightSince: null });

  /**
   * 轮询是否健康。任一条件成立即判定为不健康：
   *  ① 连续失败 ≥ 2 —— CDP 或链路出了问题
   *  ② 在飞请求超过 3 个轮询周期 —— 典型卡死特征（含「从未成功过」的首拉卡死）
   *  ③ 距上次成功超过 12s —— 正常应 2.5s 一次，长时间无成功即停滞
   *
   * 说明 lastSuccessAt 初值为 0 的语义：表示本次会话尚未成功拉取过。
   * 此时不能仅凭 ③ 判定，而要看 ② —— 若首拉就卡死，inflightSince 会一直留着，
   * 超过 7.5s 即判为不健康，从而能被唤醒机制救回。
   */
  const isPollingHealthy = (): boolean => {
    const h = pollHealthRef.current;
    const now = Date.now();
    if (h.consecutiveFailures >= 2) return false;
    if (h.inflightSince !== null && now - h.inflightSince > POLL_INTERVAL_MS * 3) return false;
    if (h.lastSuccessAt > 0 && now - h.lastSuccessAt > 12000) return false;
    return true;
  };

  /** 丢弃卡死的在飞占位并重置健康度（真正的「重新唤醒」） */
  const forceRevivePolling = () => {
    const reqSession = sessionId;
    if (!reqSession) return;
    // ① 丢弃可能永不结束的旧 Promise —— 这是解除 `if (silently) return` 空转的关键
    delete inFlightRef.current[reqSession];
    // ② 重置健康度，避免刚复活又被旧失败计数判死
    pollHealthRef.current = { lastSuccessAt: Date.now(), consecutiveFailures: 0, inflightSince: null };
    // ③ 立即拉一次，不等下一个 2.5s tick
    void fetchState(true);
  };

  /**
   * 消费宿主的唤醒令牌（2026-12-03）。
   *
   * 核心语义（用户明确要求）：**健康时不打断，只有不健康才重新唤醒**。
   * 因此这里不做"收到信号就刷新"，而是先自检：
   *   · 健康 → 直接 return，让常规 2.5s 轮询自然反映新页面，节奏不受干扰
   *   · 不健康 → forceRevive，解除卡死状态并立即拉一次
   */
  const wakeToken = api.wakeToken ?? 0;
  const lastWakeTokenRef = useRef(wakeToken);
  useEffect(() => {
    if (wakeToken === lastWakeTokenRef.current) return;
    lastWakeTokenRef.current = wakeToken;
    if (!sessionId) return;
    if (isPollingHealthy()) {
      // 状态正常：什么都不做。下一轮 2.5s 轮询会自动反映浏览器的新状态。
      return;
    }
    forceRevivePolling();
    // 依赖仅 wakeToken：健康度与 sessionId 通过 ref/闭包实时取值，避免自循环
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wakeToken]);

  const doFetchState = async (silently: boolean, reqSession: string) => {
    if (!reqSession) return;
    if (!silently) setLoading(true);
    /**
     * 【2026-12-14 序号守卫】本次请求的序号。
     * 只有「响应回来时序号仍是该会话的最新号」才允许写 state —— 防止自愈丢弃占位后，
     * 那个仍在底层飞的旧请求晚到，把更旧的画面覆盖到新画面上（画面回退一帧）。
     */
    const seq = (reqSeqRef.current[reqSession] ?? 0) + 1;
    reqSeqRef.current[reqSession] = seq;
    const isStale = () => reqSeqRef.current[reqSession] !== seq;
    // 健康度采样：仅在无在飞标记时记录起点。
    // 不覆盖已有值的原因：失败路径故意保留旧时间戳作为「挂死证据」，
    // 若每次新请求都刷新它，条件②「在飞超 3 个周期」就永远达不到，
    // 卡死状态将无法被识别。
    if (pollHealthRef.current.inflightSince === null) {
      pollHealthRef.current.inflightSince = Date.now();
    }
    let stateRes: BrowserDebugState | null = null;
    let shotRes: string | null = null;
    try {
      const state = await withTimeout(
        ipc.getBrowserDebugState(reqSession),
        10000,
        "读取调试状态",
      );
      stateRes = state;
      // 同时获取截图
      try {
        const shot = await withTimeout(
          ipc.browserCaptureScreenshot(reqSession),
          8000,
          "截取屏幕快照",
        );
        shotRes = shot.startsWith("data:") ? shot : `data:image/jpeg;base64,${shot}`;
      } catch {
        // 截图失败不影响「已连接」状态展示，静默忽略（页面可能尚未首帧渲染）
      }
      // 【竞态守卫】目标会话已切换 → 丢弃本次结果，但先存入该会话的冻结快照
      if (targetRef.current !== reqSession) {
        cacheSnapshot(reqSession, {
          debugState: stateRes,
          ...(shotRes ? { screenshotUrl: shotRes } : {}),
        });
        return;
      }
      // 【序号守卫】已被更新的请求取代 → 丢弃，别让旧画面覆盖新画面
      if (isStale()) return;
      setDebugState(stateRes);
      if (shotRes) setScreenshotUrl(shotRes);
      setLastRefreshAt(Date.now());
      // 成功一次即清空错误记忆，避免陈旧报错一直挂在定格横幅上
      setLastErrorMsg(null);
      // 健康度：成功一次即清零失败计数
      pollHealthRef.current.lastSuccessAt = Date.now();
      pollHealthRef.current.consecutiveFailures = 0;
      pollHealthRef.current.inflightSince = null;
      if (!silently) pushToast("已刷新调试状态与屏幕快照（页面未重新加载）", "success");
    } catch (e: any) {
      const msg = String(e?.message || e);
      // 【序号守卫】过期请求的失败不值得上报，否则会盖掉新请求的真实结论
      if (isStale()) return;
      // 【2026-12-14 定格可见化】静默失败也必须记录原因。
      // 原实现只在非静默路径 toast，静默失败等于「什么都没发生」→ 界面悄悄定格。
      if (targetRef.current === reqSession) setLastErrorMsg(msg);
      // 健康度：累计失败次数（供 isPollingHealthy 判定链路异常）
      pollHealthRef.current.consecutiveFailures += 1;
      /**
       * 【关键】这里**不清空** inflightSince，而是记录超时发生点。
       *
       * 原因：withTimeout 只是让 await 提前 reject，**底层 IPC Promise 仍在飞**
       * （无法取消）。若此处清空 inflightSince，健康判定条件②就永远失效，
       * 我们就再也无法识别「请求已挂死」这一核心故障形态。
       *
       * 保留该时间戳后：连续超时会让 consecutiveFailures 累加；
       * 同时 inflightSince 保持陈旧值，使条件②也能独立触发判定。
       */
      if (pollHealthRef.current.inflightSince === null) {
        pollHealthRef.current.inflightSince = Date.now();
      }
      if (!silently && targetRef.current === reqSession) {
        // 只有后端明确回「无活跃实例」时才清空画面；
        // 超时/网络类错误保留上一次成功快照，避免一次抖动把面板清成空白。
        if (msg.includes("暂无活动的浏览器调试实例")) {
          setDebugState(null);
          setScreenshotUrl(null);
        }
        pushToast(`刷新失败: ${msg}`, "error");
      }
    } finally {
      // 只有目标仍是当前会话时才动 loading，否则会把新 tab 的按钮解锁/锁定错乱
      if (!silently && targetRef.current === reqSession) setLoading(false);
      /**
       * 注意：这里**不再无条件清空 inflightSince**。
       * 成功路径已在 try 内清空；失败路径故意保留时间戳作为「挂死证据」。
       * 若在此无条件清空，isPollingHealthy 的条件②将永远失效，
       * 面板一旦卡死就再也无法被唤醒机制识别出来。
       */
    }
  };

  /**
   * 【2026-12-14 自愈改造】在飞的「卡死」阈值。
   *
   * ⚠️ 这个值绝不能拍脑袋取小值 —— 一次**正常**的静默轮询最坏耗时是
   * `get_debug_state` 10s + `capture_screenshot` 8s = **18s**（串行）。
   * 若阈值取 5s，每个 2.5s tick 都会把正常请求误判成卡死 → 疯狂丢弃占位重发，
   * 从「偶尔雪崩」变成「必然雪崩」，比不改更糟。
   *
   * 因此取 25s（> 18s 正常最坏，且 > 前端手动路径的 12s 等待上限），
   * 只有在「真的超出任何合理耗时」时才判定为卡死。
   */
  const INFLIGHT_STUCK_MS = 25_000;

  // 加载状态
  const fetchState = async (silently = false) => {
    const reqSession = sessionId;
    if (!reqSession) {
      if (!silently) {
        pushToast("当前会话没有活跃的浏览器实例，请先在地址栏输入网址并回车启动", "info");
      }
      return;
    }
    // 已有请求在飞：静默轮询直接跳过（避免 2.5s 一次而单次耗时更长时请求堆积）；
    // 手动刷新则先等它结束，保证不会两次截图并发互相拖慢。
    const pending = inFlightRef.current[reqSession];
    if (pending) {
      if (silently) {
        /**
         * 【2026-12-14 自愈（根因③）】静默轮询不再「见在飞就无脑跳过」。
         *
         * 历史缺陷：一旦某个请求永不结束，占位永远留在 inFlightRef 里，
         * 此后每个 2.5s tick 都在这里 `return` 空转 —— 定时器活着但一次请求都不发，
         * 界面就此定格，且**唯一的自愈入口是 Agent 恰好又调了一次 browser_***
         * （wakeToken 机制），某个会话几轮不碰浏览器就永远死着。
         *
         * 现在改为：超过 INFLIGHT_STUCK_MS 视为卡死，就地丢弃占位并重置健康度，
         * 让本轮 tick 正常发出新请求 —— 自愈不再依赖任何外部信号。
         *
         * 🚨 粒度约束（用户明确要求）：本 effect 只跑在**当前激活会话**上
         * （定时器 effect 依赖 sessionId），非激活 tab 没有任何定时器、也不会发 IPC。
         * 所以这里是「用既有 tick 自我体检」，**没有新增任何定时器或轮询**。
         */
        if (Date.now() - pending.startedAt < INFLIGHT_STUCK_MS) return; // 正常在飞，跳过
        delete inFlightRef.current[reqSession];
        pollHealthRef.current.inflightSince = null;
      } else {
        /**
         * 【2026-12-14 抢救能力修复】原实现是裸 `await pending`，没有超时。
         *
         * 后果（用户实测）：一旦某个早期请求因 CDP 挂起而永不结束，
         * 手动点「刷新快照」也会**原地卡死**，于是「唯一的自救入口」和故障一起失效，
         * 表现为「点刷新都没反应」。抢救必须以「敢丢掉旧请求」为前提。
         *
         * 现在最多等 12s（覆盖一次正常的状态 10s + 截图 8s 的上限量级），
         * 超时即丢弃该占位、继续走自己的流程；底层 IPC 虽不可取消，但新请求能正常发出。
         */
        try {
          await Promise.race([
            pending.promise,
            new Promise<void>((resolve) => window.setTimeout(resolve, 12000)),
          ]);
        } catch {
          /* 上一次失败与本次无关，继续走自己的流程 */
        }
        // 只有「等待超时且请求仍在飞」才会命中：清掉占位，让本次真正发得出去
        if (inFlightRef.current[reqSession] === pending) {
          delete inFlightRef.current[reqSession];
        }
      }
    }
    const startedAt = Date.now();
    const task = doFetchState(silently, reqSession);
    const slot = { promise: task, startedAt };
    inFlightRef.current[reqSession] = slot;
    try {
      await task;
    } finally {
      if (inFlightRef.current[reqSession] === slot) delete inFlightRef.current[reqSession];
    }
  };

  /**
   * 【2026-12-14 新增】抢救式重拉：强制丢弃卡死的在飞请求，立即重新取状态 + 截图。
   *
   * 与「刷新快照」（fetchState(false)）的区别只在第一步：
   *   · 刷新快照 → 先等前一次结束（最长 12s），再拉；
   *   · 抢救     → **直接丢弃**前一次的占位，立刻拉。
   *
   * 之所以需要两条路径：定格时前一次几乎必然永不结束，等待毫无意义。
   * 注意本函数**不重载页面**（页面内容不受影响），仅重新读取。
   */
  const rescueSnapshot = async () => {
    const reqSession = sessionId;
    if (!reqSession) {
      pushToast("当前会话没有活跃的浏览器实例，请先在地址栏输入网址并回车启动", "info");
      return;
    }
    if (rescuing) return;
    setRescuing(true);
    // ① 丢弃卡死的在飞占位 —— 这是让新请求能真正发出去的关键
    delete inFlightRef.current[reqSession];
    // ② 重置健康度，避免刚复活又被旧失败计数判死
    pollHealthRef.current = { lastSuccessAt: Date.now(), consecutiveFailures: 0, inflightSince: null };
    try {
      // ③ 非静默：失败必须有明确 toast，不能再一次悄悄定格
      await fetchState(false);
    } finally {
      if (targetRef.current === reqSession) setRescuing(false);
    }
  };

  // 【2026-12-02 关键语义纠正】「刷新」= 真正重新加载页面（F5）
  //
  // 背景：修复前的顶栏「刷新」只调 get_browser_debug_state + capture_screenshot，
  // 即「重读 DOM + 重截图」，页面本身从不 reload。用户实测反馈：
  // 「提示已刷新，但页面内容没变，我刚输入的内容还在页面上」——因为压根没重载。
  // 现在分两个动作，语义各自明确：
  //   · handleReloadPage  → Page.reload + 等就绪 + 重取快照（顶栏「刷新」，等价 F5）
  //   · fetchState        → 只重取状态与截图，不动页面（顶栏「快照」小按钮）
  const handleReloadPage = async () => {
    const reqSession = sessionId;
    if (!reqSession) {
      pushToast("当前会话没有活跃的浏览器实例，请先在地址栏输入网址并回车启动", "info");
      return;
    }
    if (loading) return;
    setLoading(true);
    try {
      const state = await withTimeout(
        ipc.browserReloadPage(reqSession),
        35000,
        "重新加载页面",
      );
      // 竞态守卫：等待期间用户可能已切到别的会话 tab
      if (targetRef.current !== reqSession) return;
      setDebugState(state);
      setLastRefreshAt(Date.now());
      // 重载后清空输入相关的临时 UI 态：页面 DOM 已换新，旧焦点目标必然失效
      setFocusedTarget(null);
      setTypeInput("");
      try {
        const shot = await withTimeout(
          ipc.browserCaptureScreenshot(reqSession),
          8000,
          "截取屏幕快照",
        );
        if (targetRef.current !== reqSession) return;
        const dataUrl = shot.startsWith("data:") ? shot : `data:image/jpeg;base64,${shot}`;
        setScreenshotUrl(dataUrl);
      } catch {
        /* 重载后首帧可能尚未渲染，截图失败不影响「已重载」结论 */
      }
      if (targetRef.current !== reqSession) return;
      pushToast("页面已重新加载", "success");
    } catch (e: any) {
      if (targetRef.current === reqSession) {
        pushToast(`重新加载页面失败: ${String(e?.message || e)}`, "error");
      }
    } finally {
      if (targetRef.current === reqSession) setLoading(false);
    }
  };

  // ---------------------------------------------------------------------------
  // 【2026-12-03 多会话改造】会话切换时的「快照冻结 / 恢复」与「单活轮询」
  //
  // 语义（与用户确认）：
  //   · 只有当前激活 tab 会刷新（截图 + 状态），非激活 tab 一律不发起任何 IPC；
  //   · 非激活 tab 显示的是它被切走那一刻冻结的快照，切回时先渲染旧快照，
  //     再由下面的轮询 effect 静默拉取最新状态，因此不会有白屏等待。
  // ---------------------------------------------------------------------------
  // 最新视图状态镜像：切换会话的 effect 需要「切走那一刻」的值，
  // 直接闭包捕获会拿到旧值，故用 ref 镜像。
  const liveStateRef = useRef<{
    debugState: BrowserDebugState | null;
    screenshotUrl: string | null;
    manualUrl: string;
  }>({ debugState: null, screenshotUrl: null, manualUrl: "" });
  liveStateRef.current = { debugState, screenshotUrl, manualUrl };

  const prevSessionRef = useRef<string>("");

  useEffect(() => {
    const prev = prevSessionRef.current;

    if (prev && prev !== sessionId) {
      // ① 冻结被切走的会话：保存视图快照 + Ctrl 平移的滚动位置
      // 注意：必须确认 prev 仍在白名单内 —— 若是「关闭 tab」导致的切换，
      // closeTab 已删除其缓存，这里再写回会造成缓存泄漏。
      if (tabSessions.includes(prev)) {
        const vp = viewportRef.current;
        cacheSnapshot(prev, {
          debugState: liveStateRef.current.debugState,
          screenshotUrl: liveStateRef.current.screenshotUrl ?? undefined,
          manualUrl: liveStateRef.current.manualUrl,
          scrollPos: vp ? { x: vp.scrollLeft, y: vp.scrollTop } : { x: 0, y: 0 },
        });
      }
    }

    // ② 恢复目标会话的冻结快照（无快照则清空，由轮询重新填充）
    // 【2026-12-03】同时重置健康度：健康度是「会话 × 链路」的运行时状态，
    // 上一个会话的失败计数/在飞标记不应连坐到新会话，否则会误判为新会话不健康。
    pollHealthRef.current = { lastSuccessAt: 0, consecutiveFailures: 0, inflightSince: null };
    const cached = snapshotCache[sessionId];
    setDebugState(cached?.debugState ?? null);
    setScreenshotUrl(cached?.screenshotUrl ?? null);
    setManualUrl(cached?.manualUrl ?? "");
    /**
     * 【2026-12-14 定格可见化】切回 tab 时，画面年龄要延续该会话**被切走那一刻**的时间，
     * 而不是重置为「刚刚」—— 否则一个已定格 10 分钟的会话，切回来会谎报画面很新。
     * 缓存里的 capturedAt 正是它最后一次成功刷新的时刻。
     */
    setLastRefreshAt(cached?.capturedAt ?? null);
    setLastErrorMsg(null);

    // ③ 清空会话私有的瞬时态，避免 A 的涟漪/焦点/输入残留到 B 的截图上
    setClickRipple(null);
    setFocusedTarget(null);
    setTypeInput("");
    setElementSearch("");

    prevSessionRef.current = sessionId;

    // ④ 滚动位置需等 DOM 渲染出新的截图后再恢复
    if (cached?.scrollPos && (cached.scrollPos.x || cached.scrollPos.y)) {
      const pos = cached.scrollPos;
      requestAnimationFrame(() => {
        const el = viewportRef.current;
        if (el) {
          el.scrollLeft = pos.x;
          el.scrollTop = pos.y;
        }
      });
    }
    // 依赖仅 sessionId：snapshotCache 通过 getState() 实时读取，避免写入缓存触发自循环
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionId]);

  useEffect(() => {
    if (!sessionId) return;
    // 切换激活会话时首次拉取用静默模式：避免每次切换都弹一条「已刷新」成功提示，
    // 手动点顶栏「刷新」按钮才是非静默路径（有 toast 反馈 + 按钮转圈）。
    void fetchState(true);

    // 只有激活会话会走到这里 → 天然满足「单活刷新」，非激活 tab 无任何定时器。
    const timer = setInterval(() => {
      void fetchState(true);
    }, 2500);

    return () => clearInterval(timer);
  }, [sessionId]);

  // 手动导航至 URL
  const handleManualNavigate = async (targetUrl?: string) => {
    const raw = (targetUrl || manualUrl).trim();
    const reqSession = sessionId;
    if (!raw || !reqSession || navigating) return;
    const u = raw.startsWith("http://") || raw.startsWith("https://") ? raw : `http://${raw}`;
    setNavigating(true);
    // 超时兜底：后端启动链路若因环境原因（profile 锁、安全软件拦截、TEMP 不可写）
    // 迟迟不返回，这里强制解除 loading，避免 UI 永久停在「启动中...」且无法重试。
    const timeoutPromise = new Promise<never>((_, reject) => {
      setTimeout(() => reject(new Error(
        "启动超时（45s）：浏览器未能在预期时间内就绪。\n可能原因：profile 被其它实例锁定、安全软件拦截、或临时目录不可写。\n请查看数据目录下的 browser_debug.log 获取详细阶段日志。"
      )), 45000);
    });
    try {
      pushToast(`正在启动受控浏览器并导航至: ${u}`, "info");
      const state = await Promise.race([
        ipc.browserNavigateUrl(reqSession, u),
        timeoutPromise,
      ]);
      // 竞态守卫：启动可能耗时数十秒，期间用户完全可能切走 tab
      if (targetRef.current !== reqSession) return;
      setDebugState(state);
      setManualUrl("");
      try {
        // 同源隐患修复：导航成功后若截图 IPC 挂起，navigating 会永久为 true
        // 导致「跳转」按钮永久置灰，故同样加超时兜底。
        const shot = await withTimeout(
          ipc.browserCaptureScreenshot(reqSession),
          8000,
          "截取屏幕快照",
        );
        if (targetRef.current !== reqSession) return;
        const dataUrl = shot.startsWith("data:") ? shot : `data:image/jpeg;base64,${shot}`;
        setScreenshotUrl(dataUrl);
      } catch {}
      if (targetRef.current !== reqSession) return;
      pushToast("网页调试会话已建立", "success");
    } catch (err: any) {
      if (targetRef.current === reqSession) {
        pushToast(`打开网页失败: ${err?.message || err}`, "error");
      }
    } finally {
      if (targetRef.current === reqSession) setNavigating(false);
    }
  };

  // 人工接管：在屏幕上点击
  const handleViewportClick = async (e: React.MouseEvent<HTMLImageElement>) => {
    if (!sessionId || interacting) return;

    // 【2026-12-02】Ctrl+拖动 是「本地平移截图」，不应触发网页点击。
    // 浏览器在拖动结束后仍会派发一次 click，这里过滤掉，避免平移变成误点击。
    if (e.ctrlKey) return;
    if (panStateRef.current.justPanned) return;

    const img = e.currentTarget;
    const rect = img.getBoundingClientRect();

    // 网页截图实际尺寸与渲染尺寸缩放比例 (基于标准 1440x960 CSS 视口容错兜底)
    const natWidth = img.naturalWidth || 1440;
    const natHeight = img.naturalHeight || 960;
    const scaleX = natWidth / rect.width;
    const scaleY = natHeight / rect.height;

    const clickX = Math.max(0, Math.min(1440, Math.round((e.clientX - rect.left) * scaleX)));
    const clickY = Math.max(0, Math.min(960, Math.round((e.clientY - rect.top) * scaleY)));

    // 【2026-12-02 修复涟漪偏移】
    // 涟漪用 position:absolute 定位，其基准是「最近的 position:relative 祖先」。
    // 旧实现直接用 `e.clientX - imgRect.left`，即相对 **img** 的坐标；
    // 但定位父级是外层包裹 div，在 fit 模式下该 div 远大于 img（居中留白），
    // 两个基准不一致 → 涟漪出现在点击点左上方。
    // 正确做法：以 offsetParent（真正的定位父级）的矩形为基准，并补偿其边框宽度。
    {
      const parent = img.offsetParent as HTMLElement | null;
      const baseRect = (parent ?? img).getBoundingClientRect();
      const borderLeft = parent ? parent.clientLeft : 0;
      const borderTop = parent ? parent.clientTop : 0;
      setClickRipple({
        x: e.clientX - baseRect.left - borderLeft,
        y: e.clientY - baseRect.top - borderTop,
      });
      setTimeout(() => setClickRipple(null), 500);
    }

    setInteracting(true);
    try {
      const res = await ipc.browserUserInteract(sessionId, "click", clickX, clickY);
      // 【聚焦语义重构 2026-12-02】只有「浏览器原生聚焦」或「精确兜底聚焦」才算真正点中输入框。
      // source 是后端给出的可信度标记，避免旧实现中「兜底误聚焦第一个输入框」被当作用户意图。
      const focus = res?.focus ?? null;
      const trusted = !!focus?.editable && (focus.source === "native" || focus.source === "fallback");
      if (trusted) {
        setFocusedTarget(focus);
        // 等一拍再聚焦，避免与点击涟漪动画/React 状态更新抢时序
        requestAnimationFrame(() => typeInputRef.current?.focus());
      } else {
        // 点中非输入元素（文字 / 按钮 / 空白区域）→ 解除面板输入框焦点，
        // 避免焦点残留在已失效的目标上，导致后续打字被送入错误位置。
        // 注意：保留 typeInput 已输入文本，防止误点导致内容丢失。
        setFocusedTarget(null);
        typeInputRef.current?.blur();
      }
      // 快速触发快照刷新以即时呈现光标聚焦
      setTimeout(() => void fetchState(true), 250);
    } catch (err: any) {
      pushToast(`点击交互失败: ${err}`, "error");
    } finally {
      setInteracting(false);
    }
  };

  // 人工接管：文本输入
  const handleSendText = async () => {
    if (!sessionId || !typeInput || interacting) return;
    setInteracting(true);
    try {
      await ipc.browserUserInteract(sessionId, "type", undefined, undefined, typeInput);
      pushToast(`已向焦点元素输入: "${typeInput}"`, "info");
      setTypeInput("");
      // 800ms 后再刷新：给站点的异步渲染 / 受控表单同步留出余量
      setTimeout(() => void fetchState(true), 800);
      // 仅当仍存在有效的网页输入目标时，才把焦点留在输入框（便于连续输入）；
      // 若用户已点击空白处取消聚焦，则不再强行抢回焦点。
      if (focusedTarget) {
        requestAnimationFrame(() => typeInputRef.current?.focus());
      }
    } catch (err: any) {
      pushToast(`输入失败: ${err}`, "error");
    } finally {
      setInteracting(false);
    }
  };

  // 【2026-12-02】按键穿透：把 Backspace / Delete 派发进网页。
  //
  // 触发条件（由输入框 onKeyDown 判定后调用）：外层输入框为空 + 网页有聚焦输入框。
  // 用 keyInFlightRef 丢帧而非时间节流：长按时上一帧未完成就丢弃本次，
  // 既保证响应跟手，又不会堆积 IPC。
  const handleSendKey = async (key: string) => {
    if (!sessionId || keyInFlightRef.current) return;
    keyInFlightRef.current = true;
    try {
      await ipc.browserUserInteract(sessionId, "key", undefined, undefined, key);
      // 删除后 300ms 刷新（比输入的 800ms 短），否则连按删除会感觉"卡住"
      setTimeout(() => void fetchState(true), 300);
    } catch {
      // 静默失败：连按删除时弹 toast 会刷屏，不打扰用户
    } finally {
      keyInFlightRef.current = false;
    }
  };

  // 【2026-12-02】一次性清空网页当前聚焦输入框（Ctrl+Backspace）。
  // 长文本逐字删除要按几十次，清空是必需能力。
  const handleClearWebInput = async () => {
    if (!sessionId) return;
    try {
      const res = await ipc.browserUserInteract(sessionId, "clear");
      if (res?.cleared) {
        setTimeout(() => void fetchState(true), 300);
      } else {
        pushToast("当前网页没有可清空的聚焦输入框", "warning");
      }
    } catch (err: any) {
      pushToast(`清空失败: ${err}`, "error");
    }
  };

  // 【2026-12-02】输入框按键分流（按键穿透的入口）
  //
  // 规则：
  //   1. Enter                 → 发送文字
  //   2. 中文输入法组合中        → 不拦截（否则会破坏拼音输入）
  //   3. Ctrl+Backspace        → 清空网页输入框
  //   4. 退格/Delete 且外层有字 → 浏览器默认删外层自己的字
  //   5. 退格/Delete 且外层为空 → 转发进网页删内容
  //   6. 其他键                → 不干预
  const handleTypeInputKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Enter") {
      void handleSendText();
      return;
    }
    // 中文输入法组合期间（正在拼拼音），所有按键都属于输入法，绝不转发
    if (e.nativeEvent.isComposing) return;

    if (e.ctrlKey && (e.key === "Backspace" || e.key === "Delete")) {
      e.preventDefault();
      void handleClearWebInput();
      return;
    }

    const isDeleteKey = e.key === "Backspace" || e.key === "Delete";
    if (!isDeleteKey) return;
    // 外层还有字 → 交给浏览器默认行为，只删外层内容
    if (typeInput.length > 0) return;

    // 外层已空 → 穿透到网页
    e.preventDefault();
    void handleSendKey(e.key);
  };

  // 关闭浏览器实例
  const handleCloseSession = async () => {
    if (!sessionId) return;
    try {
      await ipc.closeBrowserSession(sessionId);
      pushToast("已关闭浏览器调试实例", "success");
      setDebugState(null);
      setScreenshotUrl(null);
    } catch (err: any) {
      pushToast(`关闭浏览器失败: ${err}`, "error");
    }
  };

  // 唤起独立 Chromium DevTools 调试窗口
  const handleOpenDevtools = async () => {
    if (!sessionId) return;
    try {
      await ipc.browserOpenDevtoolsWindow(sessionId);
      pushToast("已唤起官方 Chromium DevTools 独立调试窗口（享受原生 120fps 渲染与滚动条拖拽）", "info");
    } catch (err: any) {
      pushToast(`唤起独立窗口失败: ${err}`, "error");
    }
  };

  // 滚轮事件：1:1 模式下滚「本地截图视图」，fit 模式才转发给远程网页
  //
  // 修复冲突（2026-12-02）：旧实现无条件把滚轮转发给远程页面，
  // 导致 1:1 放大后想滚本地看细节时，实际滚动的是网页，本地视图纹丝不动。
  // 现在的分流规则符合用户直觉：
  //   - fit 模式：截图完整可见，滚轮无本地可滚内容 → 转发远程滚动网页
  //   - 1:1 模式：截图超出容器，滚轮应滚本地视图（远程滚动改用顶部/底部/滚轮在 fit 下进行）
  const handleViewportWheel = (e: React.WheelEvent) => {
    if (!sessionId) return;
    // 1:1 模式下滚「本地截图视图」，不转发给远程网页
    if (zoomMode === "original") {
      // 保留浏览器对滚动容器的默认滚动行为即可（容器 overflow-auto 会自动处理）。
      // 这里不再 preventDefault，让原生滚动生效；也不再拦截转发。
      return;
    }
    wheelAccumRef.current.dx += e.deltaX;
    wheelAccumRef.current.dy += e.deltaY;

    if (wheelThrottleTimer.current === null) {
      wheelThrottleTimer.current = window.setTimeout(async () => {
        const { dx, dy } = wheelAccumRef.current;
        wheelAccumRef.current = { dx: 0, dy: 0 };
        wheelThrottleTimer.current = null;
        try {
          await ipc.browserUserWheel(sessionId, 720, 480, dx, dy);
          setTimeout(() => void fetchState(true), 250);
        } catch {}
      }, 60);
    }
  };

  // Ctrl + 拖动：本地平移静态截图（不发给网页）
  //
  // 设计意图（用户确认）：1:1 放大后想快速移动到某个局部时，
  // 按 Ctrl 拖动比拖滚动条更顺手，且 Ctrl 是修饰键，误触概率低。
  // 普通拖动仍然透传给网页点击，行为不变。
  const handleViewportMouseDown = (e: React.MouseEvent) => {
    if (!e.ctrlKey) return;
    const el = viewportRef.current;
    if (!el) return;
    e.preventDefault();
    panStateRef.current = {
      active: true,
      justPanned: false,
      startX: e.clientX,
      startY: e.clientY,
      scrollLeft: el.scrollLeft,
      scrollTop: el.scrollTop,
    };
    setPanning(true);
  };

  const handleViewportMouseMove = (e: React.MouseEvent) => {
    const st = panStateRef.current;
    if (!st.active) return;
    const el = viewportRef.current;
    if (!el) return;
    e.preventDefault();
    // 反向补偿：鼠标向右拖 → 视图向左移（内容跟随手指的直觉）
    el.scrollLeft = st.scrollLeft - (e.clientX - st.startX);
    el.scrollTop = st.scrollTop - (e.clientY - st.startY);
  };

  const endViewportPan = () => {
    if (!panStateRef.current.active) return;
    panStateRef.current.active = false;
    panStateRef.current.justPanned = true;
    setPanning(false);
    // 拖动结束后浏览器仍会派发一次 click，用一个短窗口期抑制它，
    // 避免「平移」被误当成「点击网页元素」。
    window.setTimeout(() => {
      panStateRef.current.justPanned = false;
    }, 220);
  };

  // 快捷视口滚动
  const handleScrollAction = async (direction: "down" | "up" | "top" | "bottom") => {
    if (!sessionId || scrolling) return;
    setScrolling(true);
    try {
      const state = await ipc.browserScrollViewport(sessionId, direction);
      setDebugState(state);
      setTimeout(() => void fetchState(true), 250);
    } catch (err: any) {
      pushToast(`滚动失败: ${err}`, "error");
    } finally {
      setScrolling(false);
    }
  };

  // 截取完整长图
  const handleCaptureFullPage = async () => {
    const reqSession = sessionId;
    if (!reqSession || capturingFull) return;
    setCapturingFull(true);
    try {
      pushToast("正在截取全页面长图 (Beyond Viewport)...", "info");
      // 长图比视口截图慢得多，超时给到 30s；同样是为了保证 finally 必达，
      // 否则 capturingFull 永久 true →「全页长图」按钮永久置灰。
      const shot = await withTimeout(
        ipc.browserCaptureScreenshot(reqSession, true),
        30000,
        "截取全页面长图",
      );
      const dataUrl = shot.startsWith("data:") ? shot : `data:image/jpeg;base64,${shot}`;
      // 竞态守卫：长图耗时可达 30s，期间切走 tab 就不该再改画面
      if (targetRef.current !== reqSession) {
        cacheSnapshot(reqSession, { screenshotUrl: dataUrl });
        return;
      }
      setScreenshotUrl(dataUrl);
      pushToast("全页面长图已捕获完成", "success");
    } catch (err: any) {
      if (targetRef.current === reqSession) {
        pushToast(`全页面截屏失败: ${err}`, "error");
      }
    } finally {
      if (targetRef.current === reqSession) setCapturingFull(false);
    }
  };

  // 组件卸载时清理焦点相关状态（浮窗关闭 = 宿主卸载本组件）
  useEffect(() => {
    return () => {
      setFocusedTarget(null);
      setTypeInput("");
    };
  }, []);

  // ---------------------------------------------------------------------------
  // 【2026-12-03 改造】浮窗拖拽 / 缩放 / 最大化（取代原模态遮罩居中卡片）
  //
  // 设计要点：
  //   · 拖拽只绑定标题栏（内容区保持原有交互，Ctrl+拖动仍是平移截图，互不冲突）；
  //   · 位置与尺寸 debounce 持久化到 store → localStorage，重启后保持；
  //   · 窗口 resize 时 clamp 回可视区，避免浮窗跑到屏幕外找不回来。
  // ---------------------------------------------------------------------------
  const PANEL_MIN_W = 720;
  const PANEL_MIN_H = 480;

  const viewportSize = () => ({
    w: typeof window !== "undefined" ? window.innerWidth : 1280,
    h: typeof window !== "undefined" ? window.innerHeight : 800,
  });

  /** 收起模态后的默认几何：居中大窗（等价旧的 max-w-6xl / h-[90vh]） */
  const defaultGeometry = () => {
    const { w, h } = viewportSize();
    const width = Math.min(1152, Math.max(PANEL_MIN_W, w - 48));
    const height = Math.min(Math.round(h * 0.9), Math.max(PANEL_MIN_H, h - 48));
    return {
      left: Math.max(0, Math.round((w - width) / 2)),
      top: Math.max(0, Math.round((h - height) / 2)),
      width,
      height,
    };
  };

  const clampGeometry = (geo: { left: number; top: number; width: number; height: number }) => {
    const { w, h } = viewportSize();
    const width = Math.max(PANEL_MIN_W, Math.min(geo.width, w));
    const height = Math.max(PANEL_MIN_H, Math.min(geo.height, h));
    // 至少保留 80px 在可视区内，防止完全拖出屏幕后无法找回
    const left = Math.min(Math.max(geo.left, 80 - width), w - 80);
    const top = Math.min(Math.max(geo.top, 0), h - 40);
    return { left, top, width, height };
  };

  /**
   * 拖拽/缩放统一用「起始指针 + 起始几何」计算绝对值，避免累加式增量在
   * setState 批处理下丢帧或重复累加（早期写成 dx += delta 时会出现拖拽漂移）。
   */
  const dragOriginRef = useRef<{
    pointerX: number;
    pointerY: number;
    left: number;
    top: number;
    width: number;
    height: number;
    mode: "move" | "resize";
  } | null>(null);

  const [liveGeometry, setLiveGeometry] = useState<{
    left: number;
    top: number;
    width: number;
    height: number;
  } | null>(null);

  /**
   * liveGeometry 的 ref 镜像：onPointerUp 与最后一次 onPointerMove 可能落在
   * 同一个 React 批处理里，此时闭包中的 liveGeometry 还是旧值，
   * 直接用它落盘会丢掉最后一帧位移。用 ref 保证拿到最新几何。
   */
  const liveGeoRef = useRef<{
    left: number;
    top: number;
    width: number;
    height: number;
  } | null>(null);

  const applyLiveGeometry = (geo: { left: number; top: number; width: number; height: number } | null) => {
    liveGeoRef.current = geo;
    setLiveGeometry(geo);
  };

  const [maximized, setMaximized] = useState(false);
  const [preMaxGeometry, setPreMaxGeometry] = useState<{
    left: number;
    top: number;
    width: number;
    height: number;
  } | null>(null);

  const baseGeometry = maximized
    ? { left: 0, top: 0, width: viewportSize().w, height: viewportSize().h }
    : clampGeometry(geometry ?? defaultGeometry());

  const currentGeometry = liveGeometry ?? baseGeometry;

  const beginDrag = (e: React.PointerEvent) => {
    if (maximized) return;
    // 只响应标题栏空白区域，按钮/输入框点击不触发拖拽
    if ((e.target as HTMLElement).closest("button, input, a, select, [data-no-drag='true']")) return;
    e.preventDefault();
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    dragOriginRef.current = {
      pointerX: e.clientX,
      pointerY: e.clientY,
      left: baseGeometry.left,
      top: baseGeometry.top,
      width: baseGeometry.width,
      height: baseGeometry.height,
      mode: "move",
    };
    setLiveGeometry(baseGeometry);
    applyLiveGeometry(baseGeometry);
  };

  const beginResize = (e: React.PointerEvent) => {
    if (maximized) return;
    e.preventDefault();
    e.stopPropagation();
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    dragOriginRef.current = {
      pointerX: e.clientX,
      pointerY: e.clientY,
      left: baseGeometry.left,
      top: baseGeometry.top,
      width: baseGeometry.width,
      height: baseGeometry.height,
      mode: "resize",
    };
    setLiveGeometry(baseGeometry);
    applyLiveGeometry(baseGeometry);
  };

  const onDragMove = (e: React.PointerEvent) => {
    const origin = dragOriginRef.current;
    if (!origin) return;
    const dx = e.clientX - origin.pointerX;
    const dy = e.clientY - origin.pointerY;
    if (origin.mode === "move") {
      applyLiveGeometry(
        clampGeometry({
          left: origin.left + dx,
          top: origin.top + dy,
          width: origin.width,
          height: origin.height,
        }),
      );
    } else {
      applyLiveGeometry(
        clampGeometry({
          left: origin.left,
          top: origin.top,
          width: origin.width + dx,
          height: origin.height + dy,
        }),
      );
    }
  };

  const endDrag = () => {
    if (dragOriginRef.current && liveGeoRef.current) {
      setGeometry(liveGeoRef.current);
    }
    dragOriginRef.current = null;
    applyLiveGeometry(null);
  };

  const toggleMaximize = () => {
    if (maximized) {
      if (preMaxGeometry) setGeometry(preMaxGeometry);
      setMaximized(false);
    } else {
      setPreMaxGeometry(clampGeometry(geometry ?? defaultGeometry()));
      setMaximized(true);
    }
  };

  // 窗口尺寸变化时把浮窗 clamp 回可视区（嵌入独立窗口时由 OS 管理，无需处理）
  useEffect(() => {
    if (embedded) return;
    const onWinResize = () => {
      if (geometry) setGeometry(clampGeometry(geometry));
    };
    window.addEventListener("resize", onWinResize);
    return () => window.removeEventListener("resize", onWinResize);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [embedded, geometry]);

  const filteredElements = (debugState?.elements || []).filter((el) => {
    if (!elementSearch) return true;
    const q = elementSearch.toLowerCase();
    return (
      el.ref_id.toLowerCase().includes(q) ||
      el.tag.toLowerCase().includes(q) ||
      (el.text && el.text.toLowerCase().includes(q)) ||
      (el.placeholder && el.placeholder.toLowerCase().includes(q)) ||
      (el.value && el.value.toLowerCase().includes(q))
    );
  });

  return (
    <div
      className={
        embedded
          ? "flex-1 min-h-0 bg-panel flex flex-col overflow-hidden text-ink relative"
          : "fixed z-50 bg-panel border border-edge rounded-2xl shadow-2xl flex flex-col overflow-hidden text-ink relative"
      }
      style={
        embedded
          ? undefined
          : {
              left: currentGeometry.left,
              top: currentGeometry.top,
              width: currentGeometry.width,
              height: currentGeometry.height,
              boxShadow: "0 24px 64px -12px rgba(0,0,0,.55), 0 0 0 1px rgba(0,0,0,.25)",
            }
      }
      onMouseDown={(e) => {
        // 【2026-12-02】点击面板空白区域时取消输入框焦点：
        // 只要按下点不是输入框本身、也不是「输入」按钮，就解除焦点并清掉目标徽章。
        // 用 onMouseDown 而非 onClick，是为了在焦点自然转移前就处理，避免闪烁。
        const target = e.target as HTMLElement;
        if (target.closest('input, textarea, [contenteditable="true"]')) return;
        // 「输入」按钮需要保持焦点（发送后还会把焦点还给输入框），故排除
        if (target.closest('[data-keep-type-focus="true"]')) return;
        // 网页截图点击由 handleViewportClick 自行决定聚焦/失焦，这里不插手，
        // 否则会先失焦再重聚焦，出现一次可见的闪烁。
        if (target.closest('[data-viewport-shot="true"]')) return;
        if (typeInputRef.current && document.activeElement === typeInputRef.current) {
          typeInputRef.current.blur();
          setFocusedTarget(null);
        }
      }}
    >
        {/* 顶栏 Header：单行 —— Globe 标识 + 连接状态 + 页面标题 + 地址栏 + 操作按钮 */}
        {/* 【2026-12-02 精简】移除原「原生 Chromium 网页调试工作台 / CDP 驱动 · 人工接管」品牌文案、
            会话 ID、提炼模型三块展示性冗余信息，并把原第二层「地址与状态条」合并进来。 */}
        {/* 【2026-12-03】标题栏同时是浮窗拖拽手柄（空白处按下拖动可移动整个面板）。
            嵌入独立窗口时不挂拖拽事件 —— 窗口移动由 WindowHeader 的 data-tauri-drag-region 负责。 */}
        <div
          className={`min-h-13 px-4 py-1.5 border-b border-edge flex items-center gap-2.5 flex-wrap shrink-0 bg-panel2/50 ${
            embedded || maximized ? "" : "cursor-grab active:cursor-grabbing"
          }`}
          onPointerDown={embedded ? undefined : beginDrag}
          onPointerMove={embedded ? undefined : onDragMove}
          onPointerUp={embedded ? undefined : endDrag}
          onPointerCancel={embedded ? undefined : endDrag}
        >
          {/* 拖拽握把（仅浮窗模式显示；独立窗口由系统标题栏承担移动） */}
          {!embedded && (
            <div className="flex flex-col gap-[3px] shrink-0 py-1" title="按住标题栏空白处可拖动窗口">
              <span className="w-3 h-[2px] rounded bg-inkdim/60" />
              <span className="w-3 h-[2px] rounded bg-inkdim/60" />
              <span className="w-3 h-[2px] rounded bg-inkdim/60" />
            </div>
          )}

          <div className="w-8 h-8 rounded-lg bg-accent/15 border border-accent/30 flex items-center justify-center text-accent shrink-0">
            <Globe size={18} />
          </div>

          {debugState ? (
            <>
              {/* 【2026-12-14 定格可见化】原「已连接」绿点在定格时依然在闪，
                  构成「看起来一切正常」的假象。改为展示真实画面年龄。 */}
              <FreshnessChip
                hasState={!!debugState}
                lastSuccessAt={lastRefreshAt}
                lastError={lastErrorMsg}
                rescuing={rescuing}
                onRescue={() => void rescueSnapshot()}
              />
              <span className="font-medium text-ink text-[12.5px] truncate max-w-[180px] shrink" title={debugState.title}>
                {debugState.title || "未命名网页"}
              </span>
              <form
                onSubmit={(e) => {
                  e.preventDefault();
                  void handleManualNavigate();
                }}
                className="flex items-center gap-1.5 flex-1 min-w-[200px] bg-panel px-2.5 py-1 rounded-md border border-edge/60 font-mono text-[11.5px] focus-within:border-accent"
              >
                <Globe size={12} className="shrink-0 text-accent" />
                <input
                  type="text"
                  value={manualUrl || debugState.url}
                  onChange={(e) => setManualUrl(e.target.value)}
                  placeholder="输入新地址回车跳转..."
                  className="bg-transparent border-none text-[11.5px] text-ink outline-none flex-1 min-w-0 truncate font-mono"
                />
                {manualUrl && manualUrl !== debugState.url && (
                  <button
                    type="submit"
                    disabled={navigating}
                    className="px-2 py-0.5 rounded text-[10.5px] bg-accent text-white hover:bg-accent/90 shrink-0 cursor-pointer"
                  >
                    {navigating ? "跳转中…" : "跳转"}
                  </button>
                )}
              </form>
            </>
          ) : (
            <span className="text-[12px] text-inkdim flex-1 min-w-0 truncate">
              网页调试
            </span>
          )}

          <div className="flex items-center gap-1.5 shrink-0">
            {/* 【2026-12-02】主操作常驻：真正重新加载页面（等价 F5） */}
            <button
              onClick={() => void handleReloadPage()}
              disabled={loading}
              className="px-2.5 py-1.5 rounded-lg border border-edge hover:bg-panel3 text-[12px] text-inkdim hover:text-ink flex items-center gap-1.5 transition-colors cursor-pointer disabled:opacity-60 disabled:cursor-not-allowed"
              title={
                lastRefreshAt
                  ? `重新加载当前页面（等价 F5 / Ctrl+R，页面内容会被重置）\n上次刷新：${new Date(lastRefreshAt).toLocaleTimeString()}`
                  : "重新加载当前页面（等价 F5 / Ctrl+R，页面内容会被重置）"
              }
            >
              <RefreshCw size={13} className={loading ? "animate-spin text-accent" : ""} />
              <span>{loading ? "加载中…" : "刷新"}</span>
            </button>

            {/* 「更多」下拉：收敛原本并列的 5 个低频按钮，避免顶栏拥挤换行挤压地址栏 */}
            <div className="relative shrink-0">
              <button
                onClick={() => setShowToolbarMenu((v) => !v)}
                className={`px-2.5 py-1.5 rounded-lg border text-[12px] flex items-center gap-1.5 transition-colors cursor-pointer ${
                  showToolbarMenu
                    ? "border-accent/50 bg-accent/10 text-accent"
                    : "border-edge text-inkdim hover:text-ink hover:bg-panel3"
                }`}
                title="更多：刷新快照 / 独立调试窗口 / 调试日志 / 关闭浏览器"
              >
                <MoreHorizontal size={14} />
                <span>更多</span>
                <ChevronDown
                  size={12}
                  className={showToolbarMenu ? "rotate-180 transition-transform" : "transition-transform"}
                />
              </button>

              {showToolbarMenu && (
                <>
                  {/* 点击遮罩关闭 */}
                  <div className="fixed inset-0 z-40" onClick={() => setShowToolbarMenu(false)} />
                  <div className="absolute right-0 top-full mt-1.5 z-50 w-56 bg-panel border border-edge rounded-xl shadow-2xl py-1.5 text-[12px]">
                    <div className="px-3 py-1 text-[10.5px] text-inkdim uppercase tracking-wide">
                      状态
                    </div>
                    <button
                      onClick={() => { void rescueSnapshot(); setShowToolbarMenu(false); }}
                      disabled={rescuing}
                      className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 disabled:opacity-50 transition-colors cursor-pointer flex items-center gap-2"
                      title="强制丢弃卡死的在飞请求，立即重新读取调试状态与屏幕快照（不重新加载页面，不会清空页面已输入内容）"
                    >
                      <Activity size={12} className={rescuing ? "text-accent shrink-0 animate-pulse" : "text-inkdim shrink-0"} />
                      <span>{rescuing ? "抢救中…" : "刷新快照"}</span>
                      <span className="ml-auto text-[10px] text-inkdim">不重载</span>
                    </button>

                    {debugState && (
                      <button
                        onClick={() => { void handleOpenDevtools(); setShowToolbarMenu(false); }}
                        className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 transition-colors cursor-pointer flex items-center gap-2"
                        title="在系统独立浏览器中打开官方 Chromium DevTools 调试面板（100% 原生 120fps 渲染、拖拽真实滚动条、F12 控制台审查）"
                      >
                        <ExternalLink size={12} className="text-inkdim shrink-0" />
                        <span>独立调试窗口</span>
                      </button>
                    )}

                    <div className="my-1 border-t border-edge/60" />
                    <div className="px-3 py-1 text-[10.5px] text-inkdim uppercase tracking-wide">
                      调试日志
                    </div>
                    <button
                      onClick={() => { void toggleJournal(); setShowToolbarMenu(false); }}
                      className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 transition-colors cursor-pointer flex items-center gap-2"
                      title="开启后开始记录每次 Agent 浏览器交互现场"
                    >
                      <span
                        className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                          journalEnabled ? "bg-emerald-400 animate-pulse" : "bg-inkdim/50"
                        }`}
                      />
                      <span>{journalEnabled ? "关闭调试日志" : "开启调试日志"}</span>
                      {journalEnabled ? (
                        <span className="ml-auto text-[10px] px-1 rounded-full bg-emerald-500/20 text-emerald-300 font-mono">
                          已开启
                        </span>
                      ) : journalTotal > 0 ? (
                        <span className="ml-auto text-[10px] px-1 rounded-full bg-accent/20 text-accent font-mono">
                          {journalTotal}
                        </span>
                      ) : null}
                    </button>

                    {/* 【2026-12-03】独立窗口打开：仅浮窗模式提供（嵌入模式不能再开自己）。
                        打开后会收起浮窗，确保同一时刻只有一处轮询 CDP。 */}
                    {!embedded && api.onOpenDetached && (
                      <>
                        <div className="my-1 border-t border-edge/60" />
                        <button
                          onClick={() => { api.onOpenDetached?.(); setShowToolbarMenu(false); }}
                          className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 transition-colors cursor-pointer flex items-center gap-2"
                          title="在独立系统窗口中打开（可拖到第二块屏幕、与对话并排查看）"
                        >
                          <Maximize2 size={12} className="text-inkdim shrink-0" />
                          <span>独立窗口打开</span>
                          <span className="ml-auto text-[10px] text-inkdim">可并排</span>
                        </button>
                      </>
                    )}

                    {debugState && (
                      <>
                        <div className="my-1 border-t border-edge/60" />
                        <button
                          onClick={() => { void handleCloseSession(); setShowToolbarMenu(false); }}
                          className="w-full px-3 py-1.5 text-left text-red-400 hover:bg-red-500/10 transition-colors cursor-pointer flex items-center gap-2"
                          title="关闭当前浏览器的后台独立进程"
                        >
                          <Trash2 size={12} className="shrink-0" />
                          <span>关闭浏览器</span>
                        </button>
                      </>
                    )}
                  </div>
                </>
              )}
            </div>

            {/* 【2026-12-03】浮窗最大化 / 还原（嵌入独立窗口时由 OS 承担，不显示） */}
            {!embedded && (
              <button
                onClick={toggleMaximize}
                className="p-1.5 rounded-lg text-inkdim hover:text-ink hover:bg-panel3 transition-colors cursor-pointer"
                title={maximized ? "还原窗口大小" : "最大化面板"}
              >
                <Maximize2 size={16} />
              </button>
            )}

            {/* 关闭：浮窗模式收起浮窗；嵌入模式由 WindowHeader 的关闭按钮处理窗口 */}
            {!embedded && (
              <button
                onClick={() => api.onClose?.()}
                className="p-1.5 rounded-lg text-inkdim hover:text-ink hover:bg-panel3 transition-colors cursor-pointer"
                title="关闭面板"
              >
                <X size={18} />
              </button>
            )}
          </div>
        </div>

        {/* 【2026-12-14 定格可见化】画面年龄超过 15s 时常驻明确提示，
            避免用户把旧图当成网页当前状态。纯本地时钟驱动，不触发任何刷新。 */}
        <StaleBanner
          hasState={!!debugState}
          lastSuccessAt={lastRefreshAt}
          lastError={lastErrorMsg}
          rescuing={rescuing}
          onRescue={() => void rescueSnapshot()}
          onReload={() => void handleReloadPage()}
        />

        {/* ------------------------------------------------------------------
            【2026-12-03 新增】会话 tab 条
            语义：只包含用户主动点过「浏览器调试」的会话（白名单），
            Agent 在别的会话用浏览器不会自动出现。× 仅移出面板，不关浏览器进程。
            样式刻意与下方内容分页区分：本行是「实心圆角标签 + 运行绿点」。
        ------------------------------------------------------------------ */}
        <div className="px-3 py-1.5 bg-panel2/70 border-b border-edge/60 flex items-center gap-1.5 overflow-x-auto shrink-0">
          {tabSessions.map((sid) => {
            const s = allSessions.find((x) => x.id === sid);
            const isActive = sid === sessionId;
            const cached = snapshotCache[sid];
            return (
              <div
                key={sid}
                onClick={() => activateSessionTab(sid)}
                className={`group flex items-center gap-1.5 pl-2.5 pr-1.5 py-1 rounded-lg border text-[11.5px] cursor-pointer shrink-0 transition-colors ${
                  isActive
                    ? "bg-accent/15 border-accent/50 text-accent"
                    : "bg-panel border-edge/60 text-inkdim hover:text-ink hover:bg-panel3"
                }`}
                title={`会话：${s?.title || sid}\n点击切换（仅激活会话会刷新）`}
              >
                <Globe size={11} className="shrink-0" />
                <span className="max-w-[150px] truncate">{s?.title || "未知会话"}</span>
                {cached?.capturedAt && !isActive && (
                  <span className="text-[9.5px] text-inkdim/70 font-mono shrink-0">
                    {new Date(cached.capturedAt).toLocaleTimeString().slice(0, 5)}
                  </span>
                )}
                <button
                  onClick={(e) => {
                    // 阻止冒泡：点 × 不应触发切换
                    e.stopPropagation();
                    closeSessionTab(sid);
                  }}
                  className="w-4 h-4 rounded flex items-center justify-center hover:bg-red-500/25 hover:text-red-400 transition-colors cursor-pointer shrink-0"
                  title="仅从面板移出该会话（不会关闭浏览器进程）"
                >
                  <X size={10} />
                </button>
              </div>
            );
          })}
          {tabSessions.length === 0 && (
            <span className="text-[11px] text-inkdim px-1">
              {embedded
                ? "尚无会话 —— 回到主窗口，在目标对话中点「网页调试」即可加入"
                : "尚无会话 —— 在任意对话中点「浏览器调试」即可加入这里"}
            </span>
          )}
        </div>

        {/* 标签页切换行（独立成行，不再与地址栏横向争抢空间）
            注意：Tab 行必须常驻——即使没有活跃浏览器实例，也要能进入「调试日志」查看历史记录。 */}
        <div className="px-4 py-2 bg-panel3/30 border-b border-edge/60 flex items-center gap-1 text-[12px] flex-wrap">
          <button
            onClick={() => setActiveTab("view")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "view"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
          >
            <Monitor size={12} />
            <span>视窗与接管</span>
          </button>
          <button
            onClick={() => setActiveTab("elements")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "elements"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
          >
            <MousePointer size={12} />
            <span>交互元素 (@e)</span>
            {debugState && (
              <span className="text-[10px] px-1 rounded-full bg-panel3 text-inkdim">
                {debugState.elements.length}
              </span>
            )}
          </button>
          <button
            onClick={() => setActiveTab("data")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "data"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
          >
            <List size={12} />
            <span>数据与表格</span>
            {debugState &&
              (debugState.tables?.length || 0) + (debugState.notices?.length || 0) > 0 && (
                <span className="text-[10px] px-1 rounded-full bg-emerald-500/20 text-emerald-400 font-mono">
                  {(debugState.tables?.length || 0) + (debugState.notices?.length || 0)}
                </span>
              )}
          </button>
          <button
            onClick={() => setActiveTab("console")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "console"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
          >
            <Bug size={12} />
            <span>控制台异常</span>
            {debugState && debugState.console_errors.length > 0 && (
              <span className="text-[10px] px-1 rounded-full bg-red-500/20 text-red-400 font-mono">
                {debugState.console_errors.length}
              </span>
            )}
          </button>
          <button
            onClick={() => setActiveTab("network")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "network"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
          >
            <Activity size={12} />
            <span>网络请求异常</span>
            {debugState && debugState.network_errors.length > 0 && (
              <span className="text-[10px] px-1 rounded-full bg-amber-500/20 text-amber-400 font-mono">
                {debugState.network_errors.length}
              </span>
            )}
          </button>
          <button
            onClick={() => setActiveTab("journal")}
            className={`px-3 py-1 rounded text-[11.5px] font-medium transition-colors flex items-center gap-1.5 cursor-pointer ${
              activeTab === "journal"
                ? "bg-accent/20 text-accent shadow-xs"
                : "text-inkdim hover:text-ink hover:bg-panel3"
            }`}
            title="浏览器调试日志：记录每次 Agent 交互时浏览器里有什么、Agent 实际拿到什么"
          >
            <FileText size={12} />
            <span>调试日志</span>
            {journalEnabled ? (
              <span className="text-[10px] px-1 rounded-full bg-emerald-500/20 text-emerald-400 font-mono">
                ON
              </span>
            ) : (
              <span className="text-[10px] px-1 rounded-full bg-panel3 text-inkdim font-mono">OFF</span>
            )}
            {journalTotal > 0 && (
              <span className="text-[10px] px-1 rounded-full bg-accent/20 text-accent font-mono">
                {journalTotal}
              </span>
            )}
          </button>
        </div>


        {/* 内容展示区 */}
        <div className="flex-1 min-h-0 overflow-y-auto p-5">
          {!debugState && activeTab !== "journal" ? (
            <div className="h-full flex flex-col items-center justify-center text-center p-8">
              <div className="w-14 h-14 rounded-2xl bg-panel3 border border-edge flex items-center justify-center text-accent mb-4 shadow-sm">
                <Globe size={28} />
              </div>
              <div className="text-[16px] font-semibold text-ink mb-1.5">当前会话暂无活动的浏览器调试实例</div>
              <div className="text-[12.5px] text-inkdim max-w-[520px] leading-relaxed mb-6">
                当 Agent 在对话中执行 <code className="text-accent bg-panel3 px-1.5 py-0.5 rounded font-mono text-[11.5px]">browser_navigate</code> 工具自测时会自动调起 Chromium；你也可以在下方输入本地或外部网址直接手动调起调试：
              </div>

              {/* 手动打开 URL 输入框 */}
              <div className="w-full max-w-lg flex flex-col gap-3 mb-6">
                <form
                  onSubmit={(e) => {
                    e.preventDefault();
                    void handleManualNavigate();
                  }}
                  className="flex items-center gap-2 bg-panel2 border border-edge/80 focus-within:border-accent p-1.5 rounded-xl shadow-inner transition-colors"
                >
                  <Globe size={15} className="text-inkdim ml-2 shrink-0" />
                  <input
                    type="text"
                    value={manualUrl}
                    onChange={(e) => setManualUrl(e.target.value)}
                    placeholder="输入要调试的 URL，如 127.0.0.1:8080 或 localhost:5173"
                    className="flex-1 bg-transparent border-none text-[13px] text-ink outline-none px-2 font-mono"
                  />
                  <button
                    type="submit"
                    disabled={navigating || !manualUrl.trim()}
                    className="px-4 py-2 rounded-lg bg-accent text-white text-[12.5px] font-medium hover:bg-accent/90 disabled:opacity-50 transition-colors flex items-center gap-1.5 shrink-0 cursor-pointer shadow-xs"
                  >
                    {navigating ? (
                      <>
                        <Loader2 size={13} className="animate-spin" />
                        <span>启动中…</span>
                      </>
                    ) : (
                      <>
                        <ExternalLink size={13} />
                        <span>打开网页</span>
                      </>
                    )}
                  </button>
                </form>

                {/* 常用本地快捷预设 */}
                <div className="flex items-center justify-center gap-2 text-[11px] text-inkdim">
                  <span>快捷填入:</span>
                  {["http://localhost:5173", "http://127.0.0.1:8080", "http://localhost:3000"].map((preset) => (
                    <button
                      key={preset}
                      type="button"
                      onClick={() => void handleManualNavigate(preset)}
                      className="px-2 py-0.5 rounded-md bg-panel3 hover:bg-panel hover:text-ink font-mono transition-colors border border-edge/60 cursor-pointer"
                    >
                      {preset.replace("http://", "")}
                    </button>
                  ))}
                </div>
              </div>

              <div className="flex items-center gap-2">
                <button
                  onClick={() => void rescueSnapshot()}
                  disabled={rescuing}
                  className="px-3.5 py-1.5 rounded-lg border border-edge hover:bg-panel3 text-inkdim hover:text-ink text-[12px] transition-colors flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
                  title="强制丢弃卡死的在飞请求并立即重新检测（与「刷新快照」同一条抢救路径）"
                >
                  <RefreshCw size={13} className={rescuing ? "animate-spin text-accent" : ""} />
                  <span>{rescuing ? "检测中…" : "重新检测活跃实例"}</span>
                </button>
              </div>
            </div>
          ) : activeTab === "journal" ? (
            <div className="h-full flex flex-col gap-3">
              <div className="text-[12px] text-inkdim flex items-center gap-1.5">
                <FileText size={14} className="text-accent" />
                <span>
                  记录每次与 Agent 交互时浏览器里有什么、Agent 实际拿到什么（列表仅元数据，点击查看详情）
                </span>
              </div>
              <div className="flex-1 min-h-0">
                <BrowserJournalPanel enabled={journalEnabled} />
              </div>
            </div>
          ) : debugState ? (
            <>
              {/* Tab 1: 实时视窗与人工接管 */}
              {activeTab === "view" && (
                <div className="flex flex-col h-full gap-4">
                  {/* 【2026-12-02 决策】此处原渲染「页面处于未登录态（理由: url_redirect）」横幅。
                      按用户要求取消 token 缓存流程后，浏览器不再保留登录态、也不再对该状态做提示，
                      页面是否已登录完全由用户直接观察下方网页截图判断，故整块移除。 */}

                  {debugState?.page_state && debugState.page_state.type === "ActionBlocked" && (
                    <div className="p-3 rounded-xl bg-purple-500/10 border border-purple-500/30 flex items-center justify-between gap-3 text-[12px]">
                      <div className="flex items-center gap-2 text-purple-300 font-medium">
                        <AlertCircle size={15} className="shrink-0" />
                        <span>
                          前置阻断弹窗: <strong className="text-white font-semibold">{debugState.page_state.payload.title}</strong> ({debugState.page_state.payload.description})
                        </span>
                      </div>
                      <div className="text-[11.5px] text-purple-300/80">
                        可在下方直接点击选定目标项或通过契约通用后置动作序列自动处理
                      </div>
                    </div>
                  )}

                  {debugState?.page_state && debugState.page_state.type === "Error" && (
                    <div className="p-3 rounded-xl bg-red-500/10 border border-red-500/30 flex items-center justify-between gap-3 text-[12px]">
                      <div className="flex items-center gap-2 text-red-400 font-medium">
                        <AlertCircle size={15} className="shrink-0" />
                        <span>页面不可逆异常: {debugState.page_state.payload.message} (HTTP {debugState.page_state.payload.code ?? "N/A"})</span>
                      </div>
                    </div>
                  )}

                  {/* 【2026-12-14 新增】JS 原生弹窗拦截提示。
                      被测页面的 alert / confirm / prompt 会阻塞整个 target 的 JS 执行，
                      后端已自动按「取消」处理（绝不自动确认，避免误删数据）。
                      这里必须告知用户，否则会出现「点了删除却没反应，不知道为什么」。
                      因为后端是「取后即清」，这条提示只会出现一轮，随后自动消失。 */}
                  {!!debugState?.js_dialogs?.length && (
                    <div className="p-3 rounded-xl bg-amber-500/10 border border-amber-500/30 flex items-start gap-2 text-[12px]">
                      <AlertTriangle size={15} className="shrink-0 text-amber-400 mt-[1px]" />
                      <div className="flex-1 min-w-0">
                        <div className="text-amber-300 font-medium mb-1">
                          页面弹出了原生对话框，已被自动按「取消」处理
                        </div>
                        <ul className="text-amber-200/85 space-y-0.5">
                          {debugState.js_dialogs.map((d, i) => (
                            <li key={i} className="break-words">{d}</li>
                          ))}
                        </ul>
                        <div className="text-[11px] text-amber-200/60 mt-1">
                          若该操作本应确认执行，请改用页面内的自定义按钮，或人工处理。
                        </div>
                      </div>
                    </div>
                  )}

                  {/* 人工接管 + 视窗操作：合并为单行，右侧收敛为「设置」下拉菜单 */}
                  <div className="flex items-center justify-between gap-3 bg-panel2 px-3 py-2 rounded-xl border border-edge">
                    <div className="flex items-center gap-2 flex-1 min-w-0">
                      {focusedTarget && (
                        <span
                          className="text-[10.5px] px-2 py-1 rounded-md bg-emerald-500/15 text-emerald-400 border border-emerald-500/30 shrink-0 max-w-[220px] truncate"
                          title={`${focusedTarget.tag || ""} ${focusedTarget.type || ""} ${focusedTarget.name || ""}`.trim()}
                        >
                          正在输入 → {focusedTarget.placeholder || focusedTarget.name || focusedTarget.tag || "网页输入框"}
                        </span>
                      )}
                      <div className="flex items-center gap-1.5 bg-panel border border-edge rounded-lg px-2.5 py-1 flex-1 min-w-[160px] max-w-[420px]">
                        <Terminal size={12} className="text-inkdim shrink-0" />
                        <input
                          ref={typeInputRef}
                          type="text"
                          value={typeInput}
                          onChange={(e) => setTypeInput(e.target.value)}
                          onKeyDown={handleTypeInputKeyDown}
                          placeholder={
                            focusedTarget
                              ? "回车送入，空框退格删网页内容"
                              : "输入文本打字..."
                          }
                          className="bg-transparent border-none text-[12px] text-ink outline-none flex-1 min-w-0"
                        />
                      </div>
                      <button
                        data-keep-type-focus="true"
                        onClick={() => void handleSendText()}
                        disabled={!typeInput || interacting}
                        className="px-3 py-1.5 rounded-lg bg-accent text-white text-[12px] font-medium hover:bg-accent/90 disabled:opacity-50 transition-colors flex items-center gap-1 cursor-pointer shrink-0"
                      >
                        <Send size={12} />
                        <span>输入</span>
                      </button>
                    </div>

                    {/* 设置下拉：视口滚动 / 长截图 / 缩放 */}
                    <div className="relative shrink-0">
                      <button
                        onClick={() => setShowViewMenu((v) => !v)}
                        className={`px-2.5 py-1.5 rounded-lg border text-[12px] flex items-center gap-1.5 transition-colors cursor-pointer ${
                          showViewMenu
                            ? "border-accent/50 bg-accent/10 text-accent"
                            : "border-edge text-inkdim hover:text-ink hover:bg-panel3"
                        }`}
                        title="视窗操作：滚动 / 长截图 / 缩放"
                      >
                        <Settings size={13} />
                        <span>设置</span>
                        <ChevronDown size={12} className={showViewMenu ? "rotate-180 transition-transform" : "transition-transform"} />
                      </button>

                      {showViewMenu && (
                        <>
                          {/* 点击遮罩关闭 */}
                          <div className="fixed inset-0 z-40" onClick={() => setShowViewMenu(false)} />
                          <div className="absolute right-0 top-full mt-1.5 z-50 w-52 bg-panel border border-edge rounded-xl shadow-2xl py-1.5 text-[12px]">
                            <div className="px-3 py-1 text-[10.5px] text-inkdim uppercase tracking-wide">滚动网页</div>
                            {([
                              { dir: "top", label: "回到顶部", icon: ChevronUp },
                              { dir: "up", label: "上翻一屏", icon: ChevronUp },
                              { dir: "down", label: "下翻一屏", icon: ChevronDown },
                              { dir: "bottom", label: "跳到最底部", icon: ChevronDown },
                            ] as const).map((item) => (
                              <button
                                key={item.dir}
                                onClick={() => { void handleScrollAction(item.dir); setShowViewMenu(false); }}
                                disabled={scrolling}
                                className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 disabled:opacity-50 transition-colors cursor-pointer flex items-center gap-2"
                              >
                                <item.icon size={12} className="text-inkdim shrink-0" />
                                <span>{item.label}</span>
                                {item.dir === "down" && debugState?.viewport?.has_more_down && (
                                  <span className="w-1.5 h-1.5 rounded-full bg-accent animate-pulse ml-auto" />
                                )}
                              </button>
                            ))}

                            <div className="my-1 border-t border-edge/60" />
                            <div className="px-3 py-1 text-[10.5px] text-inkdim uppercase tracking-wide">视窗</div>
                            <button
                              onClick={() => { void handleCaptureFullPage(); setShowViewMenu(false); }}
                              disabled={capturingFull}
                              className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 disabled:opacity-50 transition-colors cursor-pointer flex items-center gap-2"
                            >
                              <Camera size={12} className="text-inkdim shrink-0" />
                              <span>{capturingFull ? "截长图中…" : "全页面长截图"}</span>
                            </button>
                            <button
                              onClick={() => { setZoomMode(zoomMode === "fit" ? "original" : "fit"); setShowViewMenu(false); }}
                              className="w-full px-3 py-1.5 text-left text-ink hover:bg-panel3 transition-colors cursor-pointer flex items-center gap-2"
                            >
                              <Maximize2 size={12} className="text-inkdim shrink-0" />
                              <span>{zoomMode === "fit" ? "切换 1:1 像素" : "切换适应窗口"}</span>
                            </button>
                          </div>
                        </>
                      )}
                    </div>
                  </div>

                  {/* 视窗提示（仅保留下方仍有内容这一有信息量的提示，坐标概览已移除） */}
                  {debugState.viewport?.has_more_down && (
                    <div className="flex items-center gap-2 text-[11.5px] text-amber-400 bg-amber-500/10 border border-amber-500/30 px-3 py-1.5 rounded-lg">
                      <AlertTriangle size={12} className="shrink-0" />
                      <span>
                        网页下方仍有未展示内容（折叠约 {debugState.hidden_elements_count || 0} 个元素），可从「设置」下翻查看
                      </span>
                    </div>
                  )}

                  {/* 屏幕快照与交互视窗 */}
                  {/*
                    【2026-12-02 修复 1:1 显示不全】
                    根因：`overflow-auto` + `items-center justify-center` 组合存在 flexbox 经典陷阱——
                    当内容尺寸大于容器时，flex 居中会把溢出部分推到「滚动原点之外」（负向溢出），
                    导致左侧/上方内容被裁切且滚动条无法到达，表现为「1:1 只能看到局部，拖不动」。

                    解法：按模式分离对齐方式
                    - fit：内容不溢出，居中排版（保持原视觉）
                    - 1:1：改为左上对齐，让内容从滚动原点开始排布，
                           此时 scrollLeft/scrollTop 可完整覆盖全部区域，Ctrl 拖动与滚动条均可抵达任意局部
                  */}
                  <div
                    ref={viewportRef}
                    onWheel={handleViewportWheel}
                    onMouseDown={handleViewportMouseDown}
                    onMouseMove={handleViewportMouseMove}
                    onMouseUp={endViewportPan}
                    onMouseLeave={endViewportPan}
                    className={`flex-1 min-h-[300px] bg-black/40 border border-edge rounded-xl overflow-auto relative ${
                      zoomMode === "fit" ? "flex items-center justify-center p-0" : "p-2"
                    } ${panning ? "cursor-grabbing" : ""}`}
                  >
                    {screenshotUrl ? (
                      <div
                        className={`relative shadow-xl rounded overflow-hidden select-none cursor-crosshair ${
                          zoomMode === "original"
                            ? "w-[1440px] min-w-[1440px]"
                            : "w-full h-full box-border flex items-center justify-center p-2"
                        }`}
                      >
                        {/*
                          【2026-12-02 修复 fit 模式高度不自适应】
                          旧实现用硬编码 `max-h-[58vh]` 限制图片高度，
                          导致容器再高图片也长不大，上下留出大片空白（用户截图实测）。
                          现改为 `max-w-full max-h-full`：以**容器**为约束上限，
                          配合上面的 w-full/h-full 包裹层，图片会随容器尺寸真正自适应，
                          同时 `object-contain` 保持原始宽高比不变形。
                        */}
                        <img
                          src={screenshotUrl}
                          alt="Browser Viewport"
                          data-viewport-shot="true"
                          onClick={handleViewportClick}
                          className={
                            zoomMode === "fit"
                              ? "max-w-full max-h-full object-contain block bg-white"
                              : "block bg-white w-[1440px] max-w-none"
                          }
                        />
                        {clickRipple && (
                          <span
                            style={{ left: clickRipple.x - 12, top: clickRipple.y - 12 }}
                            className="absolute w-6 h-6 rounded-full border-2 border-accent bg-accent/30 animate-ping pointer-events-none"
                          />
                        )}
                      </div>
                    ) : (
                      <div className="text-inkdim text-[13px] flex items-center gap-2">
                        <Loader2 size={16} className="animate-spin text-accent" />
                        <span>正在捕获浏览器快照…</span>
                        <button
                          onClick={() => void fetchState()}
                          className="ml-2 text-accent hover:underline text-[12px] cursor-pointer"
                        >
                          刷新快照
                        </button>
                      </div>
                    )}
                  </div>
                </div>
              )}

              {/* Tab 2: 交互元素 (@e1... Ref Tree) */}
              {activeTab === "elements" && (
                <div className="flex flex-col h-full gap-3">
                  <div className="flex items-center justify-between gap-3">
                    <div className="text-[12px] text-inkdim">
                      系统已将 DOM 压缩提炼为 <strong className="text-ink font-medium">Ref 标识符</strong>（如 <code className="text-accent bg-panel3 px-1 rounded font-mono">@e1</code>），Agent 可基于此进行精准、低 Token 消耗的操作。
                    </div>
                    <div className="flex items-center gap-2 bg-panel2 border border-edge rounded-lg px-2.5 py-1 w-64">
                      <Search size={13} className="text-inkdim" />
                      <input
                        type="text"
                        value={elementSearch}
                        onChange={(e) => setElementSearch(e.target.value)}
                        placeholder="搜索 Tag、Ref 或文本..."
                        className="bg-transparent border-none text-[12px] text-ink outline-none w-full"
                      />
                    </div>
                  </div>

                  <div className="flex-1 min-h-0 overflow-y-auto border border-edge rounded-xl divide-y divide-edge/60 bg-panel2/30">
                    {filteredElements.length === 0 ? (
                      <div className="text-inkdim text-[12px] p-6 text-center">暂无匹配的可交互元素</div>
                    ) : (
                      filteredElements.map((el) => (
                        <div
                          key={el.ref_id}
                          className="p-3 hover:bg-panel3/50 transition-colors flex items-start justify-between gap-3 text-[12px]"
                        >
                          <div className="flex items-start gap-2.5 min-w-0 flex-1">
                            <span className="font-mono font-semibold px-2 py-0.5 rounded bg-accent/15 text-accent border border-accent/30 text-[11px] shrink-0">
                              {el.ref_id}
                            </span>
                            <span className="font-mono text-ink font-medium uppercase px-1.5 py-0.5 rounded bg-panel3 border border-edge text-[10.5px] shrink-0">
                              {el.tag}
                            </span>
                            <div className="flex flex-col gap-0.5 min-w-0 flex-1">
                              {el.text && (
                                <div className="text-ink font-medium truncate" title={el.text}>
                                  文本: {el.text}
                                </div>
                              )}
                              {el.placeholder && (
                                <div className="text-inkdim truncate" title={el.placeholder}>
                                  占位提示: {el.placeholder}
                                </div>
                              )}
                              {el.value && (
                                <div className="text-inkdim font-mono text-[11px] truncate" title={el.value}>
                                  当前取值: {el.value}
                                </div>
                              )}
                              {el.href && (
                                <div className="text-blue-400 font-mono text-[11px] truncate flex items-center gap-1" title={el.href}>
                                  <ExternalLink size={10} className="shrink-0" />
                                  <span>{el.href}</span>
                                </div>
                              )}
                            </div>
                          </div>

                          <div className="flex items-center gap-2 shrink-0">
                            <button
                              onClick={async () => {
                                try {
                                  const res = await ipc.browserUserInteract(sessionId, "click", undefined, undefined, el.ref_id);
                                  // 与截图点击一致：仅当焦点来源可信时才自动聚焦面板输入框
                                  const focus = res?.focus ?? null;
                                  const trusted = !!focus?.editable && (focus.source === "native" || focus.source === "fallback");
                                  if (trusted) {
                                    setFocusedTarget(focus);
                                    requestAnimationFrame(() => typeInputRef.current?.focus());
                                  } else {
                                    // 非输入元素 → 解除焦点，避免后续打字送入错误位置
                                    setFocusedTarget(null);
                                    typeInputRef.current?.blur();
                                  }
                                  pushToast(`已人工触发点击 ${el.ref_id}`, "success");
                                  setTimeout(() => void fetchState(true), 500);
                                } catch (e) {
                                  pushToast(`操作失败: ${e}`, "error");
                                }
                              }}
                              className="px-2.5 py-1 rounded bg-panel hover:bg-accent hover:text-white border border-edge text-[11px] font-medium transition-colors cursor-pointer"
                            >
                              触发点击
                            </button>
                          </div>
                        </div>
                      ))
                    )}
                  </div>
                </div>
              )}

              {/* Tab: 数据与表格概览 */}
              {activeTab === "data" && (
                <div className="flex flex-col h-full gap-4 overflow-y-auto">
                  {/* 页面通知与提示 */}
                  {debugState.notices && debugState.notices.length > 0 && (
                    <div className="flex flex-col gap-2">
                      <div className="text-[12px] font-medium text-ink flex items-center gap-1.5">
                        <AlertTriangle size={14} className="text-amber-400" />
                        <span>页面通知与空状态提示 (Alerts & Notices)</span>
                      </div>
                      <div className="flex flex-col gap-1.5">
                        {debugState.notices.map((n, idx) => (
                          <div
                            key={idx}
                            className="p-2.5 rounded-lg border border-amber-500/30 bg-amber-500/10 text-amber-200 text-[12px] flex items-center gap-2"
                          >
                            <span>ℹ️</span>
                            <span>{n}</span>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}

                  {/* 业务数据表格 */}
                  <div className="flex flex-col gap-2 flex-1 min-h-0">
                    <div className="text-[12px] font-medium text-ink flex items-center gap-1.5">
                      <List size={14} className="text-accent" />
                      <span>检测到的业务数据表格 (Data Tables)</span>
                    </div>

                    {!debugState.tables || debugState.tables.length === 0 ? (
                      <div className="p-8 border border-dashed border-edge rounded-xl text-center text-inkdim text-[12px]">
                        当前视口或页面内未检测到标准表格组件 (table / el-table / vxe-table)
                      </div>
                    ) : (
                      <div className="flex flex-col gap-4">
                        {debugState.tables.map((tbl, idx) => (
                          <div key={idx} className="border border-edge rounded-xl p-3 bg-panel2/50 overflow-x-auto">
                            <div className="text-[11px] font-mono text-inkdim mb-2 font-medium">
                              表格 #{idx + 1}
                            </div>
                            <pre className="font-mono text-[12px] text-ink whitespace-pre-wrap leading-relaxed">
                              {tbl}
                            </pre>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                </div>
              )}

              {/* Tab 3: 控制台异常 */}
              {activeTab === "console" && (
                <div className="flex flex-col h-full gap-3">
                  <div className="text-[12px] text-inkdim flex items-center gap-1.5">
                    <Bug size={14} className="text-red-400" />
                    <span>捕获当前页面的 JavaScript 运行时报错、未捕获 Promise Rejection 与 console.error：</span>
                  </div>

                  <div className="flex-1 min-h-0 overflow-y-auto border border-edge rounded-xl bg-black/30 p-3 font-mono text-[12px] divide-y divide-edge/40">
                    {debugState.console_errors.length === 0 ? (
                      <div className="text-emerald-400/80 p-4 text-center">✅ 控制台未捕获到任何 JavaScript 异常</div>
                    ) : (
                      debugState.console_errors.map((err, idx) => (
                        <div key={idx} className="py-2 text-red-400 leading-relaxed whitespace-pre-wrap break-all">
                          {err}
                        </div>
                      ))
                    )}
                  </div>
                </div>
              )}

              {/* Tab 4: 网络接口异常 */}
              {activeTab === "network" && (
                <div className="flex flex-col h-full gap-3">
                  <div className="text-[12px] text-inkdim flex items-center gap-1.5">
                    <Activity size={14} className="text-amber-400" />
                    <span>捕获当前页面 HTTP 状态码 ≥ 400（如 404/500/502）或失败的网络请求：</span>
                  </div>

                  <div className="flex-1 min-h-0 overflow-y-auto border border-edge rounded-xl bg-black/30 p-3 font-mono text-[12px] divide-y divide-edge/40">
                    {debugState.network_errors.length === 0 ? (
                      <div className="text-emerald-400/80 p-4 text-center">✅ 未捕获到任何接口网络请求错误</div>
                    ) : (
                      debugState.network_errors.map((netErr, idx) => (
                        <div key={idx} className="py-2 text-amber-400 leading-relaxed whitespace-pre-wrap break-all">
                          {netErr}
                        </div>
                      ))
                    )}
                  </div>
                </div>
              )}

            </>
          ) : null}
        </div>

        {/* 右下角缩放手柄（仅浮窗模式；独立窗口由 OS 边框缩放） */}
        {!embedded && !maximized && (
          <div
            onPointerDown={beginResize}
            onPointerMove={onDragMove}
            onPointerUp={endDrag}
            onPointerCancel={endDrag}
            className="absolute right-0 bottom-0 w-4 h-4 cursor-nwse-resize"
            title="拖动调整窗口大小"
            style={{
              background:
                "linear-gradient(135deg, transparent 45%, rgba(148,163,184,.55) 45%, rgba(148,163,184,.55) 55%, transparent 55%, transparent 70%, rgba(148,163,184,.55) 70%, rgba(148,163,184,.55) 80%, transparent 80%)",
            }}
          />
        )}
      </div>
  );
}
