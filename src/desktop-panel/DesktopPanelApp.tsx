import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { emit } from "@tauri-apps/api/event";
import { WindowHeader } from "../components/WindowHeader";
import { Monitor, X, ChevronDown } from "../components/Icons";
import { DesktopInspector } from "./DesktopInspector";
import {
  initDesktopPanelWindow,
  probeDesktopSessions,
  useDesktopPanelStore,
} from "./store";
import type { DesktopPanelApi } from "./types";

/**
 * 虚拟桌面调试工作台 —— 独立窗口入口（2026-12-24 多 Tab 改造）
 *
 * 与 `BrowserPanelApp` 同构：窗口壳 + 多 tab + 单个受控组件实例。
 *
 * ## 本文件是**唯一**宿主
 * 主窗口浮窗（`DesktopInspectorHost`）已在本轮改造中删除，
 * 因此「同一时刻只有一处轮询」这件事由架构保证，无需再做双宿主互斥。
 *
 * ## 「只刷新激活 Tab」如何成立
 * 本文件只挂载**一个** `DesktopInspector` 实例，`sessionKey` 取 `activeSessionKey`：
 *   · 切 tab → props.sessionKey 变化 → 组件内部 `[sessionKey]` 依赖的轮询 effect
 *     自动 cleanup 掉旧 `setInterval`，再为新会话建立新定时器；
 *   · 非激活 tab 只存在于 tab 条（仅持有会话元信息），**没有任何实例在跑**。
 * 故「只刷新激活 Tab」是结构性的，不靠额外门禁。
 *
 * ## 为什么 tab 条在本文件而不是组件内
 * `DesktopInspector` 已 40KB+，且它的职责是「观察单个会话」。
 * 多 tab 是**宿主级**概念（窗口里能同时看几个会话），塞进组件会让
 * 「组件不感知宿主形态」这条抽象失效。
 */

/** tab 条软上限：超出后收进「+N」下拉，避免无限横向滚动挤掉操作区 */
const MAX_VISIBLE_TABS = 6;

export function DesktopPanelApp() {
  const tabSessions = useDesktopPanelStore((s) => s.tabSessions);
  const activeSessionKey = useDesktopPanelStore((s) => s.activeSessionKey);
  const summaries = useDesktopPanelStore((s) => s.summaries);
  const pinned = useDesktopPanelStore((s) => s.pinned);
  const imageEnabled = useDesktopPanelStore((s) => s.imageEnabled);
  const toasts = useDesktopPanelStore((s) => s.toasts);

  const setActive = useDesktopPanelStore((s) => s.setActive);
  const leaveSession = useDesktopPanelStore((s) => s.leaveSession);
  const cacheSnapshot = useDesktopPanelStore((s) => s.cacheSnapshot);
  const setImageEnabled = useDesktopPanelStore((s) => s.setImageEnabled);
  const notify = useDesktopPanelStore((s) => s.notify);
  const dismissToast = useDesktopPanelStore((s) => s.dismissToast);

  /** 折叠「+N」溢出下拉 */
  const [overflowOpen, setOverflowOpen] = useState(false);

  /**
   * 初始化：监听后端会话事件 + 一次主动探活。
   *
   * 探活**必须**配合监听一起做，原因见 store 里 `probeDesktopSessions` 的文档：
   * 窗口 webview 加载完成可能晚于 Agent 早已发出的事件，只监听会漏收；
   * 而只探活不监听，则后续新会话不会自动进 tab。
   */
  const probedRef = useRef(false);
  useEffect(() => {
    const unbind = initDesktopPanelWindow();
    if (!probedRef.current) {
      probedRef.current = true;
      void probeDesktopSessions();
    }
    return unbind;
  }, []);

  /* 关闭窗口时通知主窗口，便于其恢复入口态（与 browser_panel 的约定一致） */
  useEffect(() => {
    const onBeforeUnload = () => {
      void emit("desktop_panel:closed", {}).catch(() => {});
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, []);

  /**
   * 宿主注入契约。
   *
   * `getFrozenFrame` / `cacheFrozenFrame` 用 `getState()` 实时读取，
   * **不**订阅 `snapshotCache` —— 否则「每采一帧就写缓存 → 缓存变化触发重渲染」
   * 会形成自循环（BrowserInspector 踩过同一个坑，见其切换 effect 的依赖注释）。
   */
  const api = useMemo<DesktopPanelApi>(
    () => ({
      sessionKey: activeSessionKey,
      notify,
      /**
       * 占满窗口形态。本应用只有独立窗口一个宿主（浮窗已删除），
       * 因此恒为 true —— 让组件内部走 flex-1 布局 + 左右分栏，
       * 而不是固定 560px 的浮窗样式（那会导致内容挤在右上角）。
       */
      embedded: true,
      // 用户手选 tab → pin=true，锁住选择不被后续会话事件覆盖
      onSelectSession: (key) => {
        if (key) setActive(key, true);
      },
      onCloseSession: (key) => leaveSession(key),
      imageEnabled,
      setImageEnabled,
      getFrozenFrame: (key) => useDesktopPanelStore.getState().snapshotCache[key],
      cacheFrozenFrame: (key, frozen) => cacheSnapshot(key, frozen),
    }),
    [activeSessionKey, notify, setActive, leaveSession, imageEnabled, setImageEnabled, cacheSnapshot],
  );

  /** 关闭当前 tab：只移出工作台，**不**关闭后端进程（那是 desktop_close 的职责） */
  const handleCloseTab = useCallback(
    (e: React.MouseEvent, key: string) => {
      e.stopPropagation();
      leaveSession(key);
    },
    [leaveSession],
  );

  /** tab 标题：优先窗口标题，退化到会话键（键通常就是程序名，仍有辨识度） */
  const tabTitle = useCallback(
    (key: string) => {
      const s = summaries[key];
      const t = s?.windowTitle?.trim();
      return t && t.length > 0 ? t : key;
    },
    [summaries],
  );

  const activeTitle = activeSessionKey ? tabTitle(activeSessionKey) : undefined;

  /** 超出软上限的 tab 收进下拉 */
  const visibleTabs = tabSessions.slice(0, MAX_VISIBLE_TABS);
  const overflowTabs = tabSessions.slice(MAX_VISIBLE_TABS);

  return (
    <div className="h-full flex flex-col bg-panel text-ink text-[13px] select-none overflow-hidden">
      <WindowHeader title="虚拟桌面工作台" subtitle={activeTitle} />

      {/* ---------------- 会话 Tab 条 ---------------- */}
      {tabSessions.length > 0 && (
        <div className="h-8 shrink-0 flex items-stretch border-b border-edge/50 bg-panel2 overflow-hidden">
          <div className="flex items-stretch overflow-x-auto flex-1 min-w-0">
            {visibleTabs.map((key) => {
              const isActive = key === activeSessionKey;
              return (
                <div
                  key={key}
                  onClick={() => setActive(key, true)}
                  className={`group shrink-0 max-w-[200px] flex items-center gap-1.5 px-2.5 border-r border-edge/40 cursor-pointer transition-colors ${
                    isActive
                      ? "bg-panel text-ink border-b-2 border-b-accent"
                      : "text-inkdim hover:bg-panel3/60 hover:text-ink"
                  }`}
                  title={tabTitle(key)}
                >
                  <Monitor
                    size={11}
                    className={isActive ? "text-accent shrink-0" : "text-emerald-400/70 shrink-0"}
                  />
                  <span className="truncate text-[11px]">{tabTitle(key)}</span>
                  <button
                    onClick={(e) => handleCloseTab(e, key)}
                    className="shrink-0 p-0.5 rounded opacity-0 group-hover:opacity-100 hover:bg-panel3/80 text-inkdim hover:text-ink transition-all cursor-pointer"
                    title="移出工作台（不会关闭该程序的进程）"
                  >
                    <X size={9} />
                  </button>
                </div>
              );
            })}
          </div>

          {/* 溢出下拉 */}
          {overflowTabs.length > 0 && (
            <div className="relative shrink-0 border-l border-edge/40">
              <button
                onClick={() => setOverflowOpen((v) => !v)}
                className="h-full px-2 flex items-center gap-1 text-[11px] text-inkdim hover:text-ink hover:bg-panel3/60 transition-colors cursor-pointer"
                title={`还有 ${overflowTabs.length} 个会话`}
              >
                +{overflowTabs.length}
                <ChevronDown size={10} className={overflowOpen ? "rotate-180" : ""} />
              </button>
              {overflowOpen && (
                <>
                  <div className="fixed inset-0 z-40" onMouseDown={() => setOverflowOpen(false)} />
                  <div className="absolute right-0 top-8 z-50 w-[220px] bg-panel2 border border-edge/80 rounded-lg shadow-2xl p-1 animate-in fade-in zoom-in-95 duration-100">
                    {overflowTabs.map((key) => (
                      <button
                        key={key}
                        onClick={() => {
                          setActive(key, true);
                          setOverflowOpen(false);
                        }}
                        className="w-full text-left px-2 py-1.5 rounded-md text-[11px] text-ink/90 hover:bg-panel3 hover:text-ink transition-colors flex items-center gap-1.5 cursor-pointer"
                        title={tabTitle(key)}
                      >
                        <Monitor size={10} className="text-emerald-400/70 shrink-0" />
                        <span className="truncate flex-1">{tabTitle(key)}</span>
                        {key === activeSessionKey && (
                          <span className="text-[9px] text-accent shrink-0">激活</span>
                        )}
                      </button>
                    ))}
                  </div>
                </>
              )}
            </div>
          )}

          {/* pin 指示：让用户知道「新会话不会抢走画面」是显式状态，而不是坏掉了 */}
          {pinned && (
            <div
              className="shrink-0 flex items-center px-2 text-[9.5px] text-accent/80 font-mono"
              title="已锁定你手动选择的会话：Agent 再启动新程序时，新会话只进 Tab 列表、不会切走当前画面。关闭该 Tab 或重新选择即可解除。"
            >
              已锁定
            </div>
          )}
        </div>
      )}

      {/* ---------------- 面板本体：仅激活会话一个实例 ---------------- */}
      <div className="flex-1 min-h-0 overflow-hidden">
        {activeSessionKey ? (
          <DesktopInspector api={api} />
        ) : (
          <EmptyState />
        )}
      </div>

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

/**
 * 空态：没有任何活跃虚拟桌面会话。
 *
 * 措辞要点：这**不是**错误态。用户还没让 Agent 启动任何程序时，
 * 或所有程序都已关闭时，本来就是空的。故不用红色、不给「重试」按钮，
 * 只说明「怎么才会有内容」，避免用户以为坏了。
 */
function EmptyState() {
  const refresh = () => void probeDesktopSessions();
  return (
    <div className="h-full flex flex-col items-center justify-center gap-3 px-6 text-center">
      <Monitor size={30} className="text-inkdim/30" />
      <div className="text-[13px] text-inkdim">暂无活跃的虚拟桌面会话</div>
      <p className="text-[11px] leading-relaxed text-inkdim/70 max-w-[420px]">
        当你（或 Agent）调用 <span className="font-mono text-emerald-400/80">desktop_launch</span>{" "}
        启动一个程序后，该会话会自动出现在上方 Tab 条中。
        会话与进程同生命周期：程序退出即从列表消失。
      </p>
      <button
        onClick={refresh}
        className="mt-1 px-2.5 py-1 rounded-md border border-edge/60 bg-panel3/40 text-[11px] text-inkdim hover:text-ink hover:bg-panel3 transition-colors cursor-pointer"
        title="向后端重新询问一次当前活跃会话列表"
      >
        重新检测
      </button>
    </div>
  );
}
