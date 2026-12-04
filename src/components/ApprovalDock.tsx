import { useEffect, useMemo, useState, type ReactNode } from "react";
import { ipc } from "../ipc";
import { useStore } from "../store";
import type { ApprovalReq, CompactionReq, SidebarPendingItem } from "../types";
import { CompactionDetailModal } from "./CompactionDetailModal";
import {
  ShieldAlert,
  Clock,
  Sparkles,
  Check,
  ChevronRight,
  ChevronLeft,
  ShieldCheck,
  Zap,
  RefreshCw,
} from "./Icons";

/**
 * 服务端权威截止时刻倒计时 hook（统一审批侧栏与 StepApprovalCard 共用）
 *
 * 时间基准一律取自后端下发的 `deadlineMs`（epoch 毫秒），前端绝不用本地 createdAt 推算，
 * 从而规避「事件到达延迟导致倒计时虚高」与「重开窗口倒计时归零」两类漂移。
 */
export function useDeadlineCountdown(deadlineMs: number | undefined, paused: boolean) {
  const [remain, setRemain] = useState(() => Math.max(0, (deadlineMs ?? 0) - Date.now()));
  useEffect(() => {
    if (!deadlineMs || paused) return;
    const tick = () => setRemain(Math.max(0, deadlineMs - Date.now()));
    tick();
    const t = setInterval(tick, 500);
    return () => clearInterval(t);
  }, [deadlineMs, paused]);
  return remain;
}

/** 角色中文标签（与 SubprocessBranchTree 的 ROLE_INFO 保持一致口径） */
const ROLE_LABELS: Record<string, string> = {
  frontend: "前端开发",
  backend: "后端开发",
  testing: "测试校验",
  review: "代码审阅",
  fullstack: "全栈开发",
  collaborator: "协作者",
};

function roleLabel(role?: string | null): string | null {
  if (!role) return null;
  return ROLE_LABELS[role] ?? role;
}

/** 是否为步数扩展类审批 */
function isStepExtension(item: ApprovalReq): boolean {
  return item.kind === "step_extension" || item.risk === "step_extension";
}

/** 来源徽章：仅当触发会话 ≠ 归属会话（即来自子任务/协作者）时展示 */
function SourceBadge({ item }: { item: ApprovalReq }) {
  if (!item.ownerSessionId || item.sessionId === item.ownerSessionId) return null;
  const label = roleLabel(item.ownerSessionRole);
  return (
    <span className="inline-flex items-center gap-1 text-[10px] px-1.5 py-0.5 rounded bg-panel3/80 text-inkdim border border-edge">
      <ChevronRight size={10} />
      <span className="truncate max-w-[140px]">{item.ownerSessionTitle || "子任务"}</span>
      {label && <span className="text-accent/90">· {label}</span>}
    </span>
  );
}

/** 卡片外壳 */
function DockCard({
  tone,
  icon,
  title,
  extra,
  children,
}: {
  tone: "amber" | "accent" | "settled";
  icon: ReactNode;
  title: string;
  extra?: ReactNode;
  children: ReactNode;
}) {
  const toneCls =
    tone === "settled"
      ? "border-emerald-500/30 bg-emerald-500/5"
      : tone === "accent"
        ? "border-accent/35 bg-accent/5"
        : "border-amber-500/35 bg-amber-500/5";
  const iconCls =
    tone === "settled" ? "text-emerald-400" : tone === "accent" ? "text-accent" : "text-amber-400";
  return (
    <div className={`rounded-xl border ${toneCls} p-2.5 flex flex-col gap-1.5`}>
      <div className="flex items-center gap-1.5 flex-wrap">
        <span className={`shrink-0 ${iconCls}`}>{icon}</span>
        <span className="text-[12px] font-medium text-ink">{title}</span>
        {extra}
      </div>
      {children}
    </div>
  );
}

/** 工具审批条目（就地侧栏紧凑版） */
function ToolApprovalItem({ item }: { item: SidebarPendingItem & { type: "approval" } }) {
  const approvalDone = useStore((s) => s.approvalDone);
  const acknowledgeSettled = useStore((s) => s.acknowledgeSettled);
  const pushToast = useStore((s) => s.pushToast);
  const [denyOpen, setDenyOpen] = useState(false);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);

  const riskLabel =
    item.toolName === "temp_merge"
      ? "把临时空间变更合并写回原始目录"
      : item.toolName === "temp_restore"
        ? "恢复临时空间（丢弃之后的修改）"
        : item.risk === "execute"
          ? "执行命令"
          : item.risk === "path"
            ? "访问工作区之外的路径"
            : "写入文件";

  const respond = async (decision: string, r?: string) => {
    setBusy(true);
    approvalDone(item.eventId);
    try {
      await ipc.respondApproval(item.eventId, decision, r);
    } catch (e) {
      pushToast(String(e));
    } finally {
      setBusy(false);
    }
  };

  if (item.settled) {
    return (
      <DockCard
        tone="settled"
        icon={<Check size={13} />}
        title="工具审批已自动放行"
        extra={<SourceBadge item={item} />}
      >
        <div className="text-[11px] text-inkdim leading-relaxed">{item.settledNote || "该审批已自动处理"}</div>
        <button
          type="button"
          className="self-start mt-0.5 px-2.5 py-1 rounded-lg bg-panel hover:bg-panel3 border border-edge text-ink text-[11px] font-medium transition-colors"
          onClick={() => void acknowledgeSettled(item.eventId)}
        >
          我知道了
        </button>
      </DockCard>
    );
  }

  return (
    <DockCard
      tone="amber"
      icon={<ShieldAlert size={13} />}
      title={`需要确认：${riskLabel}`}
      extra={
        <>
          <SourceBadge item={item} />
          {item.riskSource === "jev" && (
            <span className="text-[10px] px-1.5 py-0.5 rounded bg-purple-500/20 text-purple-300 border border-purple-500/30 inline-flex items-center gap-1">
              <Zap size={9} className="fill-purple-400 text-purple-400" />
              Jev 风控
            </span>
          )}
        </>
      }
    >
      {item.jevReason && (
        <div className="text-[11px] text-purple-200/90 bg-purple-950/40 border border-purple-500/30 rounded px-2 py-1 leading-relaxed">
          {item.jevReason}
        </div>
      )}
      <pre className="text-[11px] font-mono whitespace-pre-wrap break-all bg-panel border border-edge/60 rounded p-2 max-h-32 overflow-y-auto text-ink select-text">
        {item.preview}
      </pre>
      {item.forceOnce && (
        <div className="text-[10px] text-amber-500/80">高危操作，仅允许逐次确认，不可记忆放行。</div>
      )}
      <div className="flex items-center gap-1.5 flex-wrap">
        <button
          type="button"
          disabled={busy}
          className="px-2.5 py-1 rounded-lg bg-green-600/90 hover:bg-green-500 text-white text-[11px] font-medium transition-colors disabled:opacity-50"
          onClick={() => void respond("allow_once")}
        >
          允许一次
        </button>
        {!item.forceOnce && (
          <button
            type="button"
            disabled={busy}
            className="px-2.5 py-1 rounded-lg bg-panel3 hover:bg-edge text-ink text-[11px] transition-colors disabled:opacity-50"
            title="记住该规则：仅对当前对话生效"
            onClick={() => void respond("allow_session")}
          >
            本会话允许
          </button>
        )}
        <button
          type="button"
          disabled={busy}
          className="px-2.5 py-1 rounded-lg bg-panel3 hover:bg-edge text-red-400 text-[11px] transition-colors disabled:opacity-50"
          onClick={() => setDenyOpen((v) => !v)}
        >
          {denyOpen ? "收起" : "拒绝"}
        </button>
      </div>
      {denyOpen && (
        <div className="flex gap-1.5">
          <input
            className="flex-1 min-w-0 bg-panel border border-edge rounded px-2 py-1 text-[11px] outline-none focus:border-accent"
            placeholder="拒绝原因（可选）"
            value={reason}
            onChange={(e) => setReason(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void respond("deny", reason || undefined);
            }}
          />
          <button
            type="button"
            disabled={busy}
            className="px-2.5 py-1 rounded-lg bg-red-600/80 hover:bg-red-500 text-white text-[11px] transition-colors disabled:opacity-50"
            onClick={() => void respond("deny", reason || undefined)}
          >
            确认拒绝
          </button>
        </div>
      )}
    </DockCard>
  );
}

/** 步数扩展条目（带服务端权威倒计时 + 默认 50 步） */
function StepExtensionItem({ item }: { item: SidebarPendingItem & { type: "approval" } }) {
  const approvalDone = useStore((s) => s.approvalDone);
  const acknowledgeSettled = useStore((s) => s.acknowledgeSettled);
  const pushToast = useStore((s) => s.pushToast);
  const [extraSteps, setExtraSteps] = useState<number>(50);
  const [busy, setBusy] = useState(false);

  const settled = item.settled === true;
  const deadline = item.deadlineMs ?? 0;
  const remain = useDeadlineCountdown(deadline, settled);
  const remainSec = Math.ceil(remain / 1000);

  const currentSteps = item.stepData?.currentSteps ?? item.params?.current_steps ?? 0;
  const maxSteps = item.stepData?.maxSteps ?? item.params?.max_steps ?? 0;

  const approve = async (steps: number) => {
    if (steps <= 0) {
      pushToast("追加步数必须大于 0", "warning");
      return;
    }
    setBusy(true);
    approvalDone(item.eventId);
    try {
      await ipc.respondApproval(item.eventId, "allow_step_extension", String(steps));
      pushToast(`已批准追加 ${steps} 步，正在原地热续跑...`, "success");
    } catch (e) {
      pushToast(`审批提交失败: ${e}`, "error");
    } finally {
      setBusy(false);
    }
  };

  const deny = async () => {
    setBusy(true);
    approvalDone(item.eventId);
    try {
      await ipc.respondApproval(item.eventId, "deny", "用户拒绝追加步数");
      pushToast("已拒绝追加步数，任务以当前进度结案", "info");
    } catch (e) {
      pushToast(`操作失败: ${e}`, "error");
    } finally {
      setBusy(false);
    }
  };

  if (settled) {
    return (
      <DockCard
        tone="settled"
        icon={<Check size={13} />}
        title="步数上限：已自动追加并续跑"
        extra={<SourceBadge item={item} />}
      >
        <div className="text-[11px] text-inkdim leading-relaxed">
          {item.settledNote || "30 秒无操作，已自动追加 50 步并继续运行"}
        </div>
        <button
          type="button"
          className="self-start mt-0.5 px-2.5 py-1 rounded-lg bg-panel hover:bg-panel3 border border-edge text-ink text-[11px] font-medium transition-colors"
          onClick={() => void acknowledgeSettled(item.eventId)}
        >
          我知道了
        </button>
      </DockCard>
    );
  }

  return (
    <DockCard
      tone="amber"
      icon={<Clock size={13} />}
      title="步数上限审核申请"
      extra={
        <>
          <span className="text-[11px] font-mono text-amber-300">
            {currentSteps} / {maxSteps} 步
          </span>
          <SourceBadge item={item} />
        </>
      }
    >
      <div className="text-[11px] text-inkdim">
        {deadline > 0 ? (
          <span className="text-amber-300/90 font-mono">{remainSec}s 后自动追加 50 步并继续运行</span>
        ) : (
          <span className="text-red-300/90">需人工确认（本会话自动额度已用尽）</span>
        )}
      </div>
      <div className="flex items-center gap-1.5 flex-wrap">
        <div className="flex items-center gap-1 bg-panel rounded px-1.5 py-0.5 border border-edge">
          <span className="text-[11px] text-inkdim">追加</span>
          <input
            type="number"
            min={1}
            max={500}
            value={extraSteps}
            onChange={(e) => setExtraSteps(Math.max(1, parseInt(e.target.value) || 1))}
            className="w-12 px-1 py-0.5 text-[11px] font-mono text-center bg-input border border-edge/60 rounded outline-none focus:border-accent text-ink"
          />
          <span className="text-[11px] text-inkdim">步</span>
        </div>
        <button
          type="button"
          disabled={busy}
          className="px-2.5 py-1 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-[11px] font-medium transition-colors disabled:opacity-50"
          onClick={() => void approve(extraSteps)}
        >
          追加并续跑 (+{extraSteps})
        </button>
        <button
          type="button"
          disabled={busy}
          className="px-2.5 py-1 rounded-lg bg-panel3 hover:bg-edge text-red-400 text-[11px] transition-colors disabled:opacity-50"
          onClick={() => void deny()}
        >
          拒绝并结案
        </button>
      </div>
    </DockCard>
  );
}

/** 压缩确认条目 */
function CompactionItem({ item }: { item: SidebarPendingItem & { type: "compaction" } }) {
  const compactionDone = useStore((s) => s.compactionDone);
  const acknowledgeSettled = useStore((s) => s.acknowledgeSettled);
  const pushToast = useStore((s) => s.pushToast);
  const [busy, setBusy] = useState(false);
  const [modalOpen, setModalOpen] = useState(false);

  const settled = item.settled === true;
  const deadline = item.deadlineMs ?? 0;
  const remain = useDeadlineCountdown(deadline, settled);
  const remainSec = Math.ceil(remain / 1000);

  const confirm = async () => {
    setBusy(true);
    try {
      await ipc.respondCompaction(item.eventId, true, item.summary ?? "");
      compactionDone(item.eventId);
      pushToast("已确认并应用上下文压缩，Agent 继续执行下一步");
    } catch (e) {
      pushToast(`确认压缩失败: ${e}`, "error");
    } finally {
      setBusy(false);
    }
  };

  const skip = async () => {
    setBusy(true);
    try {
      await ipc.respondCompaction(item.eventId, false, "");
      compactionDone(item.eventId);
      pushToast("已跳过本次上下文压缩");
    } catch (e) {
      pushToast(`跳过压缩失败: ${e}`, "error");
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <DockCard
        tone={settled ? "settled" : "accent"}
        icon={settled ? <Check size={13} /> : <Sparkles size={13} />}
        title={settled ? "上下文已自动压缩" : "上下文自动压缩确认"}
        extra={<SourceBadge item={item as unknown as ApprovalReq} />}
      >
        <div className="text-[11px] text-inkdim font-mono">
          第 {item.startSeq ?? 0} ~ {item.endSeq ?? 0} 条 · 共 {item.messageCount ?? 0} 条消息 · 约{" "}
          {(item.tokensBefore ?? 0).toLocaleString()} tokens
        </div>
        <div className="text-[11px] text-inkdim">
          {settled ? (
            <span className="text-emerald-400/90">30 秒无操作已自动应用，通知保持展示供查看</span>
          ) : deadline > 0 ? (
            <span className="text-accent font-mono">{remainSec}s 后自动应用并继续</span>
          ) : (
            <span className="text-amber-300/90">已转手动模式（倒计时已暂停）</span>
          )}
        </div>
        <div className="flex items-center gap-1.5 flex-wrap">
          {settled ? (
            <button
              type="button"
              className="px-2.5 py-1 rounded-lg bg-panel hover:bg-panel3 border border-edge text-ink text-[11px] font-medium transition-colors"
              onClick={() => void acknowledgeSettled(item.eventId)}
            >
              我知道了
            </button>
          ) : (
            <>
              <button
                type="button"
                className="px-2.5 py-1 rounded-lg bg-panel3 hover:bg-edge text-ink text-[11px] transition-colors"
                title="打开详情并暂停倒计时（转手动模式）"
                onClick={() => setModalOpen(true)}
              >
                查看内容
              </button>
              <button
                type="button"
                disabled={busy}
                className="px-2.5 py-1 rounded-lg bg-accent hover:bg-blue-500 text-white text-[11px] font-medium transition-colors disabled:opacity-50"
                onClick={() => void confirm()}
              >
                确认并应用
              </button>
              <button
                type="button"
                disabled={busy}
                className="px-2.5 py-1 rounded-lg bg-panel3 hover:bg-edge text-inkdim text-[11px] transition-colors disabled:opacity-50"
                onClick={() => void skip()}
              >
                跳过
              </button>
            </>
          )}
        </div>
      </DockCard>
      {modalOpen && (
        <CompactionDetailModal
          pending={item as unknown as CompactionReq}
          onClose={() => setModalOpen(false)}
        />
      )}
    </>
  );
}

/**
 * 统一审批侧栏（权威汇总坞）
 *
 * 可见性铁律（规范 2.2）：`item.ownerSessionId === 当前会话 id`，绝不串到其他对话。
 * 数据源优先使用服务端 `list_sidebar_pending` 缓存（内存 map 遍历，天然不产生幽灵条目），
 * 缓存为空时回退到事件驱动的 approvals / pendingCompactions 派生，保证首帧即可见。
 */
export function ApprovalDock({ ownerSessionId }: { ownerSessionId: string }) {
  const sidebarPending = useStore((s) => s.sidebarPending[ownerSessionId]);
  const approvals = useStore((s) => s.approvals);
  const pendingCompactions = useStore((s) => s.pendingCompactions);
  const loadSidebarPending = useStore((s) => s.loadSidebarPending);

  // 收起/展开态：与右侧任务看板一致的点击式抽屉交互（非 hover 悬停）
  const [collapsed, setCollapsed] = useState(false);

  // 挂载/切换归属会话时主动对齐一次权威列表
  useEffect(() => {
    if (ownerSessionId) void loadSidebarPending(ownerSessionId);
  }, [ownerSessionId, loadSidebarPending]);

  const items = useMemo<SidebarPendingItem[]>(() => {
    // 以服务端权威列表为基线，叠加尚未被权威列表覆盖的实时事件条目（事件先到也能立刻可见），
    // 同一 eventId 以服务端条目为准（更准确反映 settled 状态）。
    const authoritative: SidebarPendingItem[] = sidebarPending ?? [];
    const seen = new Set(authoritative.map((it) => it.eventId));
    const extra: SidebarPendingItem[] = [];
    for (const a of Object.values(approvals)) {
      // 归属判定：优先 ownerSessionId；旧载荷无该字段时退回 sessionId 精确匹配
      const owner = a.ownerSessionId ?? a.sessionId;
      if (owner !== ownerSessionId || seen.has(a.eventId)) continue;
      extra.push({ ...a, type: "approval", settled: a.settled ?? false, settledNote: a.settledNote ?? null });
    }
    for (const c of Object.values(pendingCompactions)) {
      const owner = c.ownerSessionId ?? c.sessionId;
      if (owner !== ownerSessionId || seen.has(c.eventId)) continue;
      extra.push({ ...c, type: "compaction", settled: c.settled ?? c.timedOut ?? false });
    }
    return [...extra, ...authoritative];
  }, [sidebarPending, approvals, pendingCompactions, ownerSessionId]);

  // 按来源会话分组：主会话自身的审批（sessionId === ownerSessionId）归入一组，
  // 每个子任务/协作者各成一组，确保不同对话的审批视觉上可区分。
  // ⚠️ 必须放在任何条件 return 之前 —— 否则条目数量变化时会触发
  //    "Rendered more hooks than during the previous render"。
  const groups = useMemo(() => {
    const map = new Map<string, { title: string; role?: string | null; items: SidebarPendingItem[] }>();
    for (const it of items) {
      const isSelf = it.sessionId === it.ownerSessionId;
      const key = isSelf ? "__self__" : it.sessionId;
      const title = isSelf ? "当前对话" : it.ownerSessionTitle || "子任务";
      if (!map.has(key)) map.set(key, { title, role: isSelf ? null : it.ownerSessionRole, items: [] });
      map.get(key)!.items.push(it);
    }
    return Array.from(map.entries()).map(([key, v]) => ({ key, ...v }));
  }, [items]);

  if (items.length === 0) return null;

  const pendingCount = items.filter((it) => !it.settled).length;
  const settledCount = items.length - pendingCount;

  // 收起态：贴左边缘的横向小条，点击展开（与右侧任务看板交互一致）
  if (collapsed) {
    return (
      <div className="absolute top-3 left-0 z-20 select-none">
        <button
          className="group flex items-center gap-1.5 pl-2 pr-2.5 py-1.5 rounded-r-xl bg-panel2/90 hover:bg-panel2 backdrop-blur-md border-y border-r border-edge hover:border-accent/50 shadow-lg text-[11px] text-inkdim hover:text-ink transition-all cursor-pointer"
          onClick={() => setCollapsed(false)}
          title="展开待处理审批"
        >
          <ShieldCheck size={13} className="shrink-0 text-accent/80 group-hover:text-accent" />
          <span className="whitespace-nowrap">
            {pendingCount > 0 ? `${pendingCount} 条待审批` : `${items.length} 条待确认`}
          </span>
          {settledCount > 0 && pendingCount > 0 && (
            <span className="text-[10px] text-inkdim/80 whitespace-nowrap">· {settledCount} 已自动</span>
          )}
          <ChevronRight
            size={13}
            className="text-inkdim group-hover:text-accent transition-transform duration-150 group-hover:translate-x-0.5 shrink-0"
          />
        </button>
      </div>
    );
  }

  // 展开态：左侧浮动列表（点击收起按钮或小条返回收起态）
  return (
    <>
      <div className="absolute top-3 left-0 z-20 w-[330px] max-w-[calc(100%-1rem)] rounded-r-2xl bg-panel2/95 backdrop-blur-md border-y border-r border-edge shadow-2xl overflow-hidden select-none animate-in fade-in slide-in-from-left-2 duration-200">
        {/* 总控栏 */}
        <div className="flex items-center gap-1.5 px-3 py-2 border-b border-edge bg-panel/60">
          <ShieldCheck size={14} className="text-accent shrink-0" />
          <span className="text-[12.5px] font-medium text-ink">待处理审批</span>
          {pendingCount > 0 && (
            <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-amber-500/20 text-amber-300 border border-amber-500/30 font-mono">
              {pendingCount}
            </span>
          )}
          {settledCount > 0 && (
            <span className="text-[10px] text-inkdim">含 {settledCount} 条已自动</span>
          )}
          <button
            type="button"
            className="ml-auto p-0.5 rounded text-inkdim hover:text-ink hover:bg-panel3 transition-colors"
            title="刷新待处理列表"
            onClick={() => void loadSidebarPending(ownerSessionId)}
          >
            <RefreshCw size={11} />
          </button>
          <button
            type="button"
            className="p-0.5 rounded text-inkdim hover:text-ink hover:bg-panel3 transition-colors"
            title="收起审批面板"
            onClick={() => setCollapsed(true)}
          >
            <ChevronLeft size={13} />
          </button>
        </div>
        {/* 按来源会话分组的条目列表 */}
        <div className="p-2 flex flex-col gap-2.5 max-h-[62vh] overflow-y-auto">
          {groups.map((g) => (
            <div key={g.key} className="flex flex-col gap-1.5">
              {/* 来源会话分组头：仅在存在多个来源时展示，避免单组冗余 */}
              {groups.length > 1 && (
                <div className="flex items-center gap-1.5 px-1 pt-0.5">
                  <span className="text-[10.5px] font-medium text-accent/90 truncate max-w-[180px]" title={g.title}>
                    {g.title}
                  </span>
                  {roleLabel(g.role) && (
                    <span className="text-[10px] px-1.5 py-0.5 rounded bg-panel3/80 text-inkdim border border-edge shrink-0">
                      {roleLabel(g.role)}
                    </span>
                  )}
                  <span className="text-[10px] text-inkdim/70 font-mono">{g.items.length}</span>
                </div>
              )}
              {g.items.map((it) =>
                it.type === "approval" ? (
                  isStepExtension(it) ? (
                    <StepExtensionItem key={it.eventId} item={it} />
                  ) : (
                    <ToolApprovalItem key={it.eventId} item={it} />
                  )
                ) : (
                  <CompactionItem key={it.eventId} item={it} />
                ),
              )}
            </div>
          ))}
        </div>
      </div>
    </>
  );
}
