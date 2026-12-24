import { create } from "zustand";
import { listen } from "@tauri-apps/api/event";
import {
  desktopListSessions,
  normalizeSessionClosedPayload,
  normalizeSessionStartedPayload,
} from "./bridge";
import type { DesktopFrozenFrame, DesktopSessionListItem } from "./types";

/**
 * 虚拟桌面调试工作台 —— 独立窗口专用 store（2026-12-24 多 Tab 改造）
 *
 * ## 为什么必须是独立 store
 * 独立 Tauri 窗口是**另一个 JS 上下文**，拥有自己的模块实例与 zustand 存储。
 * 主窗口的 `useStore` 在这里既拿不到数据，也订阅不到变更。
 * （与 `browser-panel/store.ts` 存在的原因完全相同。）
 *
 * ## 🚨 核心纪律一：**只刷新激活 Tab**
 * 本 store **只持有激活会话的数据**，非激活 tab 除了「会话概要」之外不持有任何内容：
 *   · tab 条只存 `tabSessions`（会话键列表）+ `summaries`（标题/PID 等元信息）；
 *   · `DesktopInspector` 全窗口只挂载**一个**实例，`sessionKey` 取 `activeSessionKey`；
 *   · 切 tab 时旧实例被卸载，`DesktopInspector` 内部 `[sessionKey]` 依赖的轮询 effect
 *     自动 cleanup 清掉 `setInterval` —— 「只刷新激活 Tab」由此天然成立，无需额外门禁。
 *
 * 不做 N 实例并行挂载：每次抓图走 `PrintWindow`（单帧数百 ms），
 * N 个实例同时轮询会把隐藏桌面的 GDI 调用串行堵死。
 *
 * ## 🚨 核心纪律二：`activeSessionKey` **绝不可持久化**
 * 虚拟桌面会话是**进程级临时资源**（`HiddenDesktop` + Job Object，随进程销毁），
 * 应用重启后必然失效。若持久化，下次打开窗口就会指向一个死会话，
 * 用户看到的是永久空画面而非「自动发现新会话」。
 * 故开窗一律走探活（见 `initDesktopPanelWindow`）。
 *
 * ## 刻意同步到 localStorage 的只有两项
 *   · `imageEnabled` —— 「想不想看像素」是用户偏好，不该每次开窗都重设
 *   · `toasts` 不持久化（瞬时态）
 */

const IMAGE_ENABLED_KEY = "harness_desktop_panel_image_enabled_v1";

/** 面板内 toast（独立窗口没有主窗口的 toast 容器，需自渲染） */
export interface PanelToast {
  id: string;
  text: string;
  type: "success" | "error" | "info" | "warning";
}

/**
 * 单会话冻结快照（切走时缓存，切回时立即渲染，避免空白干等一轮轮询）。
 *
 * 只存「最后一帧画面 + 元素树 + 采集时刻」，**不存**输入框/折叠态等组件内部态 ——
 * 那些状态语义是「当前正在进行的操作」，跨会话恢复反而危险（见 DesktopInspector 缺陷 A）。
 *
 * 类型定义在 `types.ts` 的 `DesktopFrozenFrame`（与组件共享），此处直接复用。
 */

interface DesktopPanelStore {
  /** 已加入工作台的会话键列表（顺序即 tab 顺序） */
  tabSessions: string[];
  /** 当前激活的会话键；null = 无会话（空态） */
  activeSessionKey: string | null;
  /** 会话元信息（标题/PID），仅用于 tab 条展示 */
  summaries: Record<string, DesktopSessionListItem>;
  /** 切走时冻结的画面缓存，键 = sessionKey */
  snapshotCache: Record<string, DesktopFrozenFrame>;
  /**
   * 用户是否手动指定过要观察的会话（「不强制覆盖」开关）。
   * true = 用户自己选的，Agent 再启动新程序时**不得**把画面切走。
   */
  pinned: boolean;
  /** 「想不想看像素」全局偏好（非会话级）：一次开启，所有 tab 生效 */
  imageEnabled: boolean;
  toasts: PanelToast[];

  /** 激活某会话（须已在 tabSessions 内）。`pin` = 用户手动选择 */
  setActive: (sessionKey: string, pin?: boolean) => void;
  /** 加入工作台并激活（事件自动接管 / 探活填充用，通常 pin=false） */
  joinSession: (item: DesktopSessionListItem, pin?: boolean) => void;
  /** 移出工作台（会话已关闭）。若移出的是激活项，自动切到剩余第一个 */
  leaveSession: (sessionKey: string) => void;
  /** 清空所有会话（用于探活发现全部已死） */
  clearSessions: () => void;
  /** 批量覆盖会话列表（探活/刷新后对齐，保留仍存在的激活项） */
  replaceSessions: (items: DesktopSessionListItem[]) => void;
  /** 缓存某会话被切走时的冻结帧；传 null 表示清除该缓存 */
  cacheSnapshot: (sessionKey: string, frozen: DesktopFrozenFrame | null) => void;
  setImageEnabled: (on: boolean) => void;
  notify: (text: string, type?: PanelToast["type"]) => void;
  dismissToast: (id: string) => void;
}

function loadImageEnabled(): boolean {
  try {
    return localStorage.getItem(IMAGE_ENABLED_KEY) === "1";
  } catch {
    return false;
  }
}

function persistImageEnabled(on: boolean) {
  try {
    localStorage.setItem(IMAGE_ENABLED_KEY, on ? "1" : "0");
  } catch {
    /* 配额或隐私模式异常不影响运行 */
  }
}

/** 生成短随机 id（避免依赖 crypto.randomUUID 的兼容性差异） */
function toastId(): string {
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 7)}`;
}

export const useDesktopPanelStore = create<DesktopPanelStore>((set, get) => ({
  tabSessions: [],
  activeSessionKey: null,
  summaries: {},
  snapshotCache: {},
  pinned: false,
  imageEnabled: loadImageEnabled(),
  toasts: [],

  setActive: (sessionKey, pin = true) => {
    const st = get();
    if (!st.tabSessions.includes(sessionKey)) return;
    set({
      activeSessionKey: sessionKey,
      // 用户手选（pin 默认 true）→ 锁住，后续事件不得覆盖
      pinned: pin,
    });
  },

  joinSession: (item, pin = false) => {
    const key = item.sessionKey;
    if (!key) return;
    const st = get();
    const exists = st.tabSessions.includes(key);

    /**
     * 竞态防护（沿用 DesktopInspectorHost 的既有语义）：
     * 若用户已手动 pin 过某个会话，后半路来的新会话**只进 tab 列表，不抢画面**。
     * 这是「不强制覆盖」的核心 —— Agent 连续启动多个程序时，
     * 用户正盯着的那个不应被切走。
     */
    const shouldTakeOver = !st.pinned || st.activeSessionKey === null;

    set({
      tabSessions: exists ? st.tabSessions : [...st.tabSessions, key],
      summaries: { ...st.summaries, [key]: item },
      activeSessionKey: shouldTakeOver ? key : st.activeSessionKey,
      pinned: shouldTakeOver ? pin : st.pinned,
    });
  },

  leaveSession: (sessionKey) => {
    const st = get();
    if (!st.tabSessions.includes(sessionKey)) return;

    const tabSessions = st.tabSessions.filter((s) => s !== sessionKey);
    const summaries = { ...st.summaries };
    delete summaries[sessionKey];

    // 缓存也要一并清掉，否则「关闭 tab 后重新打开的会话」会拿到上一次的陈旧帧
    const snapshotCache = { ...st.snapshotCache };
    delete snapshotCache[sessionKey];

    const wasActive = st.activeSessionKey === sessionKey;
    set({
      tabSessions,
      summaries,
      snapshotCache,
      activeSessionKey: wasActive ? tabSessions[0] ?? null : st.activeSessionKey,
      // 激活项被关闭导致切换时解除 pin：否则用户再也无法被事件自动接管
      pinned: wasActive ? false : st.pinned,
    });
  },

  clearSessions: () =>
    set({ tabSessions: [], activeSessionKey: null, summaries: {}, snapshotCache: {}, pinned: false }),

  replaceSessions: (items) => {
    const st = get();
    // 去重：后端理论上不会给重复 key，但探活与事件并发时可能出现，防御一下
    const seen = new Set<string>();
    const tabSessions: string[] = [];
    const summaries: Record<string, DesktopSessionListItem> = {};
    for (const it of items) {
      const key = it?.sessionKey;
      if (!key || seen.has(key)) continue;
      seen.add(key);
      tabSessions.push(key);
      summaries[key] = it;
    }

    const activeSessionKey =
      st.activeSessionKey && seen.has(st.activeSessionKey)
        ? st.activeSessionKey
        : tabSessions[0] ?? null;

    // 清掉已消失会话的冻结帧，防缓存泄漏
    const snapshotCache: Record<string, DesktopFrozenFrame> = {};
    for (const [k, v] of Object.entries(st.snapshotCache)) {
      if (seen.has(k)) snapshotCache[k] = v;
    }

    set({
      tabSessions,
      summaries,
      snapshotCache,
      activeSessionKey,
      pinned: activeSessionKey === st.activeSessionKey ? st.pinned : false,
    });
  },

  cacheSnapshot: (sessionKey, frozen) => {
    const st = get();
    if (!frozen) {
      if (!(sessionKey in st.snapshotCache)) return;
      const next = { ...st.snapshotCache };
      delete next[sessionKey];
      set({ snapshotCache: next });
      return;
    }
    set({ snapshotCache: { ...st.snapshotCache, [sessionKey]: frozen } });
  },

  setImageEnabled: (on) => {
    persistImageEnabled(on);
    set({ imageEnabled: on });
  },

  notify: (text, type = "info") =>
    set((s) => ({
      // 上限 4 条：独立窗口体积小，堆太多会盖住操作区
      toasts: [...s.toasts.slice(-3), { id: toastId(), text, type }],
    })),

  dismissToast: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),
}));

/**
 * 初始化独立窗口：注册后端会话事件监听。
 *
 * 返回解绑函数，供组件卸载时清理（StrictMode 双挂载下必须靠它防重复注册）。
 *
 * ## 为什么事件由**独立窗口自己**监听（不再走主窗口转发）
 * 后端 `desktop/api.rs::emit_to_host` 用的是 `app.emit(event, payload)` —— **全局广播**，
 * 不指定 window label。因此独立窗口直接 `listen` 就能收到，
 * 不需要浏览器面板那套 `browser_panel:sync` 双窗口转发。
 * 主窗口浮窗已移除，会话事件的唯一消费者就是本窗口。
 *
 * ## 加载期事件的兜底
 * 窗口 webview 加载完成可能**晚于** Agent 早已发出的 `desktop_launch` 事件，
 * 只靠监听会漏收。故调用方还需配合一次主动探活（见 `DesktopPanelApp`）。
 */
export function initDesktopPanelWindow(): () => void {
  const unlistenStarted = listen("desktop:session_started", (e) => {
    const p = normalizeSessionStartedPayload(e.payload as never);
    if (!p.sessionKey) return; // 无效事件（缺 key）直接忽略，不能把面板切成空 key
    useDesktopPanelStore.getState().joinSession(
      {
        sessionKey: p.sessionKey,
        pid: p.pid,
        windowTitle: p.windowTitle,
        desktopName: p.desktopName,
      },
      false, // 事件自动接管：pin=false，用户后续手选仍可把控制权拿走
    );
  });

  const unlistenClosed = listen("desktop:session_closed", (e) => {
    const key = normalizeSessionClosedPayload(e.payload as never);
    if (!key) return;
    useDesktopPanelStore.getState().leaveSession(key);
  });

  return () => {
    unlistenStarted.then((un) => un()).catch(() => {});
    unlistenClosed.then((un) => un()).catch(() => {});
  };
}

/**
 * 探活兜底：向后端问一次「现在有哪些活跃会话」并对齐 tab 列表。
 *
 * 覆盖两类必然出现的场景：
 *   1. Agent 早已 `desktop_launch` 完，用户后来才打开面板 —— 事件早就发过了，
 *      前端没在监听，不探活就永远空态；
 *   2. 窗口关闭后重新打开 / webview 重载 —— `activeSessionKey` 是内存态、
 *      刻意不持久化，重开后必然为 null，而后端会话其实还活着。
 *
 * ## 为什么只探一次而不是轮询
 * 探活只是「补一次缺失的初始状态」，后续变化由事件流推送。
 * 做成轮询会让「后端暂时不可用」或「本就无会话」的状态被反复请求，属纯噪声，
 * 还会把「用户手动清空选择」自动填回来，与「不强制覆盖」相冲突。
 *
 * 失败静默降级：探活失败/为空只是「暂时没有可看的会话」，属正常态，
 * 弹错会打断用户。
 */
export async function probeDesktopSessions(): Promise<void> {
  try {
    const list = await desktopListSessions();
    const st = useDesktopPanelStore.getState();
    /**
     * 竞态防护：探活期间用户可能已经手动选了会话，或事件已经填好了。
     * 此时**绝不覆盖**用户的 pin —— 只对齐列表，不动激活项。
     */
    if (st.pinned && st.activeSessionKey !== null) {
      const merged = new Map<string, DesktopSessionListItem>();
      for (const it of list) merged.set(it.sessionKey, it);
      for (const [k, v] of Object.entries(st.summaries)) {
        if (!merged.has(k) && st.tabSessions.includes(k)) merged.set(k, v);
      }
      st.replaceSessions(Array.from(merged.values()));
      // replaceSessions 会按列表首项兜底，这里再恢复用户的 pin 目标
      useDesktopPanelStore.setState({
        activeSessionKey: st.activeSessionKey,
        pinned: true,
      });
      return;
    }
    st.replaceSessions(list);
  } catch {
    /* 静默降级：保持现有状态，绝不弹错打断用户 */
  }
}
