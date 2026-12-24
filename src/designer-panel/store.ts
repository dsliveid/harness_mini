/**
 * 设计器面板状态控制器（2026-12-24，2026-12-25 改为单窗口多项目 Tab）。
 *
 * ## 为什么用「共享 hook」而不是像 browser-panel 那样搞独立 zustand store
 * 本面板只有单一消费组件（DesignInspector），没有跨组件订阅需求；
 * 而**两种宿主**（独立窗口 / 主窗口浮窗）必须行为完全一致，
 * 用同一个 hook 就能保证，不必维护两份几乎相同的 store。
 *
 * ## 两层 Tab 模型（关键设计）
 *
 * ```
 * ┌ 项目 Tab 条： [harness_agent] [mygo_chat_agent]   ← 第一层：切项目
 * ├ 产物 Tab 条： [settings-models] [api.md]          ← 第二层：切产物
 * └ 内容区
 * ```
 *
 * - **项目 Tab** 决定「看哪个项目的 docs/design」，切项目会重拉产物清单；
 * - **产物 Tab** 是当前项目下已打开的文件，**按项目隔离**（各自一份）；
 * - 切换项目不清空产物 Tab —— 用户切回来时原来打开的还在（靠 tabsByProject 保存）。
 *
 * 这解决了早期「按 workspace 分片成多个窗口」的问题：开三个项目就有三个
 * 设计器窗口，与用户「像浏览器一样在一个弹窗里加 tab」的预期相悖。
 *
 * ## 🚨 核心纪律：**只有激活 Tab 才刷新**
 *   · 内容只保存「当前激活产物」这一份，切 Tab 时旧内容被覆盖 ——
 *     非激活 Tab 根本不持有数据，也就不存在刷新它的可能；
 *   · 拉取逻辑收敛到**唯一一个 effect**，依赖 [activeTabId, refreshToken, activeProjectPath]；
 *   · 窗口不可见（document.hidden）时 effect 内直接 return；
 *   · 没有任何 setInterval / 轮询。刷新触发只来自 refreshToken 自增。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  designInitSkeleton,
  designListArtifacts,
  designReadArtifact,
  renderKindOf,
} from "./bridge";
import type {
  DesignArtifact,
  DesignArtifactContent,
  DesignArtifactList,
  DesignProjectTab,
  DesignTab,
  DesignerPanelApi,
} from "./types";

export type NotifyFn = (text: string, type?: "success" | "error" | "info" | "warning") => void;

/**
 * Tab id 必须带项目前缀。
 *
 * 为什么：不同项目都有 `screens/settings-models.html` 这种同名文件，
 * 只用 relPath 做 id 会让两个项目的 Tab 撞在一起（切项目后高亮错位）。
 */
function tabIdOf(projectPath: string, relPath: string): string {
  return `design:${projectPath}::${relPath}`;
}

/** 从 tabId 还原 relPath（去掉项目前缀） */
function relPathOfTabId(tabId: string): string {
  const idx = tabId.indexOf("::");
  return idx >= 0 ? tabId.slice(idx + 2) : tabId.replace(/^design:/, "");
}

/** 路径归一化：用于项目去重（与后端 normalize_workspace_key 规则一致） */
export function normalizeWsPath(raw: string): string {
  let s = (raw ?? "").trim().replace(/\\/g, "/");
  while (s.length > 1 && s.endsWith("/")) s = s.slice(0, -1);
  return s.toLowerCase();
}

/** 从绝对路径取项目名 */
export function projectNameOf(path: string): string {
  const n = (path ?? "").trim().replace(/\\/g, "/").replace(/\/+$/, "");
  const seg = n.split("/").filter(Boolean).pop() ?? "";
  return seg || path;
}

/**
 * 设计器控制器。
 *
 * @param workspacePath 会话工作区绝对路径（空字符串表示未知 → 空态）
 * @param notify        toast 注入（主窗口用 pushToast，独立窗口用自带轻量 toast）
 * @param embedded      true = 独立窗口
 * @param onClose       浮窗关闭回调（独立窗口不传）
 * @param enabled       是否启用拉取。浮窗宿主传 show —— 面板关闭时
 *                      **一个请求都不发**（这是「只刷新激活 Tab」之外的第二道门禁：
 *                      连清单都不刷新，避免关闭态的纯噪声读盘）。
 *                      独立窗口恒为 true（窗口存在即应显示内容）。
 */
export function useDesignerController(
  workspacePath: string,
  notify: NotifyFn,
  embedded: boolean,
  onClose?: () => void,
  enabled: boolean = true,
): DesignerPanelApi {
  /**
   * 项目 Tab 列表。第一层 Tab，决定看哪个项目的 docs/design。
   *
   * 初始值由入参 workspacePath 推导（独立窗口从 URL ws 拿，浮窗从当前会话拿）。
   * 后续可通过 openProject 追加（后端 open_design_panel 命中已存在窗口时会发事件）。
   */
  const [projects, setProjects] = useState<DesignProjectTab[]>(() => {
    const ws = (workspacePath ?? "").trim();
    if (!ws) return [];
    return [{ path: ws, name: projectNameOf(ws) }];
  });
  /** 当前激活项目路径（空 = 尚未选定） */
  const [activeProjectPath, setActiveProjectPath] = useState<string>(() =>
    (workspacePath ?? "").trim(),
  );

  /**
   * 各项目的产物 Tab 集合：`归一化路径 → DesignTab[]`。
   *
   * 为什么按项目分开存：切项目再切回来，用户之前打开的产物 Tab 应该还在。
   * 若只用单一 tabs 数组，切项目就得清空，体验断裂。
   */
  const [tabsByProject, setTabsByProject] = useState<Record<string, DesignTab[]>>({});
  /** 各项目的激活产物 tabId */
  const [activeTabByProject, setActiveTabByProject] = useState<Record<string, string | null>>({});

  const projectKey = normalizeWsPath(activeProjectPath);
  /** 当前项目的产物 Tab（派生，不单独存一份避免双写不一致） */
  const tabs = useMemo(() => tabsByProject[projectKey] ?? [], [tabsByProject, projectKey]);
  const activeTabId = activeTabByProject[projectKey] ?? null;

  const [artifacts, setArtifacts] = useState<DesignArtifact[]>([]);
  const [dirExists, setDirExists] = useState(false);
  const [rootRel, setRootRel] = useState("docs/design");
  const [rootPath, setRootPath] = useState("");
  const [effectiveWorkspace, setEffectiveWorkspace] = useState("");
  const [diagnostics, setDiagnostics] = useState<DesignArtifactList["diagnostics"] | null>(null);
  const [content, setContent] = useState<DesignArtifactContent | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [refreshToken, setRefreshToken] = useState(0);

  /** 防竞态：异步返回时若 activeTabId 已变，丢弃这次结果 */
  const activeRef = useRef<string | null>(null);
  activeRef.current = activeTabId;

  const notifyRef = useRef(notify);
  notifyRef.current = notify;

  /**
   * 入参 workspacePath 变化时同步项目列表（浮窗宿主会随会话切换传入新路径）。
   *
   * 只做「追加 + 激活」，不会删除已有项目 Tab —— 用户开过的项目应当保留，
   * 直到他自己关掉。
   */
  useEffect(() => {
    const ws = (workspacePath ?? "").trim();
    if (!ws) return;
    setProjects((prev) => {
      if (prev.some((p) => normalizeWsPath(p.path) === normalizeWsPath(ws))) return prev;
      return [...prev, { path: ws, name: projectNameOf(ws) }];
    });
    setActiveProjectPath((cur) => (cur && cur.trim() ? cur : ws));
  }, [workspacePath]);

  /** 拉取当前项目的产物清单（不涉及 Tab 内容，代价极小） */
  const reloadArtifacts = useCallback(async () => {
    if (!enabled) return;
    if (!activeProjectPath) {
      setArtifacts([]);
      setDirExists(false);
      setRootPath("");
      setEffectiveWorkspace("");
      setDiagnostics(null);
      return;
    }
    try {
      const list = await designListArtifacts(activeProjectPath);
      setArtifacts(list.artifacts);
      setDirExists(list.dirExists);
      setRootRel(list.rootRel);
      setRootPath(list.rootPath);
      setEffectiveWorkspace(list.workspacePath);
      setDiagnostics(list.diagnostics);
      setError(null);
    } catch (e: any) {
      // 清单失败不弹错打断，只落 error 让面板顶部提示（多为工作区路径失效）
      setError(String(e?.message ?? e));
      setArtifacts([]);
    }
  }, [activeProjectPath, enabled]);

  useEffect(() => {
    void reloadArtifacts();
  }, [reloadArtifacts]);

  /**
   * 🔴 唯一的「刷新内容」effect。
   *
   * 依赖只有三项，且**全部与「激活产物 Tab」相关**：
   *   · activeTabId        —— 切换 Tab 才拉，非激活 Tab 永远进不来
   *   · refreshToken       —— 外部事件（Agent 写文件）递增，触发激活 Tab 重读
   *   · activeProjectPath  —— 切项目时路径变了，必须重读（哪怕 tabId 恰好相同）
   *
   * 这里刻意**不依赖 tabs / artifacts**：它们在其它地方变化（如新增 Tab）
   * 不应该导致内容重复拉取。
   */
  useEffect(() => {
    if (!activeTabId || !activeProjectPath || !enabled) {
      setContent(null);
      setLoading(false);
      return;
    }
    // 窗口不可见时完全不发请求（切到别的窗口/最小化不空转）
    if (typeof document !== "undefined" && document.hidden) {
      return;
    }
    const relPath = relPathOfTabId(activeTabId);
    let cancelled = false;
    setLoading(true);
    setError(null);
    void (async () => {
      try {
        const c = await designReadArtifact(activeProjectPath, relPath);
        // 竞态防护：期间用户可能已切走（换 Tab 或换项目），丢弃本次结果
        if (cancelled || activeRef.current !== activeTabId) return;
        setContent(c);
      } catch (e: any) {
        if (cancelled || activeRef.current !== activeTabId) return;
        setContent(null);
        setError(String(e?.message ?? e));
      } finally {
        if (!cancelled && activeRef.current === activeTabId) setLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [activeTabId, refreshToken, activeProjectPath, enabled]);

  const openArtifact = useCallback(
    (relPath: string) => {
      const proj = activeProjectPath;
      const key = normalizeWsPath(proj);
      const meta = artifacts.find((a) => a.relPath === relPath);
      const id = tabIdOf(proj, relPath);
      setTabsByProject((prev) => {
        const list = prev[key] ?? [];
        if (list.some((t) => t.relPath === relPath)) return prev;
        const kindFromPath = (relPath.split(".").pop() ?? "").toLowerCase();
        const tab: DesignTab = {
          id,
          relPath,
          name: meta?.name || relPath.split("/").pop() || relPath,
          category: meta?.category ?? "docs",
          kind: kindFromPath,
        };
        return { ...prev, [key]: [...list, tab] };
      });
      setActiveTabByProject((prev) => ({ ...prev, [key]: id }));
    },
    [artifacts, activeProjectPath],
  );

  const closeTab = useCallback(
    (tabId: string) => {
      const key = normalizeWsPath(activeProjectPath);
      setTabsByProject((prev) => {
        const list = prev[key] ?? [];
        const idx = list.findIndex((t) => t.id === tabId);
        if (idx < 0) return prev;
        const next = list.filter((t) => t.id !== tabId);
        setActiveTabByProject((ap) => {
          if (ap[key] !== tabId) return ap;
          // 与 browser-panel 一致：优先右邻，其次左邻
          return { ...ap, [key]: next[idx]?.id ?? next[idx - 1]?.id ?? null };
        });
        return { ...prev, [key]: next };
      });
    },
    [activeProjectPath],
  );

  const setActive = useCallback(
    (tabId: string) => {
      const key = normalizeWsPath(activeProjectPath);
      setActiveTabByProject((prev) =>
        prev[key] === tabId ? prev : { ...prev, [key]: tabId },
      );
    },
    [activeProjectPath],
  );

  /**
   * 切换项目 Tab。
   *
   * **不清空产物 Tab**：各项目的 Tab 集合分开存，切回来还在。
   * 只重置「内容」，让新的激活 Tab（可能是 null）走正常的拉取流程。
   */
  const setActiveProject = useCallback((path: string) => {
    const p = (path ?? "").trim();
    if (!p) return;
    setContent(null);
    setError(null);
    setActiveProjectPath(p);
  }, []);

  /**
   * 追加一个项目 Tab（后端 open_design_panel 命中已存在窗口时经事件触发）。
   *
   * 已存在则只切换激活，不重复追加 —— 与浏览器面板加会话 Tab 的语义一致。
   */
  const openProject = useCallback((path: string) => {
    const p = (path ?? "").trim();
    if (!p) return;
    setProjects((prev) => {
      if (prev.some((x) => normalizeWsPath(x.path) === normalizeWsPath(p))) return prev;
      return [...prev, { path: p, name: projectNameOf(p) }];
    });
    setContent(null);
    setError(null);
    setActiveProjectPath(p);
  }, []);

  /** 关闭项目 Tab：连带丢弃该项目的产物 Tab 与其缓存 */
  const closeProject = useCallback(
    (path: string) => {
      const key = normalizeWsPath(path);
      setProjects((prev) => {
        const idx = prev.findIndex((x) => normalizeWsPath(x.path) === key);
        if (idx < 0) return prev;
        const next = prev.filter((x) => normalizeWsPath(x.path) !== key);
        setActiveProjectPath((cur) => {
          if (normalizeWsPath(cur) !== key) return cur;
          // 优先右邻，其次左邻
          return next[idx]?.path ?? next[idx - 1]?.path ?? "";
        });
        return next;
      });
      setTabsByProject((prev) => {
        const cp = { ...prev };
        delete cp[key];
        return cp;
      });
      setActiveTabByProject((prev) => {
        const cp = { ...prev };
        delete cp[key];
        return cp;
      });
      setContent(null);
      setError(null);
    },
    [],
  );

  /**
   * 手动刷新：递增令牌触发激活 Tab 重读，同时刷新产物清单。
   *
   * ⚠️ 注意只能递增令牌**一次**。早期实现里 refresh() 与 bumpRefresh() 各递增一次，
   * 会让同一次点击触发两次文件读取（React 批处理下 token 一次跳 2，effect 只跑一次，
   * 但如果未来拆成两次 setState 就会真的拉两次）。这里合并为单一路径。
   */
  const bumpRefresh = useCallback(() => setRefreshToken((n) => n + 1), []);

  const refresh = useCallback(() => {
    bumpRefresh();
    void reloadArtifacts();
  }, [bumpRefresh, reloadArtifacts]);

  /**
   * 默认 Tab：首次拿到清单且没有任何 Tab 时，**优先打开界面原型**。
   *
   * 用户明确要求「最关心的是原型界面，一进弹窗就该看到界面原型」，
   * 因此优先级彻底反转 —— 原型 > 文档。原实现优先 requirements.md，
   * 导致打开面板第一眼是需求文档，与主诉求相反。
   *
   *   1. `screens/*.html` 第一份（按文件名排序，稳定）
   *   2. 任意 html 分类产物
   *   3. `docs/design/requirements.md`
   *   4. 任意 docs 分类的 md
   *   5. 清单第一个
   *
   * **只在当前项目「尚未打开任何产物 Tab」时动作**，绝不覆盖用户已打开的选择。
   * 判据用 `tabs.length === 0`（tabs 已是当前项目的派生值），
   * 因此切到另一个项目时若它还没有 Tab，会自动打开它的原型 —— 这符合预期。
   */
  useEffect(() => {
    if (!activeProjectPath) return;
    if (tabs.length > 0) return;
    if (artifacts.length === 0) return;
    const isHtml = (a: { relPath: string }) => {
      const lower = a.relPath.toLowerCase();
      return lower.endsWith(".html") || lower.endsWith(".htm");
    };
    const prototypes = artifacts
      .filter((a) => a.category === "screens" && isHtml(a))
      .sort((a, b) => a.relPath.localeCompare(b.relPath));
    const preferred =
      prototypes[0] ??
      artifacts.filter(isHtml)[0] ??
      artifacts.find((a) => a.relPath === "docs/design/requirements.md") ??
      artifacts.find(
        (a) => a.category === "docs" && a.relPath.toLowerCase().endsWith(".md"),
      ) ??
      artifacts[0];
    if (preferred) openArtifact(preferred.relPath);
  }, [artifacts, tabs.length, openArtifact, activeProjectPath]);

  /**
   * 一键创建骨架。
   *
   * 创建后清空**当前项目**的 Tab 再刷新：创建前清单必然为空
   * （否则不会有「目录不存在」空态），清空是防御性动作，
   * 保证不会留下指向不存在文件的僵尸 Tab。其它项目的 Tab 不受影响。
   */
  const initSkeleton = useCallback(async () => {
    if (!activeProjectPath) {
      notifyRef.current("尚未确定工作区，无法创建设计骨架", "error");
      return;
    }
    try {
      const r = await designInitSkeleton(activeProjectPath);
      const key = normalizeWsPath(activeProjectPath);
      setTabsByProject((prev) => ({ ...prev, [key]: [] }));
      setActiveTabByProject((prev) => ({ ...prev, [key]: null }));
      setContent(null);
      await reloadArtifacts();
      const msg =
        r.created.length > 0
          ? `已创建 ${r.created.length} 个骨架文件`
          : `骨架已存在，未改动任何文件`;
      notifyRef.current(`${msg}（${r.rootPath}）`, "success");
    } catch (e: any) {
      notifyRef.current(`创建骨架失败：${String(e?.message ?? e)}`, "error");
    }
  }, [activeProjectPath, reloadArtifacts]);

  return useMemo(
    () => ({
      projects,
      activeProjectPath,
      setActiveProject,
      openProject,
      closeProject,
      tabs,
      activeTabId,
      artifacts,
      dirExists,
      rootRel,
      rootPath,
      workspacePath: effectiveWorkspace,
      diagnostics,
      content,
      loading,
      error,
      refreshToken,
      setActive,
      closeTab,
      openArtifact,
      refresh,
      initSkeleton,
      notify: (text, type) => notifyRef.current(text, type),
      embedded,
      onClose,
    }),
    [
      projects,
      activeProjectPath,
      setActiveProject,
      openProject,
      closeProject,
      tabs,
      activeTabId,
      artifacts,
      dirExists,
      rootRel,
      rootPath,
      effectiveWorkspace,
      diagnostics,
      content,
      loading,
      error,
      refreshToken,
      setActive,
      closeTab,
      openArtifact,
      refresh,
      initSkeleton,
      embedded,
      onClose,
    ],
  );
}

/**
 * 判断某个文件变更事件是否属于设计产物目录。
 *
 * 宿主监听 `file_viewer:file_changed` 时用它过滤：
 * 只有命中 `docs/design` 才递增 refreshToken —— 否则 Agent 改任意代码都会
 * 让设计器面板重读文件，属于纯噪声。
 */
export function isDesignPath(path: string | null | undefined): boolean {
  if (!path) return false;
  const p = String(path).replace(/\\/g, "/").toLowerCase();
  return p.includes("docs/design");
}

export { renderKindOf };
