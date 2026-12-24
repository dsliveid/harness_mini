/**
 * 设计器受控面板（2026-12-24，2026-12-24 二次重构为「原型优先」布局）。
 *
 * 设计纪律（与 BrowserInspector / DesktopInspector 一致）：
 *   · **本组件不判断显隐**。挂载即渲染，由宿主决定何时挂载。
 *   · 全部数据与动作来自 `api`，组件不直接 invoke、不直接读 store。
 *
 * ## 本版布局取舍（用户明确要求）
 * 「最关心的是界面原型；规范、文档等是次要内容，点击展开」。
 * 因此布局对标浏览器调试面板，但做了针对性的主次分层：
 *
 *   ┌──────────────────────────────────────────────┐
 *   │ WindowHeader（独立窗口由 OS 窗口承担）           │
 *   ├──────────┬───────────────────────────────────┤
 *   │ 侧栏      │  Tab 条（原型标签在前）             │
 *   │ ├界面原型 │───────────────────────────────────┤
 *   │ │  ▸ 登录 │                                   │
 *   │ │  ▸ 设置 │      iframe 原型预览（主区域）      │
 *   │ ├设计文档 │      （可切 1440/1024/768/375）     │
 *   │ ├流程     │                                   │
 *   │ └校验报告 │                                   │
 *   └──────────┴───────────────────────────────────┘
 *
 * 三条关键规则：
 *   1. **默认激活原型**：默认 Tab 由 store 选中 `screens/*.html` 的第一份，
 *      而不是 requirements.md —— 打开面板第一眼就是界面，不是文档。
 *   2. **分组折叠**：界面原型组默认展开，设计文档 / 流程 / 校验报告默认折叠，
 *      点分组标题才展开。次要内容不占视觉重量。
 *   3. **侧栏可整体收起**：让原型真正铺满窗口（看整体布局时很有用）。
 *
 * ## 「只刷新激活 Tab」不受影响
 * 拉取逻辑仍然全在 store 的唯一 effect 里；本组件只负责渲染激活 Tab 的内容。
 * iframe 的 key 绑定 relPath + refreshToken，切 Tab 或刷新时重建，
 * 非激活 Tab 根本不持有内容，因此不存在后台 iframe 空转。
 */
import { useEffect, useMemo, useState } from "react";
import { Markdown } from "../components/Markdown";
import {
  X,
  RefreshCw,
  FileText,
  Layout,
  AlertTriangle,
  Loader2,
  BookOpen,
  ChevronDown,
  ChevronRight,
  Monitor,
  ScrollText,
  PanelLeftClose,
  PanelLeft,
  FolderTree,
} from "../components/Icons";
import { renderKindOf } from "./bridge";
import type { DesignCategory, DesignerPanelApi } from "./types";

/** 分组展示名。界面原型放第一位，与「原型优先」定位一致。 */
const CATEGORY_LABEL: Record<DesignCategory, string> = {
  screens: "界面原型",
  docs: "设计文档",
  flows: "流程",
  reports: "校验报告",
};

/** 分组顺序：原型 → 文档 → 流程 → 报告（次要内容依次靠下）。 */
const CATEGORY_ORDER: DesignCategory[] = ["screens", "docs", "flows", "reports"];

/**
 * 分组默认展开状态。
 *
 * 只有界面原型默认展开 —— 这是「主内容」；其余全部折叠，需要时点开。
 * 刻意用常量而非从 artifacts 推导：用户手动的展开/折叠状态必须稳定，
 * 不能因为清单刷新（例如 Agent 写了新文件）就被重置。
 */
const DEFAULT_EXPANDED: Record<DesignCategory, boolean> = {
  screens: true,
  docs: false,
  flows: false,
  reports: false,
};

/** 原型预览的视口宽度预设：null = 铺满；其余为固定宽度居中显示。 */
const VIEWPORT_PRESETS: { label: string; width: number | null }[] = [
  { label: "满宽", width: null },
  { label: "1440", width: 1440 },
  { label: "1024", width: 1024 },
  { label: "768", width: 768 },
  { label: "375", width: 375 },
];

function formatBytes(n: number): string {
  if (!n) return "0 B";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(2)} MB`;
}

/** 是否为可 iframe 渲染的原型文件 */
function isPrototype(a: { relPath: string; category: string }): boolean {
  const lower = a.relPath.toLowerCase();
  return a.category === "screens" && (lower.endsWith(".html") || lower.endsWith(".htm"));
}

/**
 * 注入到原型的导航桥接脚本（2026-12-24）。
 *
 * ## 要解决什么
 * 原型是一个独立 iframe 文档，里面的导航菜单（`.nav-item`、`<a href>` 等）
 * 点了只会跳 iframe 自己（甚至 404，因为 srcDoc 没有真实的文件上下文），
 * 无法切换设计器面板的 Tab。用户期望的是「点原型里的菜单 → 面板切到那个界面」。
 *
 * ## 怎么做
 * 在原型里注入一段脚本，捕获所有可能的导航点击，识别出目标界面（screenId 或文件名），
 * 用 `window.parent.postMessage` 回传给宿主面板，由面板决定打开哪个 Tab。
 *
 * ## 为什么用 postMessage 而不是直接改 parent
 * iframe 带 `sandbox="allow-scripts"`（**故意不给 allow-same-origin**，
 * 否则脚本能读写宿主 localStorage 等能力，等于自破防线）。
 * 因此跨文档只能走 postMessage 这条标准通道。
 *
 * ## 目标界面的三种识别方式（按可靠性排序）
 * 1. `data-screen="SCREEN-003"` —— 最可靠，显式声明
 * 2. `data-target="settings-network"` —— 中间态，声明目标文件名
 * 3. `href="settings-network.html"` —— 兜底，从链接推断
 */
const NAV_BRIDGE_SCRIPT = `
<script>
(function () {
  var MSG = "harness-design-nav";
  function send(payload) {
    try { parent.postMessage(Object.assign({ source: MSG }, payload), "*"); } catch (e) {}
  }
  // 从元素自身或最近的祖先上收集导航线索
  function resolveTarget(el) {
    var node = el;
    var guard = 0;
    while (node && node !== document.body && guard++ < 6) {
      if (!node.getAttribute) { node = node.parentNode; continue; }
      var sid = node.getAttribute("data-screen");
      if (sid) return { screenId: sid };
      var tgt = node.getAttribute("data-target");
      if (tgt) return { target: tgt };
      var href = node.getAttribute("href");
      if (href && href !== "#" && !/^(https?:|mailto:|javascript:)/i.test(href)) {
        return { href: href };
      }
      node = node.parentNode;
    }
    return null;
  }
  document.addEventListener("click", function (ev) {
    var el = ev.target;
    if (!el) return;
    var info = resolveTarget(el);
    if (!info) return;
    // 阻止默认：srcDoc 下相对链接触发的是「about:srcdoc/xxx」的无效跳转
    ev.preventDefault();
    ev.stopPropagation();
    send(info);
  }, true);
  // 加载完通知一次，便于宿主知道桥接已就绪
  send({ ready: true });
})();
</script>
`;

/**
 * 把桥接脚本插入原型 HTML。
 *
 * 插入点选在 `</body>` 之前（若没有 body 则追加到末尾），
 * 保证 DOM 已存在、且不破坏原有文档结构。
 */
function injectNavBridge(html: string): string {
  const idx = html.toLowerCase().lastIndexOf("</body>");
  if (idx >= 0) {
    return html.slice(0, idx) + NAV_BRIDGE_SCRIPT + html.slice(idx);
  }
  return html + NAV_BRIDGE_SCRIPT;
}

/**
 * 子分组名的友好化映射。
 *
 * 只收录「一眼看不出含义」的常见前缀；未命中的直接用原前缀，
 * 这样新模块（如 `order-*`）无需改代码就能显示为组。
 */
const SUBGROUP_LABEL: Record<string, string> = {
  settings: "设置",
  setting: "设置",
  login: "登录",
  auth: "登录鉴权",
  user: "用户",
  order: "订单",
  home: "首页",
  dashboard: "仪表盘",
  admin: "管理后台",
  common: "公共",
  shared: "公共",
};

/** 子分组默认是否展开：组内 ≤ 4 个时展开，避免折叠后还要多点一次。 */
function isSubExpandedDefault(count: number): boolean {
  return count <= 4;
}

/**
 * 侧栏单个产物行（原型与文档共用）。
 *
 * 抽成组件而非内联 map：它现在要在「二级分组内」和「平铺」两种位置复用，
 * 且缩进层级不同（indent），内联会重复三份几乎相同的 JSX。
 */
function PrototypeRow({
  artifact,
  isActive,
  isOpened,
  indent,
  onOpen,
}: {
  artifact: { relPath: string; name: string; category: string; sizeBytes: number };
  /** 是否为**当前正在查看**的产物 —— 侧栏唯一允许高亮的状态 */
  isActive: boolean;
  /** 是否已打开为 Tab（可能不是当前查看的）—— 只用一个小圆点提示，不高亮 */
  isOpened: boolean;
  /** 左缩进级别（对应 pl-4 / pl-5 等，用 tailwind 安全类） */
  indent: 4 | 5;
  onOpen: (relPath: string) => void;
}) {
  const proto = isPrototype(artifact);
  const isScreens = artifact.category === "screens";
  const paddingLeft = indent === 5 ? "pl-5" : "pl-4";
  return (
    <button
      onClick={() => onOpen(artifact.relPath)}
      className={`w-full text-left ${paddingLeft} pr-2 py-1.5 text-[11.5px] transition-colors cursor-pointer flex items-center gap-1.5 ${
        isActive ? "text-accent bg-accent/10" : "text-ink/85 hover:bg-panel3 hover:text-ink"
      }`}
      title={`${artifact.relPath}\n${formatBytes(artifact.sizeBytes)}`}
    >
      {proto ? (
        <Monitor size={11} className="shrink-0 opacity-70" />
      ) : isScreens ? (
        <Layout size={11} className="shrink-0 opacity-70" />
      ) : (
        <FileText size={11} className="shrink-0 opacity-70" />
      )}
      <span className="truncate flex-1">{artifact.name}</span>
      {/* 已打开但非当前：用极轻的圆点提示，避免与选中态混淆 */}
      {isOpened && !isActive && (
        <span className="w-1 h-1 rounded-full bg-inkdim/50 shrink-0" title="已在标签中打开" />
      )}
    </button>
  );
}

export function DesignInspector({ api }: { api: DesignerPanelApi }) {
  const {
    projects,
    activeProjectPath,
    setActiveProject,
    closeProject,
    tabs,
    activeTabId,
    artifacts,
    content,
    loading,
    error,
    dirExists,
    rootRel,
    rootPath,
    workspacePath,
    diagnostics,
  } = api;

  const activeTab = useMemo(() => tabs.find((t) => t.id === activeTabId) ?? null, [tabs, activeTabId]);

  /**
   * 已打开 Tab 的 relPath 集合。
   *
   * ⚠️ 只用于「是否已打开」这类**辅助提示**（如 Tab 条上的小圆点），
   * **不能**用它做侧栏选中态 —— 那样所有打开过的文件都会同时高亮，
   * 用户根本看不出「当前正在看的是哪一个」。选中态必须只跟 activeTabId 走。
   */
  const openPaths = useMemo(() => new Set(tabs.map((t) => t.relPath)), [tabs]);

  /** 当前激活 Tab 的 relPath：侧栏唯一的「选中」判定依据 */
  const activePath = useMemo(
    () => tabs.find((t) => t.id === activeTabId)?.relPath ?? null,
    [tabs, activeTabId],
  );

  /** 侧栏整体是否展开（收起后原型铺满窗口） */
  const [sidebarOpen, setSidebarOpen] = useState(true);
  /** 各分组的展开状态（初值见 DEFAULT_EXPANDED） */
  const [expanded, setExpanded] = useState<Record<DesignCategory, boolean>>({ ...DEFAULT_EXPANDED });
  /** 子分组（原型按前缀归组）的展开状态，key = 组名 */
  const [subExpanded, setSubExpanded] = useState<Record<string, boolean>>({});
  /** 原型预览视口宽度：null = 铺满 */
  const [viewportWidth, setViewportWidth] = useState<number | null>(null);

  const grouped = useMemo(() => {
    const map = new Map<DesignCategory, typeof artifacts>();
    for (const c of CATEGORY_ORDER) map.set(c, []);
    for (const a of artifacts) {
      const cat = (CATEGORY_ORDER.includes(a.category) ? a.category : "docs") as DesignCategory;
      map.get(cat)!.push(a);
    }
    // 原型组内按文件名排，保证切原型时顺序稳定
    map.get("screens")!.sort((a, b) => a.relPath.localeCompare(b.relPath));
    return map;
  }, [artifacts]);

  /**
   * 原型的层级分组（2026-12-24）。
   *
   * 为什么需要：真实项目里原型往往是**一个功能域一个文件**
   * （如 `settings-models / settings-network / settings-shell …` 共 8 个平铺文件）。
   * 平铺展示时用户看不出它们属于同一模块，也难判断哪些还没做。
   *
   * 分组规则（取文件名去掉扩展名后的第一个 `-` / `_` 前缀）：
   *   `settings-models.html` / `settings-network.html` → 组 `settings`
   *   `login.html`                                    → 无前缀，散列
   * 组名会做友好化（settings → 设置），并统计数量。
   */
  const prototypeTree = useMemo(() => {
    const screens = grouped.get("screens") ?? [];
    const groupedByPrefix = new Map<string, typeof screens>();
    const loose: typeof screens = [];

    for (const a of screens) {
      const base = a.relPath.split("/").pop() ?? a.relPath;
      const stem = base.replace(/\.(html?|htm)$/i, "");
      // 只在「前缀 + 分隔符 + 内容」形态下归组，避免 login 被误拆
      const m = stem.match(/^([A-Za-z][A-Za-z0-9]*)[-_](.+)$/);
      if (m) {
        const key = m[1];
        if (!groupedByPrefix.has(key)) groupedByPrefix.set(key, []);
        groupedByPrefix.get(key)!.push(a);
      } else {
        loose.push(a);
      }
    }

    // 组内按文件名排；组按名称排
    const groups = Array.from(groupedByPrefix.entries())
      .map(([key, items]) => ({
        key,
        label: SUBGROUP_LABEL[key] ?? key,
        items: [...items].sort((x, y) => x.relPath.localeCompare(y.relPath)),
      }))
      .sort((x, y) => x.key.localeCompare(y.key));

    return { groups, loose };
  }, [grouped]);

  /** 计数：仅原型文件（不含 _baseline.css 这类资源文件） */
  const prototypeCount = useMemo(
    () => artifacts.filter((a) => isPrototype(a)).length,
    [artifacts],
  );

  const kind = content ? renderKindOf(content.kind) : "markdown";

  /**
   * iframe 的 srcdoc 内容（注入导航桥接脚本）。
   *
   * 为什么必须注入：srcDoc 下原型内部的相对链接点击会跳到 `about:srcdoc/xxx`
   * （404 且无法跨文档控制宿主），注入桥接后点击会经 postMessage 回到面板，
   * 由面板切换 Tab —— 这才是用户期望的「点原型菜单 → 换界面」。
   */
  const iframeDoc = useMemo(() => {
    if (kind !== "html" || !content) return "";
    return injectNavBridge(content.content);
  }, [kind, content]);

  /**
   * 接收原型内部导航点击 → 切换 Tab。
   *
   * 目标解析优先级（与注入脚本回传的三种线索对应）：
   *   1. `screenId`：按产物清单里各 HTML 的 screenId 精确匹配
   *   2. `target`  ：按文件名（不含扩展名）匹配
   *   3. `href`    ：按文件名（含/不含扩展名）匹配
   *
   * 匹配不到时**静默忽略**（不弹错）：原型里还有大量纯展示性按钮，
   * 它们本来就不对应任何界面，弹错会变成噪音。
   */
  useEffect(() => {
    const onMessage = (ev: MessageEvent) => {
      const data = ev.data;
      if (!data || data.source !== "harness-design-nav") return;
      if (data.ready) return; // 桥接就绪通知，无需处理

      const screens = artifacts.filter((a) => isPrototype(a));
      const norm = (s: string) =>
        String(s).toLowerCase().replace(/\\/g, "/").split("/").pop()?.replace(/\.html?$/i, "") ?? "";

      let hit: (typeof screens)[number] | undefined;

      // ① data-screen="SCREEN-003"
      if (data.screenId) {
        const want = String(data.screenId).toUpperCase().replace(/[^A-Z0-9]/g, "");
        hit = screens.find(
          (a) => a.screenId && a.screenId.toUpperCase().replace(/[^A-Z0-9]/g, "") === want,
        );
      }
      // ② data-target="settings-network" / ③ href="settings-network.html"
      if (!hit) {
        const raw = data.target ?? data.href;
        if (raw) {
          const want = norm(raw);
          if (want) {
            hit = screens.find((a) => norm(a.relPath) === want || a.name === want);
          }
        }
      }
      if (hit) api.openArtifact(hit.relPath);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [artifacts, api.openArtifact]);

  /** 当前激活的是否为原型（决定是否显示尺寸切换） */
  const activeIsPrototype = !!activeTab && isPrototype(activeTab);

  const toggleGroup = (cat: DesignCategory) =>
    setExpanded((prev) => ({ ...prev, [cat]: !prev[cat] }));

  return (
    <div className="flex-1 min-h-0 flex flex-col bg-panel text-ink text-[13px] overflow-hidden">
      {/*
        ───────────────── 项目 Tab 条（第一层） ─────────────────
        设计器是「单窗口多项目」：像浏览器一样，在一个弹窗里为每个项目开一个 Tab。
        早期实现按 project 分片成多个 OS 窗口，开三个项目就有三个窗口，与预期相悖。
        这里项目 Tab 独立成一行，与下方「产物 Tab 条」形成清晰的两层结构。
      */}
      {projects.length > 0 && (
        <div className="h-8 shrink-0 flex items-stretch border-b border-edge/60 bg-panel2/70 overflow-x-auto">
          {projects.map((p) => {
            const isActive =
              (p.path ?? "").trim().toLowerCase() === (activeProjectPath ?? "").trim().toLowerCase();
            return (
              <div
                key={p.path}
                onClick={() => setActiveProject(p.path)}
                className={`group flex items-center gap-1.5 px-2.5 text-[11.5px] border-r border-edge/40 cursor-pointer shrink-0 max-w-[240px] transition-colors ${
                  isActive
                    ? "bg-accent/15 text-accent"
                    : "text-inkdim hover:bg-panel3 hover:text-ink"
                }`}
                title={`项目：${p.name}\n${p.path}\n点击切换（各项目各自保留已打开的设计产物 Tab）`}
              >
                <FolderTree size={11} className="shrink-0 opacity-80" />
                <span className="truncate">{p.name}</span>
                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    closeProject(p.path);
                  }}
                  className="p-0.5 rounded opacity-0 group-hover:opacity-100 hover:bg-red-500/25 hover:text-red-400 text-inkdim transition-all cursor-pointer shrink-0"
                  title="从设计器移出该项目（不会删除任何文件）"
                >
                  <X size={10} />
                </button>
              </div>
            );
          })}
          <div className="flex-1" />
        </div>
      )}

      <div className="flex-1 min-h-0 flex">
        {/* ───────────────── 左侧：产物目录（分组可折叠，原型置顶） ───────────────── */}
        {sidebarOpen && (
          <aside className="w-[228px] shrink-0 border-r border-edge/60 flex flex-col min-h-0 bg-panel2/40">
          <div className="h-8 shrink-0 px-2.5 flex items-center justify-between border-b border-edge/60">
            <span className="text-[11px] font-medium text-inkdim truncate" title={rootPath || rootRel}>
              设计产物
              <span className="ml-1 text-[10px] text-inkdim/50">{rootRel}</span>
            </span>
            <div className="flex items-center gap-0.5 shrink-0">
              <button
                onClick={api.refresh}
                className="p-1 rounded hover:bg-panel3 text-inkdim hover:text-ink transition-colors cursor-pointer"
                title="刷新清单与当前 Tab 内容"
              >
                <RefreshCw size={11} />
              </button>
              <button
                onClick={() => setSidebarOpen(false)}
                className="p-1 rounded hover:bg-panel3 text-inkdim hover:text-ink transition-colors cursor-pointer"
                title="收起侧栏（让原型铺满）"
              >
                <PanelLeftClose size={11} />
              </button>
            </div>
          </div>

          <div className="flex-1 min-h-0 overflow-y-auto py-1">
            {/* ── 目录不存在的空态：逐级诊断 + 一键创建 ── */}
            {!dirExists && (
              <div className="px-2.5 py-2 text-[11px] leading-relaxed">
                <div className="text-inkdim/90">未找到设计目录</div>
                {/*
                  诊断信息是排查「建了目录却看不到」的关键：
                  路径类故障几乎都是「工作区指错项目」或「上级目录没建」。
                  直接把逐级存在性摊开，用户一眼就能定位是哪一级的问题。
                */}
                <div className="mt-2 space-y-0.5 text-[10px]">
                  <div className="flex items-start gap-1">
                    <span className={diagnostics?.workspaceExists ? "text-emerald-400" : "text-red-400"}>
                      {diagnostics?.workspaceExists ? "✓" : "✗"}
                    </span>
                    <span className="text-inkdim/60 shrink-0">工作区</span>
                    <span className="text-inkdim/80 break-all">{workspacePath || "（未确定）"}</span>
                  </div>
                  <div className="flex items-start gap-1">
                    <span className={diagnostics?.docsExists ? "text-emerald-400" : "text-amber-400"}>
                      {diagnostics?.docsExists ? "✓" : "✗"}
                    </span>
                    <span className="text-inkdim/60 shrink-0">docs/</span>
                  </div>
                  <div className="flex items-start gap-1">
                    <span className="text-red-400">✗</span>
                    <span className="text-inkdim/60 shrink-0">docs/design/</span>
                    <span className="text-inkdim/70 break-all">{rootPath}</span>
                  </div>
                </div>
                <button
                  onClick={() => void api.initSkeleton()}
                  className="mt-2.5 w-full h-7 rounded-md bg-fuchsia-500/15 border border-fuchsia-500/35 text-fuchsia-300 hover:bg-fuchsia-500/25 text-[11px] transition-colors cursor-pointer"
                  title="在 docs/design/ 下创建标准骨架（requirements/ui-spec/interactions/schema/api + screens/），已存在的文件绝不覆盖"
                >
                  一键创建标准骨架
                </button>
              </div>
            )}

            {/* ── 分组列表 ── */}
            {dirExists &&
              CATEGORY_ORDER.map((cat) => {
                const items = grouped.get(cat) ?? [];
                if (items.length === 0) return null;
                const isOpen = expanded[cat];
                const isScreens = cat === "screens";
                return (
                  <div key={cat} className="mb-0.5">
                    <button
                      onClick={() => toggleGroup(cat)}
                      className="w-full px-2 py-1 flex items-center gap-1 text-[10.5px] font-medium text-inkdim/80 hover:text-ink hover:bg-panel3/50 transition-colors cursor-pointer"
                      title={isOpen ? "折叠该分组" : "展开该分组"}
                    >
                      {isOpen ? (
                        <ChevronDown size={10} className="shrink-0" />
                      ) : (
                        <ChevronRight size={10} className="shrink-0" />
                      )}
                      <span className="uppercase tracking-wide">{CATEGORY_LABEL[cat]}</span>
                      <span className="text-inkdim/45 font-normal">({items.length})</span>
                    </button>

                    {/* 原型组：按文件名前缀做二级分组，体现界面层级 */}
                    {isOpen && isScreens && (
                      <>
                        {prototypeTree.groups.map((g) => {
                          const open = subExpanded[g.key] ?? isSubExpandedDefault(g.items.length);
                          return (
                            <div key={g.key}>
                              <button
                                onClick={() =>
                                  setSubExpanded((prev) => ({ ...prev, [g.key]: !open }))
                                }
                                className="w-full pl-3 pr-2 py-1 flex items-center gap-1 text-[10.5px] text-inkdim/75 hover:text-ink hover:bg-panel3/40 transition-colors cursor-pointer"
                                title={`${g.key} 模块共 ${g.items.length} 个界面`}
                              >
                                {open ? (
                                  <ChevronDown size={9} className="shrink-0" />
                                ) : (
                                  <ChevronRight size={9} className="shrink-0" />
                                )}
                                <span className="truncate">{g.label}</span>
                                <span className="text-inkdim/40 font-normal">
                                  ({g.items.length})
                                </span>
                              </button>
                              {open &&
                                g.items.map((a) => (
                                  <PrototypeRow
                                    key={a.relPath}
                                    artifact={a}
                                    isActive={a.relPath === activePath}
                                    isOpened={openPaths.has(a.relPath)}
                                    indent={5}
                                    onOpen={api.openArtifact}
                                  />
                                ))}
                            </div>
                          );
                        })}
                        {prototypeTree.loose.map((a) => (
                          <PrototypeRow
                            key={a.relPath}
                            artifact={a}
                            isActive={a.relPath === activePath}
                            isOpened={openPaths.has(a.relPath)}
                            indent={4}
                            onOpen={api.openArtifact}
                          />
                        ))}
                      </>
                    )}

                    {/* 其余分组（文档/流程/报告）：平铺 */}
                    {isOpen &&
                      !isScreens &&
                      items.map((a) => (
                        <PrototypeRow
                          key={a.relPath}
                          artifact={a}
                          isActive={a.relPath === activePath}
                          isOpened={openPaths.has(a.relPath)}
                          indent={4}
                          onOpen={api.openArtifact}
                        />
                      ))}
                  </div>
                );
              })}

            {/* 目录存在但一个产物都没有 */}
            {dirExists && artifacts.length === 0 && (
              <div className="px-2.5 py-2 text-[11px] text-inkdim/80 leading-relaxed">
                目录为空。
                <div className="mt-1.5 text-[10.5px] text-inkdim/60">
                  用 <span className="text-fuchsia-400">/design:需求</span> 让 Agent 生成设计。
                </div>
              </div>
            )}
          </div>
        </aside>
      )}

      {/* ───────────────── 右侧：Tab 条 + 内容（原型为主区域） ───────────────── */}
      <main className="flex-1 min-w-0 flex flex-col min-h-0">
        {/* Tab 条 */}
        <div className="h-8 shrink-0 flex items-stretch border-b border-edge/60 bg-panel2/30 overflow-x-auto">
          {!sidebarOpen && (
            <button
              onClick={() => setSidebarOpen(true)}
              className="px-2 flex items-center gap-1 text-[11px] text-inkdim hover:text-ink hover:bg-panel3 transition-colors cursor-pointer shrink-0 border-r border-edge/40"
              title="展开侧栏（产物目录）"
            >
              <PanelLeft size={12} />
            </button>
          )}

          {tabs.map((t) => {
            const isActive = t.id === activeTabId;
            const proto = isPrototype(t);
            return (
              <div
                key={t.id}
                onClick={() => api.setActive(t.id)}
                className={`group flex items-center gap-1.5 px-2.5 text-[11.5px] border-r border-edge/40 cursor-pointer shrink-0 max-w-[220px] transition-colors ${
                  isActive
                    ? "bg-panel text-ink border-t-2 border-t-accent"
                    : "text-inkdim hover:bg-panel3 hover:text-ink border-t-2 border-t-transparent"
                }`}
                title={t.relPath}
              >
                {proto ? (
                  <Monitor size={11} className="shrink-0 opacity-70" />
                ) : (
                  <ScrollText size={11} className="shrink-0 opacity-70" />
                )}
                <span className="truncate">{t.name}</span>
                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    api.closeTab(t.id);
                  }}
                  className="p-0.5 rounded opacity-0 group-hover:opacity-100 hover:bg-panel3 text-inkdim hover:text-ink transition-all cursor-pointer shrink-0"
                  title="关闭标签"
                >
                  <X size={10} />
                </button>
              </div>
            );
          })}

          {tabs.length === 0 && (
            <div className="px-2.5 flex items-center text-[11px] text-inkdim/60">
              从左侧选择一个设计产物
            </div>
          )}

          <div className="flex-1" />

          {/* 原型尺寸切换：设计稿需要在不同宽度下看是否符合预期 */}
          {activeIsPrototype && kind === "html" && (
            <div className="px-1.5 flex items-center gap-0.5 shrink-0 border-l border-edge/40">
              {VIEWPORT_PRESETS.map((p) => {
                const on = viewportWidth === p.width;
                return (
                  <button
                    key={p.label}
                    onClick={() => setViewportWidth(p.width)}
                    className={`px-1.5 py-0.5 rounded text-[10px] transition-colors cursor-pointer ${
                      on
                        ? "bg-accent/20 text-accent"
                        : "text-inkdim/70 hover:text-ink hover:bg-panel3"
                    }`}
                    title={p.width ? `视口宽度 ${p.width}px` : "铺满可用宽度"}
                  >
                    {p.label}
                  </button>
                );
              })}
            </div>
          )}

          {activeTab && (
            <div className="px-2 flex items-center gap-1.5 shrink-0">
              <span className="text-[10px] text-inkdim/70 truncate max-w-[240px]" title={activeTab.relPath}>
                {activeTab.relPath}
              </span>
              {content && (
                <span className="text-[10px] text-inkdim/50">{formatBytes(content.sizeBytes)}</span>
              )}
            </div>
          )}
        </div>

        {/* 内容区 */}
        <div className="flex-1 min-h-0 relative overflow-hidden">
          {loading && (
            <div className="absolute top-0 left-0 right-0 h-0.5 bg-accent/30 overflow-hidden z-10">
              <div className="h-full w-1/3 bg-accent animate-pulse" />
            </div>
          )}

          {error && (
            <div className="m-3 p-2.5 rounded-lg bg-red-500/10 border border-red-500/30 text-[11.5px] text-red-300 flex items-start gap-2">
              <AlertTriangle size={13} className="shrink-0 mt-0.5" />
              <div className="min-w-0 break-all">{error}</div>
            </div>
          )}

          {/* 无任何 Tab：区分「有原型」与「没原型」两种引导 */}
          {!activeTab && !error && (
            <div className="h-full flex flex-col items-center justify-center text-inkdim/70 gap-2 px-6 text-center">
              <Monitor size={30} className="opacity-40" />
              {prototypeCount > 0 ? (
                <>
                  <div className="text-[12px]">选择一个界面原型开始查看</div>
                  <div className="text-[11px] text-inkdim/50">
                    左侧「界面原型」分组下共 {prototypeCount} 个原型
                  </div>
                </>
              ) : (
                <>
                  <div className="text-[12px]">尚无界面原型</div>
                  <div className="text-[11px] text-inkdim/50 leading-relaxed max-w-[420px]">
                    界面原型是 <code className="text-inkdim/80">docs/design/screens/*.html</code>，
                    用真实 HTML 编写、由 iframe 直接渲染。
                    <br />
                    在对话框输入 <span className="text-fuchsia-400">/design:需求</span> 让 Agent
                    生成需求与原型骨架。
                  </div>
                </>
              )}
            </div>
          )}

          {/* HTML 原型：iframe 真实渲染 */}
          {activeTab && !error && content && kind === "html" && (
            <div className="h-full w-full overflow-auto flex justify-center bg-[#11151c]">
              <iframe
                key={`${activeTab.relPath}::${api.refreshToken}`}
                title={activeTab.name}
                srcDoc={iframeDoc}
                sandbox="allow-scripts"
                style={{
                  width: viewportWidth ? `${viewportWidth}px` : "100%",
                  maxWidth: "100%",
                }}
                className="h-full border-0 bg-white shadow-2xl"
              />
            </div>
          )}

          {/* Markdown 文档 / 规范 / 报告 */}
          {activeTab && !error && content && kind === "markdown" && (
            <div className="h-full overflow-y-auto px-5 py-4">
              <Markdown content={content.content} showFrontmatter={false} />
            </div>
          )}

          {/* 其它纯文本（sql/yaml 等） */}
          {activeTab && !error && content && kind === "code" && (
            <div className="h-full overflow-auto">
              <pre className="px-4 py-3 text-[11.5px] leading-relaxed font-mono text-ink/90 whitespace-pre-wrap break-all">
                {content.content}
              </pre>
            </div>
          )}

          {activeTab && !error && !content && loading && (
            <div className="h-full flex items-center justify-center text-inkdim gap-2">
              <Loader2 size={14} className="animate-spin" />
              <span className="text-[12px]">读取中…</span>
            </div>
          )}
        </div>
      </main>
      </div>
    </div>
  );
}
