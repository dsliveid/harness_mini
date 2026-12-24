/**
 * 设计器独立窗口入口（2026-12-24）。
 *
 * 与 browser_panel / desktop_panel 同构：独立 Tauri WebviewWindow（独立 JS 上下文
 * 与渲染进程 → 天然「多进程」），窗口内再多 Tab。
 *
 * 刷新纪律（用户明确要求）：**只刷新激活 Tab**。
 * 实现见 store.ts 的唯一 effect；本文件只多做两件事：
 *   ① 监听 `file_viewer:file_changed`，命中 docs/design 时递增 refreshToken；
 *   ② 窗口不可见时注册 visibilitychange，重新可见时补一次刷新
 *      （否则「隐藏期间 Agent 改了文件、回来后看不到更新」会显得像 bug）。
 */
import { useEffect, useMemo, useState } from "react";
import { emit, listen } from "@tauri-apps/api/event";
import { WindowHeader } from "../components/WindowHeader";
import { ipc } from "../ipc";
import { DesignInspector } from "./DesignInspector";
import { isDesignPath, useDesignerController } from "./store";
import type { DesignPanelToast } from "./types";

export function DesignPanelApp() {
  const [workspacePath, setWorkspacePath] = useState("");
  const [toasts, setToasts] = useState<DesignPanelToast[]>([]);

  const notify = useMemo(
    () =>
      (text: string, type: DesignPanelToast["type"] = "info") => {
        const id = `${Date.now()}_${Math.random().toString(36).slice(2, 7)}`;
        setToasts((prev) => [...prev, { id, text, type }]);
        window.setTimeout(() => {
          setToasts((prev) => prev.filter((t) => t.id !== id));
        }, 4000);
      },
    [],
  );

  /**
   * 工作区来源（2026-12-24 改造为「显式优先」）。
   *
   * 优先级 1：URL 的 `ws` 参数 —— 这是后端开窗时**显式传入**的项目路径，
   *           零猜测、绝对可信。一项目一窗口正是靠它区分的。
   * 优先级 2（兼容旧调用 / 手动开窗）：回落到 listSessions + lastSessionId 推断。
   *
   * 为什么必须显式优先：旧实现纯靠「猜」，在项目 B 里点开设计器时，
   * 猜出来的仍是上次那个项目，于是看到的是别的项目的设计产物。
   */
  useEffect(() => {
    let fromUrl = "";
    try {
      fromUrl = new URLSearchParams(window.location.search).get("ws") ?? "";
    } catch {
      /* 极端环境取不到 query，走回落逻辑 */
    }
    if (fromUrl.trim()) {
      setWorkspacePath(fromUrl);
      return;
    }

    // ── 回落：旧逻辑（取上次查看的会话，其次 settings.lastWorkspacePath）──
    void ipc
      .listSessions()
      .then((sessions) => {
        if (!sessions || sessions.length === 0) {
          // 没有任何 active 会话：回落到全局 lastWorkspacePath，避免空态误报
          void ipc
            .getSettings()
            .then((s) => {
              if (s?.lastWorkspacePath) setWorkspacePath(s.lastWorkspacePath);
            })
            .catch(() => {});
          return;
        }
        let lastId: string | null = null;
        try {
          lastId = localStorage.getItem("harness_mini.lastSessionId");
        } catch {
          /* 隐私模式等场景读不到，忽略 */
        }
        const preferred = (lastId && sessions.find((s) => s.id === lastId)) || sessions[0];
        if (preferred?.workspacePath) {
          setWorkspacePath(preferred.workspacePath);
        } else {
          void ipc
            .getSettings()
            .then((s) => {
              if (s?.lastWorkspacePath) setWorkspacePath(s.lastWorkspacePath);
            })
            .catch(() => {});
        }
      })
      .catch(() => {
        /* 拉取失败保持空态：面板会用 settings / 用户重开窗口兜底，不打断 */
      });
  }, []);

  const api = useDesignerController(workspacePath, notify, true, undefined);

  /**
   * 监听后端「追加项目」事件（单窗口多项目的核心通道）。
   *
   * 场景：设计器窗口已打开，用户在项目 B 里点了「设计器」。
   * 后端发现窗口已存在，不会重建（否则用户已开的 Tab 全丢），
   * 而是 emit `design_panel:open_project`；这里收到后把 B 作为一个 Tab 追加并激活。
   *
   * 这正是与浏览器面板「加会话 Tab」同构的行为。
   */
  useEffect(() => {
    const un = listen<{ workspacePath?: string; projectName?: string }>(
      "design_panel:open_project",
      (e) => {
        const ws = e.payload?.workspacePath;
        if (ws && ws.trim()) api.openProject(ws);
      },
    );
    return () => {
      un.then((f) => f()).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api.openProject]);

  /**
   * 监听文件变更 → 刷新当前项目。
   *
   * 多项目语义下的过滤规则：
   *   · 事件是全局广播（任何项目的 Agent 改文件都会收到）；
   *   · 只有变更路径落在**当前激活项目**下时才刷新 —— 其它项目的改动
   *     不该让当前视图重读（切过去时会重新拉，不需要提前刷）。
   *
   * 注：早期这里是「单 workspace 过滤」，改多项目后必须换成 activeProjectPath。
   */
  useEffect(() => {
    const un = listen<{ path?: string }>("file_viewer:file_changed", (e) => {
      const changed = e.payload?.path;
      if (!isDesignPath(changed)) return;
      const active = (api.activeProjectPath ?? "").trim();
      if (active) {
        const norm = (s: string) => s.replace(/\\/g, "/").toLowerCase().replace(/\/+$/, "");
        if (!norm(String(changed)).includes(norm(active))) return;
      }
      api.refresh();
    });
    return () => {
      un.then((f) => f()).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api.refresh, api.activeProjectPath]);

  /**
   * 窗口从隐藏恢复可见时补一次刷新。
   * 注意：store 的 effect 在 document.hidden 时直接 return（避免后台空转），
   * 因此隐藏期间发生的变化必须在这里补一把，否则用户会觉得「没更新」。
   * 这里只在 hidden → visible 的跃变时刷新，可见状态下的任何重渲染都不触发。
   */
  useEffect(() => {
    let wasHidden = typeof document !== "undefined" ? document.hidden : false;
    const onVis = () => {
      const nowHidden = document.hidden;
      if (wasHidden && !nowHidden) api.refresh();
      wasHidden = nowHidden;
    };
    document.addEventListener("visibilitychange", onVis);
    return () => document.removeEventListener("visibilitychange", onVis);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api.refresh]);

  /** 关闭窗口时通知主窗口，便于其恢复「可再次打开」的入口态 */
  useEffect(() => {
    const onBeforeUnload = () => {
      void emit("design_panel:closed", {}).catch(() => {});
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, []);

  return (
    <div className="h-full flex flex-col bg-panel text-ink text-[13px] overflow-hidden">
      <WindowHeader title="设计器" subtitle={workspacePath || undefined} />
      <DesignInspector api={api} />

      {/* 独立窗口自带轻量 toast（主窗口的 toast 容器不在这个 JS 上下文里） */}
      <div className="fixed bottom-4 right-4 z-[60] flex flex-col gap-2 pointer-events-none">
        {toasts.map((t) => (
          <div
            key={t.id}
            onClick={() => setToasts((prev) => prev.filter((x) => x.id !== t.id))}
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
