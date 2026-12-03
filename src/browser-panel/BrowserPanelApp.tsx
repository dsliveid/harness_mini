import { useEffect, useMemo } from "react";
import { emit } from "@tauri-apps/api/event";
import { WindowHeader } from "../components/WindowHeader";
import { BrowserInspector } from "../components/BrowserInspector";
import { usePanelStore, initPanelWindow } from "./store";
import type { BrowserPanelApi } from "./types";

/**
 * 独立浏览器调试窗口入口（2026-12-03）。
 *
 * 与主窗口浮窗共用同一个受控组件 BrowserInspector，
 * 区别只在注入的 api：这里接的是 panelStore（独立 zustand 实例），
 * 并且 marked embedded=true —— 由 OS 窗口 + WindowHeader 承担
 * 移动/缩放/最大化/关闭，组件内不再渲染这些控件。
 */
export function BrowserPanelApp() {
  const tabSessions = usePanelStore((s) => s.tabSessions);
  const activeSessionId = usePanelStore((s) => s.activeSessionId);
  const allSessions = usePanelStore((s) => s.allSessions);
  const contentTab = usePanelStore((s) => s.contentTab);
  const snapshotCache = usePanelStore((s) => s.snapshotCache);
  const toasts = usePanelStore((s) => s.toasts);
  const wakeToken = usePanelStore((s) => s.wakeToken);
  const setActive = usePanelStore((s) => s.setActive);
  const closeTab = usePanelStore((s) => s.closeTab);
  const setContentTab = usePanelStore((s) => s.setContentTab);
  const cacheSnapshot = usePanelStore((s) => s.cacheSnapshot);
  const notify = usePanelStore((s) => s.notify);
  const dismissToast = usePanelStore((s) => s.dismissToast);

  // 初始化：拉会话列表 + 监听主窗口同步事件
  useEffect(() => {
    const unbind = initPanelWindow();
    // 关闭窗口时通知主窗口，便于其恢复「可再次打开」的入口态
    const onBeforeUnload = () => {
      void emit("browser_panel:closed", {}).catch(() => {});
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => {
      unbind();
      window.removeEventListener("beforeunload", onBeforeUnload);
    };
  }, []);

  const activeTitle = useMemo(() => {
    const s = allSessions.find((x) => x.id === activeSessionId);
    return s?.title || undefined;
  }, [allSessions, activeSessionId]);

  const api = useMemo<BrowserPanelApi>(
    () => ({
      tabSessions,
      activeSessionId,
      allSessions,
      contentTab,
      snapshotCache,
      wakeToken,
      setActive,
      closeTab,
      setContentTab,
      cacheSnapshot,
      notify,
      embedded: true,
      // 嵌入模式无面板内关闭按钮；窗口关闭走 WindowHeader
      onClose: undefined,
      onOpenDetached: undefined,
    }),
    [
      tabSessions,
      activeSessionId,
      allSessions,
      contentTab,
      snapshotCache,
      wakeToken,
      setActive,
      closeTab,
      setContentTab,
      cacheSnapshot,
      notify,
    ],
  );

  return (
    <div className="h-full flex flex-col bg-panel text-ink text-[13px] select-none overflow-hidden">
      <WindowHeader title="网页调试工作台" subtitle={activeTitle} />

      {/* 嵌入模式的面板本体：flex-1 占满窗口剩余区域 */}
      <BrowserInspector api={api} />

      {/* 独立窗口自带轻量 toast（主窗口的 toast 容器不在这个 JS 上下文里） */}
      <div className="fixed bottom-4 right-4 z-[60] flex flex-col gap-2 pointer-events-none">
        {toasts.map((t) => (
          <div
            key={t.id}
            onClick={() => dismissToast(t.id)}
            className={`pointer-events-auto max-w-[420px] px-3.5 py-2 rounded-lg border text-[12px] shadow-xl cursor-pointer transition-all ${
              t.type === "error"
                ? "bg-red-500/15 border-red-500/40 text-red-300"
                : t.type === "success"
                  ? "bg-emerald-500/15 border-emerald-500/40 text-emerald-300"
                  : t.type === "warning"
                    ? "bg-amber-500/15 border-amber-500/40 text-amber-300"
                    : "bg-panel3 border-edge text-ink"
            }`}
          >
            {t.text}
          </div>
        ))}
      </div>
    </div>
  );
}
