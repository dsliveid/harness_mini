import { useMemo } from "react";
import { useStore } from "../store";
import { BrowserInspector } from "../components/BrowserInspector";
import type { BrowserPanelApi } from "./types";

/**
 * 主窗口内的浏览器调试浮窗宿主（2026-12-03 独立窗口化改造）。
 *
 * 职责：把主 store 的浏览器面板 slice 适配成 BrowserPanelApi 注入给
 * 受控组件 BrowserInspector，并负责浮窗显隐（showBrowserInspector）。
 *
 * 显隐为何放在这一层：
 * 组件本身已不再判断 show（见 BrowserInspector 内的说明），
 * 由宿主决定挂载与否 —— 主窗口按 showBrowserInspector 挂载，
 * 独立窗口则由窗口自身生命周期决定，两种宿主各管各的。
 */
export function BrowserInspectorHost() {
  const show = useStore((s) => s.showBrowserInspector);
  const setShow = useStore((s) => s.setShowBrowserInspector);

  // 订阅浏览器面板 slice 的每一项，任一变化都会重建 api 触发组件重渲染
  const tabSessions = useStore((s) => s.browserInspectorSessions);
  const activeSessionId = useStore((s) => s.browserInspectorActive);
  const allSessions = useStore((s) => s.sessions);
  const contentTab = useStore((s) => s.browserInspectorContentTab);
  const snapshotCache = useStore((s) => s.browserSnapshotCache);
  const geometry = useStore((s) => s.browserInspectorGeometry);
  const setGeometry = useStore((s) => s.setBrowserInspectorGeometry);
  const setActive = useStore((s) => s.setBrowserInspectorActive);
  const closeTab = useStore((s) => s.closeBrowserInspectorSession);
  const setContentTab = useStore((s) => s.setBrowserInspectorContentTab);
  const cacheSnapshot = useStore((s) => s.cacheBrowserSnapshot);
  const pushToast = useStore((s) => s.pushToast);
  // 唤醒令牌：只取「当前激活会话」的那一个，避免其它会话的唤醒误触发本面板
  const wakeToken = useStore((s) =>
    activeSessionId ? s.browserPanelWakeToken[activeSessionId] ?? 0 : 0,
  );

  const api = useMemo<BrowserPanelApi>(
    () => ({
      tabSessions,
      activeSessionId,
      allSessions,
      contentTab,
      snapshotCache,
      geometry,
      wakeToken,
      setGeometry,
      setActive,
      closeTab,
      setContentTab,
      cacheSnapshot,
      notify: pushToast,
      embedded: false,
      onClose: () => setShow(false),
      /**
       * 浮窗内「更多 → 独立窗口打开」。
       * 统一走 store 的 openBrowserDetachedFor —— 它已包含「同步落盘 → 关浮窗 →
       * 建窗口 → 补发同步」的完整时序（只关浮窗不清白名单，独立窗口 tab 全保留），
       * 避免这里再维护一份容易遗漏补发事件的实现。
       */
      onOpenDetached: () => {
        void useStore.getState().openBrowserDetachedFor(activeSessionId || "");
      },
    }),
    [
      tabSessions,
      activeSessionId,
      allSessions,
      contentTab,
      snapshotCache,
      geometry,
      wakeToken,
      setGeometry,
      setActive,
      closeTab,
      setContentTab,
      cacheSnapshot,
      pushToast,
      setShow,
    ],
  );

  if (!show) return null;
  return <BrowserInspector api={api} />;
}
