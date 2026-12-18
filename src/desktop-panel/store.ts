import { create } from "zustand";

/**
 * 虚拟桌面调试面板 —— 独立窗口专用 store（2026-12-16 骨架阶段）
 *
 * ⚠️ 与浏览器面板的 store 分工不同，请先看这段再动手：
 *
 * 【主窗口浮窗】的状态**不在这里**，而在 `src/store.ts` 的桌面面板 slice：
 *    showDesktopInspector / setShowDesktopInspector
 *    desktopInspectorSession / setDesktopInspectorSession
 * 原因：浮窗跑在主窗口的 JS 上下文里，直接用主 store 最省事，
 * 也避免两套状态互相同步（BrowserInspectorHost 也是这个模式）。
 *
 * 【独立窗口】才需要本文件 —— 独立 Tauri 窗口是**另一个 JS 上下文**，
 * 拥有自己的模块实例与 zustand 存储，主窗口的 useStore 在这里取到的是空值
 * （这是 browser-panel/store.ts 存在的同一原因）。
 *
 * 【当前状态】独立窗口宿主（`DesktopPanelApp` + `open_desktop_panel` 命令）
 * 尚未实现 —— 计划步骤 9 才落地后端命令，步骤 10/11 才做前端双宿主。
 * 故本文件只提供**可直接接线的极简骨架**：会话键 + 显隐，不做跨窗口事件同步，
 * 等真正需要独立窗口时再照 browser-panel/store.ts 补 emit/listen 与 localStorage。
 *
 * 为什么现在就要留这个文件：`DesktopInspector` 的宿主契约（DesktopPanelApi）
 * 已经是「状态由外注入」的形态，两种宿主只需各自提供 api 对象。
 * 提前把独立宿主的状态位定好，后续接线无需改动组件本身。
 */

const DESKTOP_PANEL_KEY = "harness_desktop_inspector_v1";

interface DesktopPanelState {
  /** 本窗口当前观察的虚拟桌面会话键；null = 未选择 */
  sessionKey: string | null;
  setSessionKey: (key: string | null) => void;
  /** 独立窗口内的本地 toast（独立窗口没有主窗口的 toast 容器） */
  toast: { text: string; type: "success" | "error" | "info" | "warning"; at: number } | null;
  notify: (text: string, type?: "success" | "error" | "info" | "warning") => void;
  dismissToast: () => void;
}

function loadSessionKey(): string | null {
  try {
    const raw = localStorage.getItem(DESKTOP_PANEL_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    return typeof parsed?.sessionKey === "string" && parsed.sessionKey ? parsed.sessionKey : null;
  } catch {
    return null;
  }
}

function persistSessionKey(sessionKey: string | null) {
  try {
    localStorage.setItem(DESKTOP_PANEL_KEY, JSON.stringify({ sessionKey }));
  } catch {
    /* 配额或解析异常不影响运行 */
  }
}

export const useDesktopPanelStore = create<DesktopPanelState>((set) => ({
  sessionKey: loadSessionKey(),
  setSessionKey: (key) => {
    set({ sessionKey: key });
    persistSessionKey(key);
  },
  toast: null,
  notify: (text, type = "info") => set({ toast: { text, type, at: Date.now() } }),
  dismissToast: () => set({ toast: null }),
}));
