/**
 * 设计器面板类型契约（2026-12-24）。
 *
 * 与 `browser-panel/types.ts` / `desktop-panel/types.ts` 同构：
 * 受控组件只吃这一份 api，不自己判断显隐、不直接 invoke。
 */

/** 设计产物分类：顶层文档 / 界面预览 / 流程源 / 校验报告 */
export type DesignCategory = "docs" | "screens" | "flows" | "reports";

/** 单个设计产物（后端 design_list_artifacts 返回项，camelCase） */
export interface DesignArtifact {
  /** 相对 docs/design/ 的 posix 路径，如 `api.md` / `screens/login.html` */
  relPath: string;
  /** 展示名（文件名去扩展名） */
  name: string;
  category: DesignCategory;
  sizeBytes: number;
  /**
   * 界面编号（如 `SCREEN-001`），仅 HTML 原型有值。
   *
   * 从 HTML 首行 `<!-- [SCREEN-001] 页面名 -->` 提取。
   * 原型内部点击导航时，iframe 回传的是 screenId，
   * 必须靠它映射回具体 relPath 才能切 Tab。
   */
  screenId?: string | null;
}

/** 产物清单返回体 */
export interface DesignArtifactList {
  /** `docs/design/` 是否存在（false → 面板展示「一键创建骨架」引导） */
  dirExists: boolean;
  /** 扫描根目录（固定 `docs/design`） */
  rootRel: string;
  /** 扫描根目录绝对路径，用于让用户核对「扫的到底是哪个工作区」 */
  rootPath: string;
  /** 实际使用的工作区绝对路径（排查路径指向错误的关键信息） */
  workspacePath: string;
  /** 逐级存在性诊断：路径类故障几乎都是上级目录没建或工作区指错项目 */
  diagnostics: {
    workspacePath: string;
    workspaceExists: boolean;
    docsExists: boolean;
    designExists: boolean;
  };
  artifacts: DesignArtifact[];
}

/** 一键创建骨架的返回体 */
export interface DesignSkeletonResult {
  rootPath: string;
  workspacePath: string;
  /** 本次新建的相对路径（`docs/design/xxx.md`） */
  created: string[];
  /** 已存在而跳过（绝不覆盖用户内容） */
  skipped: string[];
}

/** 单个产物内容 */
export interface DesignArtifactContent {
  relPath: string;
  content: string;
  sizeBytes: number;
  /** 扩展名（小写，不含点），面板据此决定用 Markdown 还是 iframe 渲染 */
  kind: string;
}

/** 打开中的 Tab */
export interface DesignTab {
  id: string;
  /** 相对路径，Tab 的唯一键 */
  relPath: string;
  /** Tab 标题 */
  name: string;
  category: DesignCategory;
  kind: string;
}

/** 独立窗口内自带轻量 toast 的结构（主窗口用 pushToast） */
export interface DesignPanelToast {
  id: string;
  text: string;
  type: "success" | "error" | "info" | "warning";
}

/**
 * 项目 Tab（第一层 Tab）。
 *
 * 设计器是**单窗口多项目**：不同项目的 `docs/design` 各自一套产物，
 * 靠项目 Tab 切换。与浏览器面板的「会话 Tab」同构。
 */
export interface DesignProjectTab {
  /** 工作区绝对路径 */
  path: string;
  /** 项目名（路径末段），Tab 上展示 */
  name: string;
}

/**
 * 受控组件 DesignInspector 依赖的全部能力。
 *
 * 两种宿主注入不同实现：
 *   · 独立窗口（DesignPanelApp）→ 接 panelStore（独立 zustand 实例）+ 真实 IPC
 *   · 主窗口浮窗（DesignerInspectorHost）→ 接主 store slice + 同套 IPC
 *
 * 组件**只读这份 api**，因此两种宿主行为一致，不需要在组件内分支。
 */
export interface DesignerPanelApi {
  /* ── 第一层：项目 Tab ── */
  /** 已打开的项目 Tab 列表 */
  projects: DesignProjectTab[];
  /** 当前激活项目的工作区绝对路径（空 = 尚未选定） */
  activeProjectPath: string;
  /** 切换项目（不清空各项目自己的产物 Tab） */
  setActiveProject: (path: string) => void;
  /** 追加并激活一个项目（后端事件触发；已存在则只激活） */
  openProject: (path: string) => void;
  /** 关闭项目 Tab（连带丢弃该项目的产物 Tab） */
  closeProject: (path: string) => void;

  /* ── 第二层：产物 Tab（当前项目） ── */
  tabs: DesignTab[];
  activeTabId: string | null;
  artifacts: DesignArtifact[];
  dirExists: boolean;
  /** 扫描根目录（固定 `docs/design`） */
  rootRel: string;
  /** 扫描根目录绝对路径 */
  rootPath: string;
  /** 实际使用的工作区绝对路径（空 = 尚未确定） */
  workspacePath: string;
  /** 逐级存在性诊断（空态里直接展示，便于定位「路径指错项目」） */
  diagnostics: DesignArtifactList["diagnostics"] | null;
  /** 当前激活 Tab 的内容；null = 尚未加载/加载中 */
  content: DesignArtifactContent | null;
  loading: boolean;
  error: string | null;
  /** 刷新令牌：仅激活 Tab 的 effect 依赖它，自增即触发一次重新拉取 */
  refreshToken: number;

  setActive: (tabId: string) => void;
  closeTab: (tabId: string) => void;
  openArtifact: (relPath: string) => void;
  /** 手动刷新当前激活 Tab */
  refresh: () => void;
  /** 一键创建 docs/design 标准骨架（幂等，不覆盖已有文件） */
  initSkeleton: () => Promise<void>;
  notify: (text: string, type?: "success" | "error" | "info" | "warning") => void;

  /** true = 独立窗口（显隐由 OS 窗口承担，组件内不渲染关闭按钮） */
  embedded: boolean;
  onClose?: () => void;
}
