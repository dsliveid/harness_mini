import { create } from "zustand";
import { listen, emit } from "@tauri-apps/api/event";
import { ipc } from "../ipc";
import type { BrowserPanelSnapshot, Session } from "../types";
import type { BrowserContentTab, BrowserPanelSyncPayload } from "./types";

/**
 * 独立浏览器调试窗口专用 store（2026-12-03）。
 *
 * 为什么需要独立 store：
 * 独立 Tauri 窗口是**另一个 JS 上下文**，拥有自己的模块实例与 zustand 存储。
 * 主窗口的 useStore 在这里既拿不到数据，也订阅不到变更。因此本文件提供一套
 * 与主 store 浏览器面板 slice **同构**的最小实现，并通过两条通道与主窗口保持同步：
 *   ① localStorage（同源 index.html 共享）：持久化白名单/激活/内容分页/几何
 *   ② Tauri 事件 `browser_panel:sync`：运行期实时双向同步
 *
 * 刻意**不**同步的内容：
 *   · snapshotCache —— 含 base64 截图，体积大；每个窗口按自己需要拉取
 *   · allSessions   —— 独立窗口启动时自行 listSessions() 拉取
 */

const BROWSER_PANEL_KEY = "harness_browser_inspector_v1";

interface PersistedShape {
  sessions: string[];
  active: string | null;
  contentTab: BrowserContentTab;
}

function loadPersisted(): PersistedShape {
  const fallback: PersistedShape = { sessions: [], active: null, contentTab: "view" };
  try {
    const raw = localStorage.getItem(BROWSER_PANEL_KEY);
    if (!raw) return fallback;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return fallback;
    const sessions: string[] = Array.isArray(parsed.sessions)
      ? Array.from(new Set<string>(parsed.sessions.filter((x: any) => typeof x === "string" && x.length > 0)))
      : [];
    const contentTab: BrowserContentTab =
      typeof parsed.contentTab === "string" &&
      ["view", "elements", "data", "console", "network", "journal"].includes(parsed.contentTab)
        ? parsed.contentTab
        : "view";
    const active =
      typeof parsed.active === "string" && sessions.includes(parsed.active)
        ? parsed.active
        : sessions[0] ?? null;
    return { sessions, active, contentTab };
  } catch {
    return fallback;
  }
}

/**
 * 写回 localStorage，保留主窗口写入的 geometry / open 等字段不被覆盖。
 *
 * ⚠️ 不要在这里写 open:true —— `open` 表示「主窗口浮窗是否展开」，
 * 由主窗口独占管理。独立窗口若把它改成 true，用户下次启动应用时
 * 主窗口会莫名弹出浮窗，与独立窗口并存造成双轮询。
 */
function persistPatch(patch: Partial<PersistedShape>) {
  try {
    const raw = localStorage.getItem(BROWSER_PANEL_KEY);
    const base = raw ? JSON.parse(raw) : {};
    localStorage.setItem(BROWSER_PANEL_KEY, JSON.stringify({ ...base, ...patch }));
  } catch {
    /* 配额或解析异常不影响运行 */
  }
}

export interface PanelToast {
  id: string;
  text: string;
  type: "success" | "error" | "info" | "warning";
}

interface PanelStore {
  tabSessions: string[];
  activeSessionId: string | null;
  allSessions: Session[];
  contentTab: BrowserContentTab;
  snapshotCache: Record<string, BrowserPanelSnapshot>;
  toasts: PanelToast[];
  /** 当前激活会话的唤醒令牌（2026-12-03） */
  wakeToken: number;

  setActive: (sessionId: string) => void;
  closeTab: (sessionId: string) => void;
  setContentTab: (tab: BrowserContentTab) => void;
  cacheSnapshot: (sessionId: string, patch: Partial<BrowserPanelSnapshot>) => void;
  notify: (text: string, type?: PanelToast["type"]) => void;
  dismissToast: (id: string) => void;
  setAllSessions: (sessions: Session[]) => void;
  /** 应用来自主窗口的同步载荷（不广播，避免回声） */
  applyRemoteSync: (payload: BrowserPanelSyncPayload) => void;
}

const initial = loadPersisted();

/** 广播本地变更给主窗口；同步失败不影响本窗口可用性 */
function broadcast(sessions: string[], active: string | null, contentTab: BrowserContentTab) {
  const payload: BrowserPanelSyncPayload = { sessions, active, contentTab, source: "panel" };
  void emit("browser_panel:sync", payload).catch(() => {});
}

export const usePanelStore = create<PanelStore>((set, get) => ({
  tabSessions: initial.sessions,
  activeSessionId: initial.active,
  allSessions: [],
  contentTab: initial.contentTab,
  snapshotCache: {},
  toasts: [],
  wakeToken: 0,

  setActive: (sessionId) => {
    if (!sessionId) return;
    const st = get();
    if (!st.tabSessions.includes(sessionId)) return;
    set({ activeSessionId: sessionId });
    persistPatch({ sessions: st.tabSessions, active: sessionId, contentTab: st.contentTab });
    broadcast(st.tabSessions, sessionId, st.contentTab);
  },

  closeTab: (sessionId) => {
    const st = get();
    const idx = st.tabSessions.indexOf(sessionId);
    if (idx < 0) return;
    const sessions = st.tabSessions.filter((s) => s !== sessionId);
    let active = st.activeSessionId;
    if (active === sessionId) {
      // 与主窗口一致：优先右邻，其次左邻
      active = sessions[idx] ?? sessions[idx - 1] ?? null;
    }
    const cache = { ...st.snapshotCache };
    delete cache[sessionId];
    set({ tabSessions: sessions, activeSessionId: active, snapshotCache: cache });
    persistPatch({ sessions, active, contentTab: st.contentTab });
    broadcast(sessions, active, st.contentTab);
  },

  setContentTab: (tab) => {
    const st = get();
    set({ contentTab: tab });
    persistPatch({ sessions: st.tabSessions, active: st.activeSessionId, contentTab: tab });
    broadcast(st.tabSessions, st.activeSessionId, tab);
  },

  cacheSnapshot: (sessionId, patch) => {
    if (!sessionId) return;
    set((st) => {
      const prev = st.snapshotCache[sessionId];
      return {
        snapshotCache: {
          ...st.snapshotCache,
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

  notify: (text, type = "info") => {
    // 独立窗口无主窗口 toast 容器，这里自带一套轻量 toast（4 秒自动消失）
    const id = `${Date.now()}_${Math.random().toString(36).slice(2, 7)}`;
    set((st) => ({ toasts: [...st.toasts, { id, text, type }] }));
    window.setTimeout(() => {
      set((st) => ({ toasts: st.toasts.filter((t) => t.id !== id) }));
    }, 4000);
  },

  dismissToast: (id) => set((st) => ({ toasts: st.toasts.filter((t) => t.id !== id) })),

  setAllSessions: (sessions) => set({ allSessions: sessions }),

  applyRemoteSync: (payload) => {
    const st = get();
    // 只接受发生变化的部分，避免无谓重渲染
    const sessions = Array.isArray(payload.sessions) ? payload.sessions : st.tabSessions;
    const active = sessions.includes(payload.active ?? "")
      ? payload.active ?? null
      : sessions[0] ?? null;
    const contentTab = payload.contentTab ?? st.contentTab;
    // 唤醒令牌：发生变化才自增，供面板的 effect 捕获
    const nextWake = payload.wakeToken != null && payload.wakeToken !== st.wakeToken
      ? payload.wakeToken
      : st.wakeToken;
    set({ tabSessions: sessions, activeSessionId: active, contentTab, wakeToken: nextWake });
  },
}));

/**
 * 初始化独立窗口的同步监听与初始会话列表。
 * 返回解绑函数，供组件卸载时清理。
 */
export function initPanelWindow(): () => void {
  // ① 初始会话列表（用于 tab 上显示会话名）
  void ipc
    .listSessions()
    .then((sessions) => {
      usePanelStore.getState().setAllSessions(sessions);
      // 顺带清洗：剔除已删除会话的 tab
      const st = usePanelStore.getState();
      const valid = new Set(sessions.map((s) => s.id));
      const kept = st.tabSessions.filter((s) => valid.has(s));
      if (kept.length !== st.tabSessions.length) {
        const active = st.activeSessionId && kept.includes(st.activeSessionId) ? st.activeSessionId : kept[0] ?? null;
        usePanelStore.setState({ tabSessions: kept, activeSessionId: active });
        persistPatch({ sessions: kept, active });
      }
    })
    .catch(() => {});

  // ② 监听主窗口下发的同步载荷（忽略自己发出的回环）
  const unlistenSync = listen<BrowserPanelSyncPayload>("browser_panel:sync", (e) => {
    if (!e.payload) return;
    if (e.payload.source === "panel") return; // 自己发的，跳过
    usePanelStore.getState().applyRemoteSync(e.payload);
  });

  // ③ 会话增删时刷新会话名列表
  const unlistenSessions = listen("sessions:changed", () => {
    void ipc
      .listSessions()
      .then((sessions) => usePanelStore.getState().setAllSessions(sessions))
      .catch(() => {});
  });

  return () => {
    unlistenSync.then((un) => un()).catch(() => {});
    unlistenSessions.then((un) => un()).catch(() => {});
  };
}
