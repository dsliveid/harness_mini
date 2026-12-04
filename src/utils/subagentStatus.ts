/**
 * 子 Agent 状态展示映射 —— 前端唯一入口。
 *
 * 设计铁律（2026-12-04 事故复盘）：
 * 1. **禁止在此处再做业务判断**。状态判定只存在于后端 `determine_subagent_status`，
 *    前端只负责把后端下发的 `subagentStatusCode` 翻译成颜色/图标/文案。
 * 2. **禁止 else 兜底成功态**。历史 bug：`SubprocessBranchTree.tsx` 用
 *    `status === "failed" ? 已终止 : 已完成` 的三元兜底，导致被级联终止（cancelled）
 *    的子任务在 UI 上全部显示绿色对勾「已完成」，与会话事实完全相反。
 * 3. **缺数据必须降级为中性态**。`subagentStatusCode` 为空（老数据/未覆盖的 IPC 出口）时
 *    返回「待推进」灰点，绝不允许伪装成成功。
 */

export type SubagentStatusTone = "running" | "success" | "failed" | "cancelled" | "pending" | "neutral";

export interface SubagentStatusView {
  /** 展示文案（简短，用于徽章/status 旁） */
  label: string;
  /** 语义色调，供组件选择 class */
  tone: SubagentStatusTone;
  /** 图标类型：spinner=旋转 / check=对勾 / alert=警告 / dot=中性圆点 */
  icon: "spinner" | "check" | "alert" | "dot";
  /** 是否成功态——**唯一**判据，禁止组件自行推断 */
  isSuccess: boolean;
  /** 是否已终止（取消/失败/步数上限），用于「已结束但非成功」的统一表达 */
  isTerminated: boolean;
  /** 完整文案（后端下发，含原因说明，可用于 title 悬浮提示） */
  detail?: string;
}

const NEUTRAL: SubagentStatusView = {
  label: "待推进",
  tone: "neutral",
  icon: "dot",
  isSuccess: false,
  isTerminated: false,
};

/**
 * 把后端 `subagentStatusCode` 映射为展示态。
 *
 * @param code      后端下发的机器判定码（`Session.subagentStatusCode`）
 * @param delivered 后端下发的成功交付标记（`Session.subagentDelivered`）
 * @param label     后端下发的完整文案（`Session.subagentStatusLabel`）
 * @param isRunning 实时运行态（`runStatus[id] === "running"`），用于抢占已完成态
 */
export function resolveSubagentStatus(
  code?: string | null,
  delivered?: boolean | null,
  label?: string | null,
  isRunning?: boolean
): SubagentStatusView {
  // 实时运行中最优先（后端快照可能滞后于事件流）
  if (isRunning) {
    return { label: "执行中", tone: "running", icon: "spinner", isSuccess: false, isTerminated: false, detail: label ?? undefined };
  }

  switch (code) {
    case "running":
      return { label: "执行中", tone: "running", icon: "spinner", isSuccess: false, isTerminated: false, detail: label ?? undefined };

    case "pending_approval":
      return { label: "待审批", tone: "pending", icon: "alert", isSuccess: false, isTerminated: false, detail: label ?? undefined };

    case "completed":
      // 双重保险：必须 delivered === true 才点亮成功态
      if (delivered === false) {
        return { label: "未交付", tone: "cancelled", icon: "alert", isSuccess: false, isTerminated: true, detail: label ?? undefined };
      }
      return { label: "已完成", tone: "success", icon: "check", isSuccess: true, isTerminated: false, detail: label ?? undefined };

    case "failed":
      return { label: "执行异常", tone: "failed", icon: "alert", isSuccess: false, isTerminated: true, detail: label ?? undefined };

    case "cancelled":
      return { label: "已终止", tone: "cancelled", icon: "alert", isSuccess: false, isTerminated: true, detail: label ?? undefined };

    case "max_steps_reached":
      return { label: "步数上限", tone: "cancelled", icon: "alert", isSuccess: false, isTerminated: true, detail: label ?? undefined };

    case "interrupted":
      return { label: "已中断", tone: "cancelled", icon: "alert", isSuccess: false, isTerminated: true, detail: label ?? undefined };

    default:
      // 缺数据 / 未知码：中性降级，严禁回退成功态
      return { ...NEUTRAL, detail: label ?? undefined };
  }
}

/** 便捷重载：直接吃一个 Session 对象 */
export function resolveSessionStatus(
  session?: { subagentStatusCode?: string | null; subagentDelivered?: boolean | null; subagentStatusLabel?: string | null } | null,
  isRunning?: boolean
): SubagentStatusView {
  if (!session) return NEUTRAL;
  return resolveSubagentStatus(
    session.subagentStatusCode,
    session.subagentDelivered,
    session.subagentStatusLabel,
    isRunning
  );
}

/** 批次聚合结论：用于「子任务群组」「主进程根节点」等处，替代 anyRunning/allCompleted 的本地推导 */
export interface SubagentGroupView {
  label: string;
  tone: SubagentStatusTone;
  /** 是否全部成功交付 */
  allDelivered: boolean;
  /** 是否存在已终止（未交付）的子任务 */
  hasTerminated: boolean;
  /** 是否仍在执行 */
  isAnyRunning: boolean;
}

export function resolveSubagentGroup(
  sessions: Array<{ subagentStatusCode?: string | null; subagentDelivered?: boolean | null }>,
  runStatusMap: Record<string, string> = {},
  ids: string[] = []
): SubagentGroupView {
  if (sessions.length === 0) {
    return { label: "待推进", tone: "neutral", allDelivered: false, hasTerminated: false, isAnyRunning: false };
  }
  const isAnyRunning = ids.some((id) => runStatusMap[id] === "running");
  if (isAnyRunning) {
    return { label: "并发执行中", tone: "running", allDelivered: false, hasTerminated: false, isAnyRunning: true };
  }
  // 以 delivered 为唯一口径：只有全部 delivered 才是「全部就绪」
  const allDelivered = sessions.every((s) => s.subagentDelivered === true);
  const hasTerminated = sessions.some(
    (s) => s.subagentDelivered === false && s.subagentStatusCode != null
  );
  if (allDelivered) {
    return { label: "全部就绪", tone: "success", allDelivered: true, hasTerminated: false, isAnyRunning: false };
  }
  if (hasTerminated) {
    return { label: "已终止", tone: "cancelled", allDelivered: false, hasTerminated: true, isAnyRunning: false };
  }
  return { label: "待推进", tone: "neutral", allDelivered: false, hasTerminated, isAnyRunning: false };
}
