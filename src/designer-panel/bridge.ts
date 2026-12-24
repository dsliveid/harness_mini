/**
 * 设计器面板 IPC 唯一出入口（2026-12-24）。
 *
 * 纪律：**所有 invoke 只允许出现在本文件**。组件与 store 一律走这里导出的函数，
 * 这样后端命令改名/换签名时，只需改一处。
 */
import { invoke } from "@tauri-apps/api/core";
import type {
  DesignArtifact,
  DesignArtifactContent,
  DesignArtifactList,
  DesignSkeletonResult,
} from "./types";

/**
 * 后端是否已就绪（命令是否已注册到 lib.rs 的 invoke_handler）。
 *
 * ⚠️ **必须显式标注 `: boolean`**。若省掉类型注解，TS 会把常量收窄成字面量，
 * `if (!READY)` 之后的代码会被判定为不可达，编译报「此比较无意义」之类的错。
 * 这是 desktop-panel 已经踩过的坑（见 .harness/memory 约定）。
 *
 * 当前后端 4 个命令已在 commands.rs 实现并注册，故置 true。
 * 若将来移除后端命令，务必同步改回 false —— 否则 invoke 会抛 command not found，
 * 与真实业务错误难以区分。
 */
export const DESIGN_BACKEND_READY: boolean = true;

/** 统一的「未就绪」错误：让面板能把它和真实后端错误区分开 */
export class DesignBackendNotReadyError extends Error {
  constructor(cmd: string) {
    super(`设计器后端尚未就绪：${cmd}`);
    this.name = "DesignBackendNotReadyError";
  }
}

/** 设计产物根目录（相对工作区），与后端 DESIGN_DIR_REL 保持一致 */
export const DESIGN_DIR_REL = "docs/design";

/**
 * 列出工作区内 docs/design/ 下的设计产物。
 *
 * 容错：目录不存在时后端返回 dirExists=false（不是错误），
 * 面板据此展示空态引导；工作区本身不存在才会抛错。
 */
export async function designListArtifacts(workspacePath: string): Promise<DesignArtifactList> {
  if (!DESIGN_BACKEND_READY) throw new DesignBackendNotReadyError("design_list_artifacts");
  const emptyDiagnostics = {
    workspacePath: workspacePath ?? "",
    workspaceExists: false,
    docsExists: false,
    designExists: false,
  };
  if (!workspacePath || !workspacePath.trim()) {
    return {
      dirExists: false,
      rootRel: DESIGN_DIR_REL,
      rootPath: "",
      workspacePath: "",
      diagnostics: emptyDiagnostics,
      artifacts: [],
    };
  }
  const raw = await invoke<any>("design_list_artifacts", {
    workspacePath,
  });
  const artifacts: DesignArtifact[] = Array.isArray(raw?.artifacts)
    ? raw.artifacts.map((a: any) => ({
        relPath: String(a?.relPath ?? ""),
        name: String(a?.name ?? ""),
        category: (a?.category ?? "docs") as DesignArtifact["category"],
        sizeBytes: Number(a?.sizeBytes ?? 0),
        screenId: a?.screenId ? String(a.screenId) : null,
      }))
    : [];
  const d = raw?.diagnostics ?? {};
  return {
    dirExists: !!raw?.dirExists,
    rootRel: String(raw?.rootRel ?? DESIGN_DIR_REL),
    rootPath: String(raw?.rootPath ?? ""),
    workspacePath: String(raw?.workspacePath ?? workspacePath),
    diagnostics: {
      workspacePath: String(d.workspacePath ?? workspacePath),
      workspaceExists: !!d.workspaceExists,
      docsExists: !!d.docsExists,
      designExists: !!d.designExists,
    },
    artifacts,
  };
}

/**
 * 一键创建 `docs/design/` 标准骨架（幂等，**绝不覆盖已有文件**）。
 *
 * 为什么需要它：用户手动建目录常建错层级（`doc/design`、`docs/Design`）
 * 或建完忘记刷新，导致面板一直空态。由后端统一创建可保证结构与
 * DESIGN_README 约定完全一致，并把实际路径回显出来。
 */
export async function designInitSkeleton(workspacePath: string): Promise<DesignSkeletonResult> {
  if (!DESIGN_BACKEND_READY) throw new DesignBackendNotReadyError("design_init_skeleton");
  const raw = await invoke<any>("design_init_skeleton", { workspacePath });
  return {
    rootPath: String(raw?.rootPath ?? ""),
    workspacePath: String(raw?.workspacePath ?? workspacePath),
    created: Array.isArray(raw?.created) ? raw.created.map((x: any) => String(x)) : [],
    skipped: Array.isArray(raw?.skipped) ? raw.skipped.map((x: any) => String(x)) : [],
  };
}

/** 读取单个设计产物内容（后端已做 docs/design 内路径穿越防护 + 4MB 上限） */
export async function designReadArtifact(
  workspacePath: string,
  relPath: string,
): Promise<DesignArtifactContent> {
  if (!DESIGN_BACKEND_READY) throw new DesignBackendNotReadyError("design_read_artifact");
  const raw = await invoke<any>("design_read_artifact", { workspacePath, relPath });
  return {
    relPath: String(raw?.relPath ?? relPath),
    content: String(raw?.content ?? ""),
    sizeBytes: Number(raw?.sizeBytes ?? 0),
    kind: String(raw?.kind ?? "").toLowerCase(),
  };
}

/**
 * 打开设计器独立窗口（**按项目分片**：一项目一窗口）。
 *
 * 为什么必须传 workspacePath：不同项目的 `docs/design` 是两套独立的 ID 域与事实源，
 * 混在一个窗口里会让 `[REQ-001]` 指代不明。后端按路径哈希生成窗口 label，
 * 因此同一项目反复打开只会聚焦（不重复创建），不同项目各自独立窗口。
 *
 * @returns 实际使用的窗口 label（便于日志与排查）
 */
export async function openDesignPanel(workspacePath: string): Promise<string> {
  if (!DESIGN_BACKEND_READY) throw new DesignBackendNotReadyError("open_design_panel");
  return await invoke<string>("open_design_panel", { workspacePath: workspacePath ?? "" });
}

/** 关闭设计器独立窗口（按项目定位，幂等） */
export async function closeDesignPanel(workspacePath: string): Promise<void> {
  if (!DESIGN_BACKEND_READY) throw new DesignBackendNotReadyError("close_design_panel");
  await invoke<void>("close_design_panel", { workspacePath: workspacePath ?? "" });
}

/** 该产物该用哪种渲染方式：html → iframe 真实渲染；其余 → Markdown/纯文本 */
export function renderKindOf(kind: string): "html" | "markdown" | "code" {
  const k = kind.toLowerCase();
  if (k === "html" || k === "htm") return "html";
  if (k === "md" || k === "markdown") return "markdown";
  return "code";
}
