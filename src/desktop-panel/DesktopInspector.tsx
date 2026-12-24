import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Monitor, RefreshCw, AlertTriangle, Info, Send, Image as ImageIcon } from "../components/Icons";
// Keyboard 尚未收纳进 src/components/Icons.tsx 的统一出口，
// 直接取自 lucide-react（与 StepApprovalCard 的做法一致），避免为一个图标改动公共图标库。
import { Keyboard } from "lucide-react";
import {
  DESKTOP_BACKEND_READY,
  DesktopBackendNotReadyError,
  desktopClick,
  desktopProbe,
  desktopScreenshot,
  desktopSnapshot,
  desktopType,
  normalizeCapability,
} from "./bridge";
import type { DesktopFrame, DesktopPanelApi, DesktopSessionInfo, DesktopSnapshot, UiaElement } from "./types";

/**
 * 虚拟桌面调试面板（2026-12-16 骨架阶段）
 *
 * 与 `BrowserInspector` 同构的关键机制，逐项对齐（勿删减）：
 *   1. 2.5s 轮询 + `inFlightRef` 去重：上一帧未回来绝不发下一帧。
 *      隐藏桌面抓图单帧可能耗时数百 ms，禁用去重会造成请求堆积，
 *      最终表现为「面板越来越卡、最后定格」。
 *   2. `withTimeout` 超时兜底：PrintWindow 在目标进程无响应时会**无限挂起**
 *      （同步 SendMessage 语义），没有超时则永远走不到 finally，
 *      表现为「点刷新永远没反应」。
 *   3. 失败**非静默**：错误必须显示在面板上。定格但界面无异常，
 *      用户无法区分「画面没变」和「链路已死」。
 *   4. 点击坐标换算：渲染尺寸 → 帧真实像素，以 `frame.width/height` 为基准
 *      （不是常量 1440x960 —— 虚拟桌面窗口尺寸取决于目标程序）。
 *
 * 键盘分级（用户明确要求的硬约束）：
 *   · capability.keyboardChannel === 'cdp' → 开放输入框，回车走 IPC
 *   · 'none' → 输入框 disabled + 常显提示「该程序不支持文本输入注入」
 *   🚨 禁止「看起来能输入但实际不生效」的静默失效。
 */

const POLL_INTERVAL_MS = 2500;
/** 单帧抓取超时：后端 capture 内部预算约 3s，留 3s 余量 */
const SCREENSHOT_TIMEOUT_MS = 6000;
/** 超过该时长未拿到新帧 → 提示「画面可能已定格」 */
const STALE_WARN_MS = 8_000;
/**
 * UIA 元素数低于该阈值 → 提示「a11y 可能未启用」。
 *
 * 依据实测（`profile.md`）：不带 `--force-renderer-accessibility` 的 Chromium 只有
 * **14 个**外壳节点，带该 flag 有 **400+** 个。取 30 作为分界，正好卡在两批之间。
 */
const LOW_ELEMENT_WARN_THRESHOLD = 30;
/** 元素条数上限：与后端默认一致，避免面板一次拉太多把 UI 刷爆 */
const SNAPSHOT_MAX_ELEMENTS = 80;

/** 超时兜底：保证 finally 一定执行，避免面板永久卡在 loading */
function withTimeout<T>(p: Promise<T>, ms: number, label: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(
      () => reject(new Error(`${label}超时（${Math.round(ms / 1000)}s 无响应）。目标进程可能已卡死或无响应。`)),
      ms,
    );
    p.then(
      (v) => {
        window.clearTimeout(timer);
        resolve(v);
      },
      (e) => {
        window.clearTimeout(timer);
        reject(e);
      },
    );
  });
}

function errText(err: unknown): string {
  if (err instanceof DesktopBackendNotReadyError) return err.message;
  return String((err as any)?.message ?? err);
}

/** 能力矩阵单项：紧凑一行，值用颜色区分「可用 / 降级 / 不可用」 */
function CapChip({
  label,
  value,
  tone,
  title,
}: {
  label: string;
  value: string;
  tone: "ok" | "warn" | "bad" | "muted";
  title?: string;
}) {
  const toneCls =
    tone === "ok"
      ? "text-emerald-400 border-emerald-500/25 bg-emerald-500/10"
      : tone === "warn"
        ? "text-amber-400 border-amber-500/25 bg-amber-500/10"
        : tone === "bad"
          ? "text-red-400 border-red-500/25 bg-red-500/10"
          : "text-inkdim border-edge/60 bg-panel3/60";
  return (
    <div
      className={`flex items-center gap-1 rounded border px-1.5 py-0.5 text-[10.5px] leading-none ${toneCls}`}
      title={title}
    >
      <span className="opacity-70">{label}</span>
      <span className="font-mono">{value}</span>
    </div>
  );
}

export function DesktopInspector({ api }: { api: DesktopPanelApi }) {
  const sessionKey = api.sessionKey;
  const notify = api.notify;

  const [info, setInfo] = useState<DesktopSessionInfo | null>(null);
  const [frame, setFrame] = useState<DesktopFrame | null>(null);
  const [snapshot, setSnapshot] = useState<DesktopSnapshot | null>(null);
  /**
   * 「按需加载图」开关（二期核心交互）。
   *
   * 为什么默认 false：二期后端 `include_image` 默认 false（只返回文本元素树，
   * 这是最大一笔 token 节省）。面板作为开发者工具，默认也只取结构不取像素 ——
   * 抓图是整链路里最贵的一步（PrintWindow 单帧数百 ms + 数 MB base64）。
   * 用户要看画面时点「加载画面」显式置 true，之后刷新会持续带图，直到点「关闭画面」。
   *
   * 【2026-12-24 多 Tab 改造】改为**由宿主控制的全局偏好**（`api.imageEnabled`）：
   * 本组件实例在切 tab 时会被整个卸载，若状态留在组件内，切一次 tab 就回到默认态，
   * 用户会看到「刚开的画面又自己关了」。故上提到 store（`setImageEnabled`），
   * 语义明确为「用户想不想看像素」，一次开启所有 tab 生效。
   * 未注入时（如测试）退回内部 state，保证组件仍可独立使用。
   */
  const [localImageEnabled, setLocalImageEnabled] = useState(false);
  const imageEnabled = api.imageEnabled ?? localImageEnabled;
  const setImageEnabled = api.setImageEnabled ?? setLocalImageEnabled;
  /** 元素快照单独的 loading（与画面 loading 区分：拉结构很快，不该把画面区刷成加载态） */
  const [snapshotLoading, setSnapshotLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [interacting, setInteracting] = useState(false);
  const [typeInput, setTypeInput] = useState("");
  const [now, setNow] = useState(() => Date.now());

  /** 轮询去重：上一帧未返回时不再发起新请求 */
  const inFlightRef = useRef(false);
  /** 元素树去重：结构与画面是两条独立链路，各自都要防并发堆叠 */
  const snapshotInFlightRef = useRef(false);
  /** 会话切换后丢弃旧会话的迟到响应 */
  const targetRef = useRef<string | null>(sessionKey);
  // 在 effect 内同步（而非渲染期直接赋值）：渲染期写 ref 在并发渲染下不安全，
  // 而 effect 在 DOM 提交后、任何 await 恢复前同步执行，时序上足够拦迟到的响应。
  useEffect(() => {
    targetRef.current = sessionKey;
  }, [sessionKey]);

  const capability = info?.capability ?? null;
  const keyboardAvailable = capability?.keyboardChannel === "cdp";

  /* ------------------------------ 本地时钟 ------------------------------
   * 只驱动「N 秒前」文案重渲染，绝不发起任何请求（沿用 BrowserInspector 的设计红线）。
   * 无画面时不启动定时器，避免空面板每秒重渲染。 */
  useEffect(() => {
    if (!frame) return;
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(t);
  }, [frame]);

  /** 拉一次元素快照（独立于画面：拉结构很快，且能在无图状态下工作） */
  const refreshSnapshot = useCallback(async (key: string) => {
    if (!DESKTOP_BACKEND_READY) return;
    if (snapshotInFlightRef.current) return; // 去重：上一轮元素树未回，绝不发下一轮
    snapshotInFlightRef.current = true;
    setSnapshotLoading(true);
    try {
      const snap = await withTimeout(
        desktopSnapshot(key, { maxElements: SNAPSHOT_MAX_ELEMENTS }),
        SCREENSHOT_TIMEOUT_MS,
        "拉取元素树",
      );
      if (targetRef.current !== key) return;
      // null 语义：本次没拿到元素树（命令失败/会话消失）→ UI 显示「暂无数据」，
      // 绝不当成「0 个元素」（那会误导成「界面没有控件」）
      setSnapshot(snap);
    } catch {
      if (targetRef.current !== key) return;
      // 元素树失败不该覆盖画面错误（画面是主线），只把快照置 null
      setSnapshot(null);
    } finally {
      snapshotInFlightRef.current = false;
      if (targetRef.current === key) setSnapshotLoading(false);
    }
  }, []);

  /** 拉一次能力矩阵 + 首帧（会话切换时触发） */
  const bootstrapSession = useCallback(
    async (key: string) => {
      // 骨架阶段：后端未实现，不发起调用（会必然抛 DesktopBackendNotReadyError）。
      // 直接在画面区展示「等待后端接线」占位，比每 2.5s 刷一次同样错误更清晰。
      if (!DESKTOP_BACKEND_READY) {
        setLoading(false);
        setError(null);
        setInfo(null);
        setFrame(null);
        setSnapshot(null);
        return;
      }
      setLoading(true);
      setError(null);
      setInfo(null);
      setFrame(null);
      setSnapshot(null);
      // 元素树与会话能力并行拉：二者互不依赖，串行会让首屏多等一整个往返
      void refreshSnapshot(key);
      try {
        const probed = await withTimeout(desktopProbe(key), SCREENSHOT_TIMEOUT_MS, "能力探测");
        if (targetRef.current !== key) return;
        // 兜底能力矩阵字段（后端新增/缺失字段不应让 UI 崩溃）
        setInfo({ ...probed, capability: normalizeCapability(probed?.capability) });
        // 🚨 关键收敛：默认不拉图（imageEnabled=false）时**根本不发 screenshot**。
        // 因为元素树走独立的 desktop_snapshot 命令，画面这条链路可以完全关掉 ——
        // 「发了再丢掉」会老实抓一张数 MB 的 PNG 再被前端丢弃，既慢又白烧 CPU。
        if (!imageEnabled) return;
        const shot = await withTimeout(
          desktopScreenshot(key, { includeImage: true }),
          SCREENSHOT_TIMEOUT_MS,
          "抓取画面",
        );
        if (targetRef.current !== key) return;
        setFrame(shot);
        // 截图若顺带带了元素树（后端透传后），用它刷新元素列表
        if (shot.snapshot) setSnapshot(shot.snapshot);
      } catch (err) {
        if (targetRef.current !== key) return;
        setError(errText(err));
      } finally {
        if (targetRef.current === key) setLoading(false);
      }
    },
    [imageEnabled, refreshSnapshot],
  );

  /**
   * 单次轮询。
   * @param silently 静默模式下失败**不覆盖已有画面**（避免闪屏），
   *                 但仍会把错误写进 error 状态 —— 保证「失败非静默」。
   */
  const pollOnce = useCallback(
    async (key: string, silently: boolean) => {
      if (inFlightRef.current) return; // 🚨 去重：绝不并发堆请求
      inFlightRef.current = true;
      try {
        // 未开启「加载画面」时，轮询的对象是**元素树**而不是像素图：
        // 结构快照成本远低于 PrintWindow 抓图，且这才是默认模式下用户真正要看的东西。
        if (!imageEnabled) {
          await refreshSnapshot(key);
          return;
        }
        const shot = await withTimeout(
          desktopScreenshot(key, { includeImage: true }),
          SCREENSHOT_TIMEOUT_MS,
          "抓取画面",
        );
        if (targetRef.current !== key) return;
        setFrame(shot);
        if (shot.snapshot) setSnapshot(shot.snapshot);
        setError(null);
      } catch (err) {
        if (targetRef.current !== key) return;
        // 非静默：错误必须可见。silently 只影响「是否保留上一帧」。
        setError(errText(err));
        if (!silently) setFrame(null);
      } finally {
        inFlightRef.current = false;
      }
    },
    [imageEnabled, refreshSnapshot],
  );

  // 会话切换：重建能力矩阵与首帧（imageEnabled 变化也会重建：开/关图要立刻生效）
  useEffect(() => {
    if (!sessionKey) {
      setInfo(null);
      setFrame(null);
      setSnapshot(null);
      setError(null);
      return;
    }
    void bootstrapSession(sessionKey);
  }, [sessionKey, bootstrapSession]);

  // 2.5s 轮询（仅当前会话）
  // 骨架阶段：后端未就绪时不启动定时器 —— 否则每 2.5s 必然失败一次并重渲染，
  // 只会刷出一堆同样的错误。接线（DESKTOP_BACKEND_READY = true）后自动恢复。
  useEffect(() => {
    if (!sessionKey || !DESKTOP_BACKEND_READY) return;
    const timer = window.setInterval(() => void pollOnce(sessionKey, true), POLL_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, [sessionKey, pollOnce]);

  /**
   * 会话切换清理（2026-12-24 多 Tab 改造新增）—— 修复两个此前不会暴露的缺陷。
   *
   * ## 缺陷 A（安全级）：输入框草稿跨会话残留
   * `typeInput` 被 `handleSendText` 用于向**后端会话**发送文本。若不清理，
   * 用户在 A 程序的输入框里打了字、还没发送就切到 B tab，草稿仍在，
   * 一键发送就把 A 的文本打进了 B 进程 —— 这是真实的误操作风险，
   * 不是单纯的「体验瑕疵」。
   *
   * ## 缺陷 B（体验级）：inFlightRef 未按会话隔离 → 快速切 tab 丢首帧
   * 切 tab 瞬间若旧会话的请求仍在飞，`inFlightRef.current === true`，
   * 新会话 `bootstrapSession` 的首帧请求会被去重逻辑直接 return，
   * 用户要干等一整轮 2.5s 轮询才看到画面。
   * 浮窗单会话时代 sessionKey 几乎不变，所以这个 bug 一直没被触发；
   * 多 tab 高频切换会让它变成可感知的卡顿。
   *
   * ## 为什么要「冻结/恢复」而不是直接从零开始
   * 切回来时若画面全空，用户要重新等一轮轮询。故：
   *   · 切走前把当前帧 + 元素树存进宿主缓存（`cacheFrozenFrame`）；
   *   · 切回时先渲染缓存帧（`capturedAt` 保持原值，`ageText` 会诚实显示「已定格 N 秒」），
   *     首轮轮询返回后自然覆盖。
   *
   * ## 刻意**不**恢复的内容
   * 输入框草稿、折叠态、元素搜索词等「操作进行中」的状态跨会话恢复是有害的
   * （正是缺陷 A 的成因），故一律清空。
   */
  const prevSessionRef = useRef<string | null>(sessionKey);
  useEffect(() => {
    const prev = prevSessionRef.current;

    if (prev && prev !== sessionKey) {
      // ① 冻结被切走的会话（仅当宿主提供了缓存口）
      api.cacheFrozenFrame?.(prev, {
        frame,
        snapshot,
        capturedAt: frame?.capturedAt ?? null,
      });
    }

    // ② 去重标记必须按会话重置，否则新会话首帧被旧会话的在飞请求挡住（缺陷 B）
    inFlightRef.current = false;
    snapshotInFlightRef.current = false;

    // ③ 清空会话私有的瞬时态（缺陷 A：防把 A 的文本发进 B 的进程）
    setTypeInput("");
    setInteracting(false);
    setError(null);

    // ④ 恢复目标会话的冻结帧（无缓存则清空，由 bootstrapSession 重新填充）
    if (sessionKey && prev !== sessionKey) {
      const frozen = api.getFrozenFrame?.(sessionKey);
      setFrame(frozen?.frame ?? null);
      setSnapshot(frozen?.snapshot ?? null);
    } else if (!sessionKey) {
      setFrame(null);
      setSnapshot(null);
    }

    prevSessionRef.current = sessionKey;
    // 依赖仅 sessionKey：frame/snapshot 走闭包快照即可，
    // 若把它们放进依赖会导致「每帧采集都触发冻结写回」，形成自循环。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionKey]);

  const manualRefresh = async () => {
    if (!sessionKey) return;
    if (inFlightRef.current) return;
    if (!DESKTOP_BACKEND_READY) {
      // 骨架阶段：明确告知不可用，而不是静默什么都不发生
      notify("虚拟桌面后端未就绪，无法刷新画面", "warning");
      return;
    }
    setLoading(true);
    // 元素树与画面一起刷：用户点「刷新」的意图是「现在是什么状态」，两者都要新
    void refreshSnapshot(sessionKey);
    await pollOnce(sessionKey, false);
    setLoading(false);
  };

  /**
   * 按需加载图：显式开启后才向 IPC 传 `includeImage: true`。
   *
   * 交互设计（重要的取舍）：
   *   · 不做成「只加载这一次的图」—— 否则下一轮 2.5s 轮询又把图丢掉，画面闪一下就没，
   *     用户会以为是 bug；
   *   · 故实现为**粘性开关**：开启后持续带图（轮询/刷新都带），直到用户主动「关闭画面」，
   *     语义与 DevTools 的「录制」按钮一致，状态在头部按钮上可见。
   */
  const enableImage = async () => {
    if (!sessionKey) return;
    setImageEnabled(true);
    if (!DESKTOP_BACKEND_READY) {
      notify("虚拟桌面后端未就绪，无法加载画面", "warning");
      return;
    }
    setLoading(true);
    try {
      const shot = await withTimeout(
        desktopScreenshot(sessionKey, { includeImage: true }),
        SCREENSHOT_TIMEOUT_MS,
        "加载画面",
      );
      if (targetRef.current !== sessionKey) return;
      setFrame(shot);
      if (shot.snapshot) setSnapshot(shot.snapshot);
      setError(null);
      if (!shot.hasImage) {
        // 关键：后端没给图 ≠ 抓图失败，必须说清是哪一侧的问题
        notify("后端未返回图片数据（include_image 可能尚未透传），已保留元素树视图", "warning");
      }
    } catch (err) {
      if (targetRef.current !== sessionKey) return;
      setError(errText(err));
      notify(`加载画面失败：${errText(err)}`, "error");
    } finally {
      if (targetRef.current === sessionKey) setLoading(false);
    }
  };

  /** 关闭画面：回到「只看结构」模式（省流量的默认态） */
  const disableImage = () => {
    setImageEnabled(false);
    setFrame((f) => (f ? { ...f, dataUrl: "", hasImage: false } : f));
  };

  /**
   * 点击回注。
   * 换算基准是 **帧真实像素**（frame.width/height），不是渲染尺寸，
   * 也不是硬编码视口 —— 虚拟桌面窗口大小随目标程序变化。
   */
  const handleViewportClick = async (e: React.MouseEvent<HTMLImageElement>) => {
    if (!sessionKey || !frame || interacting) return;
    if (!DESKTOP_BACKEND_READY) {
      notify("虚拟桌面后端未就绪，点击注入暂不可用", "warning");
      return;
    }
    const img = e.currentTarget;
    const rect = img.getBoundingClientRect();
    const scaleX = frame.width / Math.max(1, rect.width);
    const scaleY = frame.height / Math.max(1, rect.height);
    const x = Math.max(0, Math.min(frame.width, Math.round((e.clientX - rect.left) * scaleX)));
    const y = Math.max(0, Math.min(frame.height, Math.round((e.clientY - rect.top) * scaleY)));

    setInteracting(true);
    try {
      const res = await withTimeout(desktopClick(sessionKey, x, y), SCREENSHOT_TIMEOUT_MS, "点击注入");
      // 语义纠正（来自 P0-B 实测）：diff 未超噪声底 + 点位在空白处，
      // 含义是「该点位无控件」，**不是注入失败**，不要报 error。
      if (res.changed) {
        notify(`已点击 (${x}, ${y})，画面变化 ${res.diffPercent.toFixed(2)}%`, "info");
      } else {
        notify(`已点击 (${x}, ${y})，该点位无可见变化（可能落在空白处）`, "warning");
      }
      setTimeout(() => void pollOnce(sessionKey, true), 250);
    } catch (err) {
      notify(`点击注入失败：${errText(err)}`, "error");
    } finally {
      setInteracting(false);
    }
  };

  /**
   * 点元素列表里的一项：直接用它自己的**帧内中心**（center）点击。
   *
   * 为什么用 center 而不是让用户去图上瞄准：`center` 是后端从 UIA
   * `BoundingRectangle` 换算出来的，实测与屏幕坐标逐值一致、误差 0px；
   * 而肉眼在缩放后的图上取点会系统性偏移。这是「元素锚点」相对「视觉点击」的
   * 核心收益 —— 面板把它暴露出来，用户就能验证模型将来会点哪里。
   *
   * 注意：面板这里走的是 `desktop_click(x,y)`（坐标通道），
   * 真正让模型用 label 的是工具面 `desktop_batch(click label=N)`。
   * 保留坐标通道是为了不依赖 label 缓存的新鲜度（面板可能看到的是 30s 前的快照）。
   */
  const handleElementClick = async (el: UiaElement) => {
    if (!sessionKey || interacting) return;
    if (!DESKTOP_BACKEND_READY) {
      notify("虚拟桌面后端未就绪，点击注入暂不可用", "warning");
      return;
    }
    if (el.offscreen) {
      // 实测结论：offscreen 元素的 bounds 不可信（跨屏/滚动列表）
      notify(`元素 label=${el.label} 在屏幕外，坐标不可信，请先滚动到可视区域`, "warning");
      return;
    }
    setInteracting(true);
    try {
      const res = await withTimeout(
        desktopClick(sessionKey, el.center.x, el.center.y),
        SCREENSHOT_TIMEOUT_MS,
        "点击元素",
      );
      if (res.changed) {
        notify(`已点击 label=${el.label}（${el.center.x}, ${el.center.y}），画面变化 ${res.diffPercent.toFixed(2)}%`, "info");
      } else {
        notify(`已点击 label=${el.label}（${el.center.x}, ${el.center.y}），无明显视觉变化`, "warning");
      }
      setTimeout(() => void pollOnce(sessionKey, true), 250);
      setTimeout(() => void refreshSnapshot(sessionKey), 600);
    } catch (err) {
      notify(`点击元素失败：${errText(err)}`, "error");
    } finally {
      setInteracting(false);
    }
  };

  const handleSendText = async () => {
    if (!sessionKey || !typeInput || interacting || !keyboardAvailable) return;
    setInteracting(true);
    try {
      await withTimeout(desktopType(sessionKey, typeInput), SCREENSHOT_TIMEOUT_MS, "文本输入");
      notify(`已输入："${typeInput}"`, "info");
      setTypeInput("");
      setTimeout(() => void pollOnce(sessionKey, true), 600);
    } catch (err) {
      notify(`文本输入失败：${errText(err)}`, "error");
    } finally {
      setInteracting(false);
    }
  };

  const staleMs = frame ? now - frame.capturedAt : 0;
  const isStale = !!frame && staleMs > STALE_WARN_MS;

  const ageText = useMemo(() => {
    if (!frame) return "";
    const s = Math.max(0, Math.round(staleMs / 1000));
    return s < 1 ? "刚刚" : `${s} 秒前`;
  }, [frame, staleMs]);

  /**
   * a11y 状态判定（三段式，绝不把「未知」说成「未启用」）：
   *   ok    = 元素数 ≥ 阈值，树是完整的
   *   low   = 元素数 < 阈值，且后端**确认**已追加 a11y flag → 该程序本身不暴露可访问性树
   *   off   = 元素数 < 阈值，且后端**确认**未追加 flag → 提示重启并开 a11y
   *   unknown = 拿不到元素数（命令层未透传）→ 只提示「未透传」，不误导用户去重启
   */
  const a11yState: "ok" | "low" | "off" | "unknown" = useMemo(() => {
    const total = snapshot ? Math.max(snapshot.descendantCount, snapshot.count) : null;
    if (total === null) return "unknown";
    if (total >= LOW_ELEMENT_WARN_THRESHOLD) return "ok";
    return snapshot?.a11yForceEnabled ? "low" : "off";
  }, [snapshot]);

  /** 元素列表：可点的排前面（开发者工具的信息密度取舍：先看能点什么） */
  const clickableElements = useMemo(() => {
    if (!snapshot) return [] as UiaElement[];
    const rank = (el: UiaElement) => (el.offscreen ? 3 : el.usableName ? 0 : el.isInvokable ? 1 : 2);
    return [...snapshot.elements].sort((a, b) => rank(a) - rank(b) || a.label - b.label);
  }, [snapshot]);

  /* ------------------------------- 渲染 ------------------------------- */

  /**
   * 是否占满窗口形态（2026-12-24 布局改造）。
   *
   * 这个布尔驱动**三处**布局差异，别只改一处：
   *   ① 根容器：flex-1 占满 vs fixed 固定宽度
   *   ② 主体：左右分栏（截图 | 元素列表）vs 竖向堆叠
   *   ③ 元素列表：独立右栏可滚动 vs 底部固定 max-h
   * 原因：浮窗模式宽度只有 560px，左右分栏会把截图挤到不可用；
   * 而独立窗口 1280px 下竖向堆叠又让截图只占一小条、下方留白。
   */
  const embedded = api.embedded === true;

  return (
    <div
      className={
        embedded
          ? // 占满窗口：不画边框/圆角/阴影（OS 窗口已有），min-h-0 是内部滚动区生效的前提
            "flex-1 min-h-0 bg-panel flex flex-col overflow-hidden text-ink relative"
          : "fixed right-4 top-16 z-40 w-[560px] max-w-[calc(100vw-2rem)] max-h-[calc(100vh-6rem)] flex flex-col rounded-xl border border-edge bg-panel shadow-2xl overflow-hidden"
      }
    >
      {/* 头部：标题 + 会话键 + 操作按钮 */}
      <div
        className={`flex items-center gap-2 shrink-0 border-b border-edge bg-panel3/60 ${
          embedded ? "h-10 px-3" : "h-9 px-2.5"
        }`}
      >
        <Monitor size={13} className="text-accent shrink-0" />
        {/* 占满模式下 WindowHeader 已写「虚拟桌面工作台」，这里不再重复品牌文案，
            只保留一个短的区段标识；浮窗模式仍需要它说明自己是什么。 */}
        <span className="text-[12px] font-medium text-ink shrink-0">
          {embedded ? "当前会话" : "虚拟桌面"}
        </span>
        {sessionKey ? (
          <span
            className="text-[10.5px] font-mono text-inkdim truncate min-w-0 max-w-[280px]"
            title={sessionKey}
          >
            {sessionKey}
          </span>
        ) : (
          <span className="text-[10.5px] text-inkdim/70">未选择会话</span>
        )}
        <div className="flex-1" />
        {/* 元素数统计：一眼看到「模型能点什么」。unknown 显示 — 而不是 0 */}
        <span
          className="text-[10px] font-mono shrink-0 px-1 rounded border border-edge/60 text-inkdim"
          title={
            snapshot
              ? `UIA 树节点 ${snapshot.descendantCount}，有 name ${snapshot.namedCount}，返回 ${snapshot.count} 条（上限 ${snapshot.maxElements}）`
              : "元素树尚未透传（后端命令层待更新），暂无法统计"
          }
        >
          {snapshot ? `元素 ${snapshot.count}` : "元素 —"}
        </span>
        {/* 按需加载图：默认关闭（后端 include_image 默认 false，省 token） */}
        <button
          onClick={() => void (imageEnabled ? disableImage() : enableImage())}
          className={`flex items-center gap-1 px-1.5 h-[20px] rounded border text-[10px] transition-colors cursor-pointer disabled:opacity-40 ${
            imageEnabled
              ? "border-accent/50 bg-accent/15 text-accent"
              : "border-edge/60 bg-panel3/60 text-inkdim hover:text-ink"
          }`}
          disabled={!sessionKey || loading}
          title={
            imageEnabled
              ? "已开启画面加载：每轮刷新都会带图（较慢、耗流量）。点击回到「只看元素树」模式"
              : "默认只取文本元素树（后端 include_image=false）。点击才真正拉取画面像素"
          }
        >
          <ImageIcon size={11} />
          {imageEnabled ? "关闭画面" : "加载画面"}
        </button>
        {frame && (
          <span
            className={`text-[10px] font-mono shrink-0 ${isStale ? "text-amber-400" : "text-inkdim/70"}`}
            title={isStale ? "超过 8s 未刷新新帧，画面可能已定格" : "画面新鲜度"}
          >
            {ageText}
          </span>
        )}
        <button
          onClick={() => void manualRefresh()}
          className="p-1 rounded text-inkdim hover:text-ink hover:bg-panel transition-colors cursor-pointer disabled:opacity-40"
          disabled={!sessionKey || loading}
          title="立即刷新（元素树 + 画面）"
        >
          <RefreshCw size={12} className={loading ? "animate-spin" : ""} />
        </button>
        {/* 【2026-12-24】面板内关闭按钮已移除：浮窗宿主已删除，
            关闭窗口统一走 WindowHeader（操作系统窗口职责），组件不再感知窗口形态。 */}
      </div>

      {/* 后端未就绪横幅：骨架阶段的显式说明，避免用户误判为 bug */}
      {!DESKTOP_BACKEND_READY && (
        <div className="flex items-start gap-1.5 px-2.5 py-1.5 text-[10.5px] leading-relaxed text-amber-400 bg-amber-500/10 border-b border-amber-500/20 shrink-0">
          <Info size={12} className="shrink-0 mt-0.5" />
          <span>
            前端骨架阶段：后端 <span className="font-mono">desktop_*</span> 命令尚未实现，
            截图与注入链路暂不可用（接口签名已预留在 <span className="font-mono">src/desktop-panel/bridge.ts</span>）。
          </span>
        </div>
      )}

      {/* 能力矩阵：让用户知道「为什么某些功能不可用」，而不是功能悄悄消失 */}
      {capability && (
        <div className="flex flex-wrap items-center gap-1 px-2.5 py-1.5 border-b border-edge/60 bg-panel shrink-0">
          <CapChip
            label="抓图"
            value={capability.captureChannel}
            tone={capability.captureChannel === "printwindow" ? "ok" : "bad"}
            title="仅 PrintWindow(PW_RENDERFULLCONTENT=2) 通道可信；bitblt/pw0 会得到空图"
          />
          <CapChip
            label="注入靶点"
            value={capability.injectTarget === "child" ? `child#${capability.injectTargetHwnd ?? "?"}` : "root"}
            tone={capability.injectTarget === "child" ? "ok" : "warn"}
            title="自绘框架必须打到客户区面积最大的子窗口，打根窗口会被静默丢弃"
          />
          <CapChip
            label="键盘"
            value={capability.keyboardChannel}
            tone={capability.keyboardChannel === "cdp" ? "ok" : "bad"}
            title="自绘框架无 CDP，不支持文本输入注入"
          />
          <CapChip
            label="CDP"
            value={capability.cdpAvailable ? "可用" : "不可用"}
            tone={capability.cdpAvailable ? "ok" : "muted"}
          />
          <CapChip
            label="UIA"
            value={capability.uiaAvailable ? (capability.uiaNamesUsable ? "可定位" : "有树·Name空") : "无"}
            tone={capability.uiaAvailable ? (capability.uiaNamesUsable ? "ok" : "warn") : "muted"}
            title="自绘框架常有 UIA 树但控件 Name 全为空，无法按 Name 定位，只能坐标点击"
          />
          {/* a11y 状态：决定「元素树是否可信」，三段式区分「确认未启用 / 程序没暴露 / 未知」 */}
          <CapChip
            label="a11y"
            value={
              capability.a11yForceEnabled === undefined
                ? "未知"
                : capability.a11yForceEnabled
                  ? "已强制"
                  : "未强制"
            }
            tone={
              capability.a11yForceEnabled === undefined
                ? "muted"
                : capability.a11yForceEnabled
                  ? "ok"
                  : "warn"
            }
            title="启动时是否追加 --force-renderer-accessibility。Chromium/Electron 不带该 flag 只有 14 个外壳节点，带 flag 有 400+ 元素；「未知」= 后端命令层尚未透传这一位"
          />
          <CapChip
            label="框架"
            value={capability.frameworkHint}
            tone="muted"
          />
          <CapChip
            label="光标防伪"
            value={capability.cursorPosGuarded ? "不校验" : "校验"}
            tone={capability.cursorPosGuarded ? "ok" : "warn"}
            title="不校验 = 坐标只取自消息 lParam，PostMessage 注入可生效"
          />
        </div>
      )}

      {/* ────────────── 主体 ──────────────
       * 占满模式：左右分栏（左=截图主角，右=UIA 元素列表独立可滚动）
       * 浮窗模式：竖向堆叠（560px 太窄，分栏会把截图挤死）
       * min-h-0 必须给到 flex 容器与子项，否则内部 overflow-auto 不生效。 */}
      <div className={embedded ? "flex-1 min-h-0 flex" : "flex-1 min-h-0 flex flex-col"}>
      {/* 画面区：空态 / 加载态 / 错误态 / 正常 四态齐全，绝不白屏 */}
      <div
        className={
          embedded
            ? "relative flex-1 min-w-0 min-h-0 bg-black/40 flex items-center justify-center overflow-auto"
            : "relative flex-1 min-h-[180px] bg-black/40 flex items-center justify-center overflow-auto"
        }
      >
        {!sessionKey ? (
          <div className="flex flex-col items-center gap-1.5 text-inkdim/70 px-6 py-10 text-center">
            <Monitor size={26} className="opacity-40" />
            <div className="text-[12px] text-inkdim">尚未选择虚拟桌面会话</div>
            <div className="text-[10.5px] leading-relaxed">
              请先由 Agent 调用 <span className="font-mono text-inkdim">desktop_launch</span> 启动目标程序，
              <br />
              或在会话中选择已有的虚拟桌面。
            </div>
          </div>
        ) : error && !frame && !imageEnabled ? (
          <div className="flex flex-col items-center gap-1.5 text-red-400 px-6 py-10 text-center">
            <AlertTriangle size={24} className="opacity-70" />
            <div className="text-[12px] font-medium">刷新失败</div>
            <div className="text-[10.5px] leading-relaxed max-w-[440px] break-words text-red-300/90">{error}</div>
            <button
              onClick={() => sessionKey && void bootstrapSession(sessionKey)}
              className="mt-1 px-2 py-1 rounded-md text-[11px] border border-edge/60 bg-panel hover:bg-panel3 text-inkdim hover:text-ink transition-colors cursor-pointer"
            >
              重试
            </button>
          </div>
        ) : !imageEnabled ? (
          /* 默认态：不拉图 —— 明确告知这是「省 token 的刻意设计」，不是故障 */
          <div className="flex flex-col items-center gap-1.5 text-inkdim/70 px-6 py-8 text-center">
            <ImageIcon size={24} className="opacity-40" />
            <div className="text-[11.5px] text-inkdim">画面未加载（按需加载模式）</div>
            <div className="text-[10.5px] leading-relaxed max-w-[400px]">
              默认只取 UIA 元素树，不拉取像素图（后端
              <span className="font-mono"> include_image=false</span>，这是最大一笔 token 节省）。
              <br />
              需要看实际画面时点上方「加载画面」；元素树已在下方列出，可直接点。
            </div>
          </div>
        ) : loading && !frame ? (
          <div className="flex flex-col items-center gap-2 text-inkdim/70 px-6 py-10">
            <RefreshCw size={20} className="animate-spin opacity-60" />
            <div className="text-[11px]">正在加载虚拟桌面画面…</div>
          </div>
        ) : frame && frame.hasImage ? (
          <img
            src={frame.dataUrl}
            alt="虚拟桌面截图"
            className={`select-none max-h-full max-w-full object-contain ${
              interacting ? "cursor-progress" : "cursor-crosshair"
            }`}
            onClick={(e) => void handleViewportClick(e)}
            draggable={false}
          />
        ) : (
          // 已开启加载图，但后端没给像素（抓帧被门禁拒绝 / 会话窗口未就绪）—— 说清是哪一侧的问题
          <div className="flex flex-col items-center gap-1.5 text-amber-400/90 px-6 py-8 text-center">
            <AlertTriangle size={22} className="opacity-70" />
            <div className="text-[11.5px]">后端未返回图片数据</div>
            <div className="text-[10.5px] leading-relaxed max-w-[420px]">
              可能是目标窗口尚未绘制完成，或<span className="font-mono"> include_image </span>未开启。
              <br />
              元素树通道独立于画面，可继续用下方列表点击。
            </div>
          </div>
        )}

        {/* 已有画面但轮询失败：叠加层提示，不覆盖画面（避免闪屏） */}
        {error && frame && (
          <div className="absolute left-0 right-0 bottom-0 px-2 py-1 text-[10.5px] text-red-300 bg-red-950/80 border-t border-red-500/30">
            刷新失败：{error}
          </div>
        )}
      </div>

      {/* ───────────────────────── 元素树区（元素锚点） ─────────────────────────
       * 这是二期改造的核心可见收益：模型能点什么，用户在这里就能看到并手动验证。
       * 信息密度取舍：每行一条，单行不换行溢出省略；label 用等宽字体便于引用。
       *
       * 占满模式：独立右栏（320px，边框在左侧），高度随窗口撑满、内部滚动；
       * 浮窗模式：底部横向区块，max-h 限高。 */}
      <div
        className={
          embedded
            ? "w-[320px] shrink-0 min-h-0 border-l border-edge bg-panel/80 flex flex-col"
            : "shrink-0 border-t border-edge bg-panel/80 flex flex-col max-h-[190px]"
        }
      >
        <div className="flex items-center gap-1.5 px-2.5 h-7 shrink-0 border-b border-edge/60">
          <span className="text-[11px] text-inkdim">UIA 元素</span>
          {snapshot ? (
            <span className="text-[10px] font-mono text-inkdim/80">
              {snapshot.count} 条 / 节点 {snapshot.descendantCount} / 有name {snapshot.namedCount}
            </span>
          ) : (
            <span className="text-[10px] text-inkdim/60">暂无数据</span>
          )}
          <div className="flex-1" />
          {snapshotLoading && <RefreshCw size={10} className="animate-spin text-inkdim/60" />}
          <button
            onClick={() => sessionKey && void refreshSnapshot(sessionKey)}
            disabled={!sessionKey || snapshotLoading}
            className="p-0.5 rounded text-inkdim hover:text-ink hover:bg-panel3 transition-colors cursor-pointer disabled:opacity-40"
            title="重新拉取元素树（label 会重新编号，旧 label 失效）"
          >
            <RefreshCw size={11} />
          </button>
        </div>

        {/* a11y 状态提示：只在「元素少」时出现，且区分「确认未启用」与「未知」 */}
        {a11yState !== "ok" && (
          <div
            className={`flex items-start gap-1.5 px-2.5 py-1 text-[10px] leading-relaxed border-b shrink-0 ${
              a11yState === "off"
                ? "text-amber-400 bg-amber-500/10 border-amber-500/20"
                : a11yState === "low"
                  ? "text-inkdim bg-panel3/60 border-edge/40"
                  : "text-inkdim/80 bg-panel3/40 border-edge/40"
            }`}
          >
            <Info size={11} className="shrink-0 mt-0.5" />
            <span>
              {a11yState === "off" && (
                <>
                  当前元素数偏少（{snapshot ? Math.max(snapshot.descendantCount, snapshot.count) : 0} &lt;{" "}
                  {LOW_ELEMENT_WARN_THRESHOLD}），且会话未启用 a11y：
                  Chromium/Electron 不追加 <span className="font-mono">--force-renderer-accessibility</span>{" "}
                  时只有 14 个外壳节点。请用{" "}
                  <span className="font-mono">desktop_launch(a11y:true, restart:true)</span> 重启后重试。
                </>
              )}
              {a11yState === "low" && (
                <>
                  已启用 a11y flag 但元素仍然很少：更可能是该程序本身没有暴露可访问性树
                  （自绘框架/游戏），而非 a11y 未启用。建议改用「加载画面」后坐标点击。
                </>
              )}
              {a11yState === "unknown" && (
                <>
                  尚未拿到元素快照（会话刚建立或目标窗口还未建好），暂无法判断 a11y 是否生效。
                  下方列表为空是「还没拉到」，不代表目标程序没有控件。
                </>
              )}
            </span>
          </div>
        )}

        {/* 后端 warnings 原样展示（已实测它们带具体的重启建议，比前端自己编文案准） */}
        {snapshot && snapshot.warnings.length > 0 && (
          <div className="px-2.5 py-1 text-[10px] leading-relaxed text-inkdim/80 bg-panel3/30 border-b border-edge/40 shrink-0 max-h-[52px] overflow-auto">
            {snapshot.warnings.map((w, i) => (
              <div key={i}>· {w}</div>
            ))}
          </div>
        )}

        <div className="flex-1 min-h-0 overflow-auto">
          {clickableElements.length === 0 ? (
            <div className="px-2.5 py-2 text-[10.5px] text-inkdim/60">
              {snapshot
                ? "本次快照没有可展示的元素（可能是界面空白，或全部被过滤）。"
                : "暂无元素数据。点击右上角刷新，或等目标窗口建好后自动拉取。"}
            </div>
          ) : (
            clickableElements.map((el) => (
              <button
                key={`${el.label}-${el.automationId}-${el.center.x},${el.center.y}`}
                onClick={() => void handleElementClick(el)}
                disabled={interacting}
                title={`bounds(屏幕) ${el.bounds.left},${el.bounds.top},${el.bounds.right},${el.bounds.bottom}
frameBounds(帧内) ${el.frameBounds.left},${el.frameBounds.top},${el.frameBounds.right},${el.frameBounds.bottom}
center(帧内可点) ${el.center.x},${el.center.y}
class ${el.className || "-"}${el.offscreen ? "\n⚠️ offscreen：坐标不可信" : ""}`}
                className={`w-full flex items-center gap-1.5 px-2 h-[19px] text-[10.5px] text-left border-b border-edge/20 transition-colors cursor-pointer disabled:opacity-40 ${
                  el.offscreen
                    ? "text-inkdim/45 hover:bg-panel3/60"
                    : "text-inkdim hover:bg-panel3 hover:text-ink"
                }`}
              >
                <span className="font-mono text-accent/80 shrink-0 w-[30px] text-right">#{el.label}</span>
                <span
                  className={`shrink-0 px-1 rounded text-[9.5px] border ${
                    el.isInvokable
                      ? "border-emerald-500/30 text-emerald-400 bg-emerald-500/10"
                      : "border-edge/50 text-inkdim/70"
                  }`}
                  title={el.isInvokable ? "支持 InvokePattern：可被 UIA 直接调用" : `ControlType: ${el.controlType}`}
                >
                  {el.role || "?"}
                </span>
                <span className={`flex-1 min-w-0 truncate ${el.usableName ? "" : "italic opacity-50"}`}>
                  {el.usableName ? el.name : el.automationId || "(无名称)"}
                </span>
                <span className="font-mono text-[9.5px] text-inkdim/50 shrink-0">
                  {el.center.x},{el.center.y}
                </span>
                {!el.enabled && <span className="text-[9px] text-red-400/70 shrink-0">禁用</span>}
                {el.offscreen && <span className="text-[9px] text-amber-400/70 shrink-0">屏外</span>}
              </button>
            ))
          )}
        </div>
      </div>
      </div>
      {/* ── 主体分栏结束（上面的空行注释见「主体」处） ── */}

      {/* 键盘分级区（固定在窗口底部，不参与上面左右分栏） */}
      <div className="shrink-0 border-t border-edge bg-panel3/40 px-2.5 py-2 flex flex-col gap-1.5">
        <div className="flex items-center gap-1.5 text-[10.5px]">
          <Keyboard size={12} className={keyboardAvailable ? "text-accent" : "text-inkdim/60"} />
          <span className="text-inkdim">文本输入</span>
          <span
            className={`font-mono ${keyboardAvailable ? "text-emerald-400" : "text-red-400"}`}
          >
            {capability ? (keyboardAvailable ? "CDP 通道" : "不支持") : "—"}
          </span>
          {capability && !keyboardAvailable && (
            <span className="text-[10px] text-amber-400/90">
              该程序不支持文本输入注入（自绘框架无 CDP 通道），请改用鼠标点击或由 Agent 走 desktop_type
            </span>
          )}
        </div>
        <div className="flex items-center gap-1.5">
          <input
            value={typeInput}
            onChange={(e) => setTypeInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSendText();
            }}
            disabled={!keyboardAvailable || interacting}
            placeholder={
              keyboardAvailable ? "输入文本，回车发送到目标程序" : "该程序不支持文本输入注入（输入框已禁用）"
            }
            title={
              keyboardAvailable
                ? "通过 CDP dispatchKeyEvent/insertText 注入"
                : "capability.keyboardChannel = 'none'：自绘框架无 CDP 端点，无法注入文本"
            }
            className="flex-1 h-7 px-2 rounded-md bg-panel border border-edge/60 text-[11.5px] text-ink placeholder:text-inkdim/50 outline-none focus:border-accent/60 disabled:opacity-50 disabled:cursor-not-allowed"
          />
          <button
            onClick={() => void handleSendText()}
            disabled={!keyboardAvailable || !typeInput || interacting}
            className="h-7 px-2.5 rounded-md text-[11.5px] border border-edge/60 bg-panel hover:bg-panel3 text-inkdim hover:text-ink transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed flex items-center gap-1"
          >
            <Send size={11} />
            发送
          </button>
        </div>
      </div>
    </div>
  );
}
