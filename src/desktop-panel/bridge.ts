/**
 * 虚拟桌面调试面板 —— IPC 桥接层
 *
 * 后端 `src-tauri/src/desktop/**` 与 Tauri 命令层已就绪（计划步骤 2-9 已完成）：
 *   - 工具面：desktop_probe / desktop_launch / desktop_snapshot / desktop_screenshot /
 *             desktop_batch / desktop_get_debug_state / desktop_close / desktop_abort
 *   - 面板命令（本文件使用）：desktop_probe / desktop_list_sessions / desktop_snapshot /
 *             desktop_screenshot / desktop_click / desktop_type / desktop_key
 *
 * 后端返回 camelCase，前端组件层只认 camelCase，映射集中在 normalizeCapability 内完成，
 * 避免大小写混战扩散到 UI。不可用能力一律显式报错，禁止静默返回空值。
 */

import { invoke } from "@tauri-apps/api/core";

import type {
  DesktopCapability,
  DesktopClickResult,
  DesktopFrame,
  DesktopPoint,
  DesktopRect,
  DesktopSessionClosedPayload,
  DesktopSessionInfo,
  DesktopSessionListItem,
  DesktopSessionStartedPayload,
  DesktopSnapshot,
  UiaElement,
} from "./types";

/**
 * 后端就绪开关。
 *
 * 后端命令已在 `lib.rs` 的 invoke_handler 注册（command 层已实现），故置为 true。
 * 若后端命令被移除，此开关应同步改回 false —— 否则 invoke 会抛 command not found，
 * 与真实业务错误难以区分。
 */
export const DESKTOP_BACKEND_READY = true;

/** 统一的「未就绪」错误：让面板能把它和真实后端错误区分开 */
export class DesktopBackendNotReadyError extends Error {
  constructor(apiName: string) {
    super(`虚拟桌面后端接口尚未实现（${apiName}）。详见 docs/DESKTOP_APP_AUTOMATION_SPEC.md`);
    this.name = "DesktopBackendNotReadyError";
  }
}

/**
 * 探测会话能力矩阵。
 *
 * 后端契约：`desktop_probe(session_key?: String) -> DesktopSessionInfo`（camelCase）
 */
export async function desktopProbe(sessionKey: string | null): Promise<DesktopSessionInfo> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_probe");

  const raw = await invoke<any>("desktop_probe", { sessionKey: sessionKey ?? null });
  return {
    sessionKey: raw?.sessionKey ?? raw?.session_key ?? null,
    pid: raw?.pid ?? null,
    title: raw?.title ?? null,
    desktopName: raw?.desktopName ?? raw?.desktop_name ?? null,
    capability: normalizeCapability(raw?.capability),
  };
}

/** 抓图参数（二期新增；后端命令层可能尚未透传，见下方 TODO） */
export interface DesktopScreenshotOptions {
  /**
   * 是否要真实的 base64 图片。
   * 二期改造后后端默认 **false**（只给文本元素树，这是最大一笔 token 节省）；
   * 面板默认也不拉图，用户点「加载画面」才传 true。
   */
  includeImage?: boolean;
  /** 是否顺带提取 UIA 元素树（后端默认 true） */
  useUiTree?: boolean;
  /** 帧坐标裁剪 `[x, y, w, h]`（帧内坐标，原点 = 根窗左上角） */
  region?: [number, number, number, number] | null;
  /** 元素条数上限（后端默认 80） */
  maxElements?: number;
}

/**
 * 抓取单帧 / 结构。
 *
 * 后端契约：`desktop_screenshot(session_key?, include_image?, use_ui_tree?, region?, max_elements?)`
 * 硬边界：后端只用 PrintWindow(PW_RENDERFULLCONTENT=2)，
 * 且已做 `distinctColors >= 400 && 客户区 y>40px nonBlack > 5%` 门禁 ——
 * 空图会返回错误而不是一张白图，所以这里**不需要**再做黑屏兜底判断。
 *
 * ⚠️ TODO(desktop-backend-cmd): `src-tauri/src/commands.rs` 的 `desktop_screenshot`
 *    目前签名仍是 `(app, session_key)`，**尚未透传** include_image / use_ui_tree /
 *    region / max_elements（另一个子任务在改后端）。Tauri 会忽略多余的入参键，
 *    所以这里可以安全地先传出去：后端透传后**无需改动本函数，自动生效**。
 *    在后端透传之前，本函数返回的 translate 行为是：
 *      · includeImage 语义退化为「后端总是给图」→ hasImage 恒为 true；
 *      · elements 只能拿到后端额外附带的元素树（当前命令层未附 → snapshot = null，
 *        面板据此显示「元素树不可用」而不是假报 0 个元素）。
 */
export async function desktopScreenshot(
  sessionKey: string | null,
  options: DesktopScreenshotOptions = {},
): Promise<DesktopFrame> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_screenshot");

  const args: Record<string, unknown> = { sessionKey: sessionKey ?? null };
  // 只传显式给定的参数：不传 ≠ 传默认值，避免以后端默认值变化时前端把它钉死。
  if (options.includeImage !== undefined) args.includeImage = options.includeImage;
  if (options.useUiTree !== undefined) args.useUiTree = options.useUiTree;
  if (options.region !== undefined) args.region = options.region;
  if (options.maxElements !== undefined) args.maxElements = options.maxElements;

  const raw = await invoke<any>("desktop_screenshot", args);
  const dataUrlRaw: string = raw?.dataUrl ?? raw?.data_url ?? "";
  // 裸 base64 / 空串 都归一：只有真的拿到内容才算「有图」。
  const hasImage = typeof dataUrlRaw === "string" && dataUrlRaw.length > 0;
  const snapshot = normalizeSnapshotFromScreenshotPayload(raw);
  return {
    dataUrl: hasImage ? (dataUrlRaw.startsWith("data:") ? dataUrlRaw : `data:image/png;base64,${dataUrlRaw}`) : "",
    hasImage,
    width: raw?.width ?? 0,
    height: raw?.height ?? 0,
    capturedAt: raw?.capturedAt ?? raw?.captured_at ?? Date.now(),
    snapshot,
  };
}

export interface DesktopSnapshotOptions {
  /** 元素条数上限（后端默认 80） */
  maxElements?: number;
  /** 是否包含标题栏条带元素（默认 false：该区域是 最小化/最大化/关闭，误点会黑屏） */
  includeTitleBar?: boolean;
}

/**
 * 拉一次 UIA 元素快照（元素锚点点击的入口）。
 *
 * 首选后端独立的 `desktop_snapshot` 命令（`src-tauri/src/commands.rs` + 已在 lib.rs
 * invoke_handler 注册，返回 camelCase 的 `uiaElements` 区块）；
 * 万一该命令不可用（旧后端 / 参数不匹配），**自动降级**为
 * `desktop_screenshot(includeImage:false, useUiTree:true)` 并取其附带的元素树 ——
 * 两条路径返回同一个 `DesktopSnapshot` 类型，UI 无需分支。
 */
export async function desktopSnapshot(
  sessionKey: string | null,
  options: DesktopSnapshotOptions = {},
): Promise<DesktopSnapshot | null> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_snapshot");

  const args: Record<string, unknown> = { sessionKey: sessionKey ?? null };
  if (options.maxElements !== undefined) args.maxElements = options.maxElements;
  if (options.includeTitleBar !== undefined) args.includeTitleBar = options.includeTitleBar;

  try {
    const raw = await invoke<any>("desktop_snapshot", args);
    const snapshot = normalizeSnapshotFromToolPayload(raw);
    if (snapshot) return snapshot;
  } catch {
    // 命令未注册 / 参数不匹配 → 走降级路径，不向上抛（面板核心诉求是「拿到元素」）
  }

  const frame = await desktopScreenshot(sessionKey, { includeImage: false, useUiTree: true });
  return frame.snapshot ?? null;
}

/**
 * 点击注入（客户区像素坐标）。
 *
 * 后端契约：`desktop_click(session_key?, x, y) -> DesktopClickResult`
 * 硬边界：后端自动打到 probe 探测出的 injectTarget（客户区面积最大的子窗口），
 * 顺序为 WM_MOUSEMOVE → WM_LBUTTONDOWN → WM_LBUTTONUP，坐标是 client 坐标。
 */
export async function desktopClick(
  sessionKey: string | null,
  x: number,
  y: number,
): Promise<DesktopClickResult> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_click");

  const raw = await invoke<any>("desktop_click", { sessionKey: sessionKey ?? null, x, y });
  return {
    // 后端已在命令层把 0~1 的 diff 转成百分比（types.ts 字段名即 diffPercent）
    diffPercent: raw?.diffPercent ?? 0,
    // 注意语义：changed=false 且点位落在空白处时，含义是「该点位无控件」，**不等于注入失败**。
    changed: !!raw?.changed,
    targetHwnd: raw?.targetHwnd ?? 0,
  };
}

/**
 * 文本输入（仅当 capability.keyboardChannel === 'cdp' 时可用）。
 *
 * 后端契约：`desktop_type(session_key?, text) -> void`
 * 硬边界：自绘框架无 CDP → keyboardChannel='none'，后端会明确报不支持，
 * **不会静默失败**。前端应先按能力禁用输入框，避免把用户输入丢掉。
 */
export async function desktopType(sessionKey: string | null, text: string): Promise<void> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_type");
  await invoke("desktop_type", { sessionKey: sessionKey ?? null, text });
}

/**
 * 单键按下（仅 keyboardChannel === 'cdp' 时可用，如 Enter / Backspace）。
 *
 * 后端契约：`desktop_key(session_key?, key) -> void`
 */
export async function desktopKey(sessionKey: string | null, key: string): Promise<void> {
  if (!DESKTOP_BACKEND_READY) throw new DesktopBackendNotReadyError("desktop_key");
  await invoke("desktop_key", { sessionKey: sessionKey ?? null, key });
}

/**
 * 列出当前所有活跃的虚拟桌面会话（探活兜底用）。
 *
 * 后端契约：`desktop_list_sessions() -> DesktopSessionListItem[]`（ReadOnly，无参数）
 *
 * 🚨 TODO(desktop-backend): 后端 `desktop_list_sessions` 尚未落地（另一个子任务在并行实现）。
 *    此函数**返回空数组而不是 throw** —— 调用方是「面板打开时的静默探活」，
 *    若这里抛错，用户每次点开面板都会被一条红色错误打断，而实际上什么都没有坏。
 *    空数组的语义就是「暂时探不到会话」，面板保持空态即可。
 *    后端落地后把下面的 return [] 换成 invoke 映射即可，签名不变。
 */
export async function desktopListSessions(): Promise<DesktopSessionListItem[]> {
  if (!DESKTOP_BACKEND_READY) return [];
  // 后端命令 `desktop_list_sessions` 已在 commands.rs 实现并在 lib.rs 注册，
  // 返回 camelCase 裸数组（命令层已做 snake→camel 转换）。
  // 失败一律降级为空数组：调用方是「面板打开时的静默探活」，
  // 抛错会让用户每次点开面板都被一条红色错误打断，而实际上什么都没有坏。
  let raw: any[] = [];
  try {
    raw = await invoke<any[]>("desktop_list_sessions");
  } catch {
    return [];
  }
  if (!Array.isArray(raw)) return [];
  return raw
    .map((it) => ({
      sessionKey: it?.sessionKey ?? it?.session_key ?? "",
      pid: it?.pid ?? null,
      windowTitle: it?.windowTitle ?? it?.window_title ?? null,
      desktopName: it?.desktopName ?? it?.desktop_name ?? null,
    }))
    .filter((it) => !!it.sessionKey);
}

/**
 * `desktop:session_started` 载荷归一化。
 *
 * 为什么归一化放在 bridge：后端可能用 snake_case（serde 默认）也可能用 camelCase，
 * 其余所有 IPC 出口都在本文件做同一件事，事件出口保持一致，避免大小写混战扩散到 store。
 * 缺 session_key 时返回 sessionKey=null，交由调用方判定为「无效事件」并忽略。
 */
export function normalizeSessionStartedPayload(
  raw: DesktopSessionStartedPayload | null | undefined,
): { sessionKey: string | null; pid: number | null; windowTitle: string | null; desktopName: string | null } {
  return {
    sessionKey: raw?.sessionKey ?? raw?.session_key ?? null,
    pid: raw?.pid ?? null,
    windowTitle: raw?.windowTitle ?? raw?.window_title ?? null,
    desktopName: raw?.desktopName ?? raw?.desktop_name ?? null,
  };
}

/** `desktop:session_closed` 载荷归一化：只关心关的是哪个会话 */
export function normalizeSessionClosedPayload(
  raw: DesktopSessionClosedPayload | null | undefined,
): string | null {
  return raw?.sessionKey ?? raw?.session_key ?? null;
}

/** 能力矩阵字段兜底（防止后端新增字段导致 UI 崩溃） */
export function normalizeCapability(raw: Partial<DesktopCapability> | null | undefined): DesktopCapability {
  const anyRaw = (raw ?? {}) as any;
  // a11y 相关字段后端可能用 a11yForceEnabled / a11y_forced / a11y_force_enabled 三种拼写。
  // 关键：**缺失时保持 undefined**，不能 `!!` 成 false —— 面板要能区分
  // 「确认未启用 a11y」和「后端没透传这一位」，后者不该提示用户去重启。
  const a11yRaw = anyRaw.a11yForceEnabled ?? anyRaw.a11y_forced ?? anyRaw.a11y_force_enabled;
  const countRaw = anyRaw.uiaElementsCount ?? anyRaw.uia_elements_count ?? anyRaw.elementsCount;
  return {
    uiaAvailable: !!raw?.uiaAvailable,
    uiaNamesUsable: !!raw?.uiaNamesUsable,
    captureChannel: raw?.captureChannel || "unknown",
    injectTarget: raw?.injectTarget === "child" ? "child" : "root",
    injectTargetHwnd: raw?.injectTargetHwnd,
    cursorPosGuarded: !!raw?.cursorPosGuarded,
    cdpAvailable: !!raw?.cdpAvailable,
    keyboardChannel: raw?.keyboardChannel === "cdp" ? "cdp" : "none",
    frameworkHint: raw?.frameworkHint || "unknown",
    a11yForceEnabled: typeof a11yRaw === "boolean" ? a11yRaw : undefined,
    uiaElementsCount: typeof countRaw === "number" ? countRaw : null,
  };
}

/* ─────────────────────────── UIA 元素归一化 ───────────────────────────
 * 后端 `UiaElement::to_json` 输出 snake_case；命令层可能整体转 camelCase，
 * 也可能部分转（比如只转外层）。为了「不写死字段名」，这里每个字段都用
 * `a ?? b ?? c` 兜底两种拼写，任意一种存在即可。
 */

function normalizeRect(raw: any): DesktopRect {
  return {
    left: raw?.left ?? 0,
    top: raw?.top ?? 0,
    right: raw?.right ?? 0,
    bottom: raw?.bottom ?? 0,
  };
}

function normalizePoint(raw: any): DesktopPoint {
  return {
    x: raw?.x ?? 0,
    y: raw?.y ?? 0,
  };
}

/**
 * 复刻后端 `UiaElement::name_is_usable` 的判据。
 *
 * 为什么前端也要有一份：430 个节点里仅 189 个有 name，而大量 `"?"` 是
 * **图标字形噪声**（字体私有区字符）。UI 若把 `"?"` 当控件名展示，
 * 用户会以为「程序有 400 个名叫 ? 的按钮」。判据必须与后端一致，
 * 否则面板展示与工具面返回会打架。
 */
export function isUsableName(name: string | null | undefined): boolean {
  const n = (name ?? "").trim();
  if (!n || n === "?") return false;
  return ![...n].every((c) => c === "?" || c === "\uFFFD");
}

/** 单个 UIA 元素归一化（snake_case / camelCase 双兼容） */
export function normalizeUiaElement(raw: any): UiaElement {
  const name: string = raw?.name ?? "";
  return {
    label: raw?.label ?? 0,
    name,
    controlType: raw?.controlType ?? raw?.control_type ?? "",
    role: raw?.role ?? "",
    automationId: raw?.automationId ?? raw?.automation_id ?? "",
    className: raw?.className ?? raw?.class_name ?? "",
    bounds: normalizeRect(raw?.bounds),
    frameBounds: normalizeRect(raw?.frameBounds ?? raw?.frame_bounds),
    // center 兜底：后端没给就用 frameBounds 自己算（与后端 RectI32::center 同公式）
    center: raw?.center
      ? normalizePoint(raw.center)
      : {
          x: (raw?.frameBounds?.left ?? raw?.frame_bounds?.left ?? 0) +
            Math.trunc(((raw?.frameBounds?.right ?? raw?.frame_bounds?.right ?? 0) -
              (raw?.frameBounds?.left ?? raw?.frame_bounds?.left ?? 0)) / 2),
          y: (raw?.frameBounds?.top ?? raw?.frame_bounds?.top ?? 0) +
            Math.trunc(((raw?.frameBounds?.bottom ?? raw?.frame_bounds?.bottom ?? 0) -
              (raw?.frameBounds?.top ?? raw?.frame_bounds?.top ?? 0)) / 2),
        },
    enabled: !!raw?.enabled,
    offscreen: !!raw?.offscreen,
    isInvokable: !!(raw?.isInvokable ?? raw?.is_invokable),
    isKeyboardFocusable: !!(raw?.isKeyboardFocusable ?? raw?.is_keyboard_focusable),
    depth: raw?.depth ?? 0,
    inTitleBar: !!(raw?.inTitleBar ?? raw?.in_title_bar),
    usableName: isUsableName(name),
  };
}

/**
 * 从 `uia_elements` 区块（工具面结构）还原快照。
 *
 * 形状（后端 api.rs `desktop_snapshot`）：`{ implemented, count, descendant_count,
 * named_count, raw_element_count, include_title_bar, max_elements, a11y_forced,
 * a11y_force_enabled, uia_available, uia_names_usable, snapshot_ttl_ms, warnings, items[] }`
 *
 * 兼容 `items` / `elements` 两种数组键，且整体可能被包在 `data` 信封里。
 */
export function normalizeSnapshot(raw: any, envelope?: any): DesktopSnapshot | null {
  const block = raw ?? envelope?.uia_elements ?? null;
  if (!block || typeof block !== "object") return null;

  // items 优先（后端实际键名），elements 作为兼容名
  const itemsRaw: any[] = Array.isArray(block.items)
    ? block.items
    : Array.isArray(block.elements)
      ? block.elements
      : Array.isArray(raw) // 某些实现直接返回裸数组
        ? raw
        : [];
  const elements = itemsRaw.filter((it) => it && typeof it === "object").map(normalizeUiaElement);

  const a11yRaw = block.a11yForceEnabled ?? block.a11y_forced ?? block.a11y_force_enabled
    ?? envelope?.a11y_force_enabled ?? envelope?.a11yForceEnabled;

  return {
    elements,
    count: block.count ?? envelope?.uia_elements_count ?? elements.length,
    descendantCount: block.descendantCount ?? block.descendant_count ?? 0,
    namedCount: block.namedCount ?? block.named_count ?? 0,
    rawElementCount: block.rawElementCount ?? block.raw_element_count ?? elements.length,
    includeTitleBar: !!(block.includeTitleBar ?? block.include_title_bar),
    maxElements: block.maxElements ?? block.max_elements ?? 0,
    a11yForceEnabled: typeof a11yRaw === "boolean" ? a11yRaw : false,
    uiaAvailable: !!(block.uiaAvailable ?? block.uia_available ?? envelope?.uia_available),
    uiaNamesUsable: !!(block.uiaNamesUsable ?? block.uia_names_usable ?? envelope?.uia_names_usable),
    warnings: Array.isArray(block.warnings) ? block.warnings.filter((w: any) => typeof w === "string") : [],
    snapshotTtlMs: block.snapshotTtlMs ?? block.snapshot_ttl_ms ?? 0,
    capturedAt: Date.now(),
  };
}

/** 从 `desktop_snapshot` 命令返回体（可能是 tool 信封或裸 data）还原快照 */
export function normalizeSnapshotFromToolPayload(raw: any): DesktopSnapshot | null {
  if (!raw) return null;
  // 命令层已把 `uia_elements` 转成 camelCase 的 `uiaElements`（见 commands.rs
  // `panel_snapshot_payload`），这里两种拼写都认；两条路径都还原不出时返回 null，
  // 由调用方降级到 screenshot 路径，绝不把 null 当成「0 个元素」。
  const camelBlock = raw?.uiaElements ?? raw?.data?.uiaElements;
  if (camelBlock) return normalizeSnapshot(camelBlock, raw?.data ?? raw);
  return (
    normalizeSnapshot(raw?.data ?? raw, raw?.data ?? raw) ??
    normalizeSnapshot(raw?.uia_elements, raw)
  );
}

/**
 * 从 `desktop_screenshot` 命令返回体还原快照（若有）。
 *
 * 当前命令层只透出 dataUrl/width/height/capturedAt/gate，**没有** uia_elements
 * （元素树走独立的 desktop_snapshot 命令，它一次只做枚举、不抓帧），
 * 此时返回 null —— 面板必须据此显示「暂无数据」，不能显示「0 个元素」。
 */
export function normalizeSnapshotFromScreenshotPayload(raw: any): DesktopSnapshot | null {
  if (!raw) return null;
  const block = raw.uia_elements ?? raw.uiaElements ?? raw.data?.uia_elements ?? raw.data?.uiaElements;
  if (!block) return null;
  return normalizeSnapshot(block, raw.data ?? raw);
}
