import { useEffect, useRef, useMemo, useState } from "react";
import { ipc } from "../ipc";
import { currentMessages, currentSession, useStore } from "../store";
import { DRAFT_ID, computeTurnMetrics, type ApprovalReq, type Message, type SessionCompaction } from "../types";
import { FloatingTaskPanel } from "./FloatingTaskPanel";
import { GrowthCard } from "./GrowthCard";
import { MessageItem } from "./MessageItem";
import { ExecutionProcessBlock, groupTimelineItems } from "./ExecutionProcessBlock";
import { ToolRetryBanner } from "./ToolRetryBanner";
import { CompactedHistoryCard } from "./CompactionBanner";
import { TruncationNoticeList } from "./TruncationNoticeCard";
import { StepApprovalCard } from "./StepApprovalCard";
import { ApprovalDock } from "./ApprovalDock";
import { Bot, Plus, Sprout, ShieldCheck, AlertTriangle, Loader2, Play, RotateCcw, Zap, ChevronDown } from "./Icons";
import { RunningClock } from "./RunningClock";

const EMPTY_PROPOSALS: any[] = [];
const EMPTY_COMPACTIONS: any[] = [];

export function ChatView() {
  const currentId = useStore((s) => s.currentId);
  const msgs = useStore((s) => currentMessages(s));
  const session = useStore((s) => currentSession(s));
  const running = useStore((s) => (s.currentId ? s.runStatus[s.currentId] === "running" : false));
  const readOnly = useStore((s) => s.readOnly);
  const hasMore = useStore((s) => (s.currentId ? s.hasMore[s.currentId] ?? false : false));
  const loadEarlier = useStore((s) => s.loadEarlier);
  const newDraft = useStore((s) => s.newDraft);
  const setShowSettings = useStore((s) => s.setShowSettings);
  const hasConfiguredModels = useStore((s) => s.settings.providers.some((p) => (p.models ?? []).length > 0));
  const defaultMaxSteps = useStore((s) => s.settings.maxSteps ?? 30);
  const pushToast = useStore((s) => s.pushToast);
  const projects = useStore((s) => s.projects);
  const draft = useStore((s) => s.draft);
  const proposals = useStore((s) => (s.currentId ? s.activeProposals[s.currentId] : undefined)) ?? EMPTY_PROPOSALS;
  const currentGrowthStatus = useStore((s) => (s.currentId ? s.growthStatus[s.currentId] : null));
  const currentSopStatus = useStore((s) => (s.currentId ? s.sopStatus[s.currentId] : null));
  const compactions = useStore((s) => (s.currentId ? s.sessionCompactions[s.currentId] : undefined)) ?? EMPTY_COMPACTIONS;
  const activeTasks = useStore((s) => s.activeTasks);
  const lastRunOutcome = useStore((s) => (s.currentId ? s.lastRunOutcome[s.currentId] : undefined));
  const retryTurn = useStore((s) => s.retryTurn);
  const continueTurn = useStore((s) => s.continueTurn);
  const currentIntentAlignment = useStore((s) => (s.currentId ? s.intentAlignments[s.currentId] : undefined));
  const approvals = useStore((s) => s.approvals);

  // 步数上限审核卡片列表：按归属会话过滤（子任务触发的审批也要在父会话视图可见），
  // 且必须全量渲染 —— 多个子任务同时等步数扩展时不能只显示第一条
  const stepApprovalReqs = useMemo(() => {
    if (!currentId) return [] as ApprovalReq[];
    return Object.values(approvals).filter(
      (a) =>
        // 归属判定以 ownerSessionId 为准（关键修复：子任务触发的审批也要在父会话可见）；
        // 旧载荷可能没有该字段，回退到 sessionId 精确匹配保证向下兼容
        (a.ownerSessionId ?? a.sessionId) === currentId &&
        (a.kind === "step_extension" || a.risk === "step_extension" || a.toolName === "step_extension")
    );
  }, [currentId, approvals]);
  const hasStepApproval = stepApprovalReqs.length > 0;
  const intentAlignments = useStore((s) => s.intentAlignments);
  // 临时空间对话：合并点（含）之前的消息永久不可编辑重发
  const mergedBoundary = session?.mergedSeq ?? null;

  const boxRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  // ⚠️ 所有 hooks 必须在任何条件 return 之前调用
  const turnMetricsMap = useMemo(() => computeTurnMetrics(msgs, running), [msgs, running]);

  /* ==========================================================================
   * 对话区常驻运行计时器（2026-12-25 二次修正 / 2026-12-25 性能修复）
   *
   * 用户诉求：计时器要「常驻在对话过程中」，而不是挂在输入框底栏。
   * 因此这里挂在 ChatView 的相对定位容器上，用 absolute 悬停 —— 滚动消息列表时
   * 它不随之滚出视口，也不随执行过程卡片折叠而消失。
   *
   * 位置：顶部居中，避开左侧审批坞（left-0）与右侧任务看板（right-0）的既有占位。
   * 计时基准与输入框同一口径：
   *   anchor = max(最后一条 user 消息时间, 前端观测到的 running 起点)
   * 只有在「同一会话内 静止→运行」跃迁时才写本地时钟，避免切会话/重载把时长重置归零。
   *
   * ⚠️ 性能铁律：本组件**只计算 anchor**（低频：仅在 msgs / run 跃迁时变化），
   * 绝不在此处调用 useElapsedMs —— tick 的 now state 一旦落在 ChatView 上，
   * 每 500ms 就会重渲染整棵对话树（无虚拟化 + 未 memo 的子组件），
   * 主线程饱和后连 message:final / queue:update 回调都被推迟，
   * 表现为「运行中发消息十几秒才上屏」。实时 tick 由 <RunningClock /> 叶组件承担。
   * ======================================================================== */
  const runPrevRef = useRef<{ id: string | null; running: boolean } | null>(null);
  const [runStartAt, setRunStartAt] = useState<number | null>(null);
  useEffect(() => {
    const prev = runPrevRef.current;
    runPrevRef.current = { id: currentId, running };
    if (!running) {
      setRunStartAt(null);
      return;
    }
    if (prev && prev.id === currentId && !prev.running) {
      setRunStartAt(Date.now());
    } else {
      setRunStartAt(null);
    }
  }, [running, currentId]);

  const lastUserTsForTimer = useMemo(() => {
    for (let i = msgs.length - 1; i >= 0; i--) {
      if (msgs[i].role === "user") {
        const t = new Date(msgs[i].createdAt).getTime();
        return isNaN(t) ? null : t;
      }
    }
    return null;
  }, [msgs]);

  const runElapsedAnchor =
    lastUserTsForTimer != null && runStartAt != null
      ? Math.max(lastUserTsForTimer, runStartAt)
      : lastUserTsForTimer ?? runStartAt;

  const lastMsg = msgs[msgs.length - 1];
  const isInterruptedOrFailed = useMemo(() => {
    if (running || !currentId || msgs.length === 0 || hasStepApproval) return false;
    // 0. 长任务防护：如果当前会话关联的长任务已完成 (completed) 或主动取消 (cancelled)，或在推进/暂停中，绝不展示异常恢复条
    const activeTask = activeTasks[currentId];
    if (activeTask) {
      if (activeTask.status === "completed" || activeTask.status === "cancelled") {
        return false;
      }
      if (activeTask.status !== "failed" && activeTask.status !== "interrupted") {
        return false;
      }
    }
    // 若末尾消息明确为长任务达成提示，兜底绝不展示异常恢复条
    if (lastMsg?.content?.includes("长任务全部子任务已顺利达成")) {
      return false;
    }
    // 1. 核心依据：以持久化或实时事件广播的真实执行终态为准
    if (
      lastRunOutcome === "cancelled" ||
      lastRunOutcome === "interrupted" ||
      lastRunOutcome === "failed" ||
      lastRunOutcome === "error"
    ) {
      return true;
    }
    // 2. 正常交付完成（done / completed）时，绝不展示异常恢复条
    if (lastRunOutcome === "done" || lastRunOutcome === "completed") {
      return false;
    }
    // 3. 兜底边缘异常
    if (lastMsg) {
      // 用户发了消息，但由于底层崩溃或未响应连 assistant 消息都没产生
      if (lastMsg.role === "user") return true;
      // 系统级致命报错（后端 emit_error 创建 role === 'system' 且内容以 ⚠️ 开头）
      if (lastMsg.role === "system") {
        const content = lastMsg.content || "";
        if (
          content.startsWith("⚠️") ||
          content.includes("流读取失败") ||
          content.includes("Agent 运行出错") ||
          content.includes("error decoding response body")
        ) {
          return true;
        }
      }
      // 步骤中的工具调用卡死或失败未决
      if (lastMsg.role === "assistant") {
        if (lastMsg.toolEvents?.some((e) => e.status === "failed" || e.status === "interrupted" || e.status === "running")) {
          return true;
        }
      }
    }
    return false;
  }, [running, currentId, msgs.length, lastRunOutcome, lastMsg, activeTasks]);

  const isMaxStepsStopped = useMemo(() => {
    if (!lastMsg) return false;
    const content = lastMsg.content || "";
    return (
      (lastMsg.role === "system" || lastMsg.role === "assistant") &&
      (content.includes("已达到最大步数") || content.includes("最大轮次预算上限"))
    );
  }, [lastMsg]);

  // 构建包含消息和历史压缩卡片的时间线序列（历史消息保持完整展示，压缩卡片内联在对应阶段）
  const timelineItems = useMemo(() => {
    const visibleMsgs = msgs.filter((m) => m.role !== "tool");
    if (compactions.length === 0) {
      return visibleMsgs.map((m) => ({ type: "message" as const, msg: m }));
    }

    const sortedCompactions = [...compactions].sort((a, b) => a.endSeq - b.endSeq);
    const items: (
      | { type: "message"; msg: Message }
      | { type: "compaction"; compaction: SessionCompaction }
    )[] = [];

    let compIdx = 0;

    // 若有更早的压缩记录（其 endSeq 小于当前已加载的最早一条消息的 seq），先置于顶部展示
    const firstMsgSeq = visibleMsgs[0]?.seq;
    if (firstMsgSeq != null) {
      while (compIdx < sortedCompactions.length && sortedCompactions[compIdx].endSeq < firstMsgSeq) {
        items.push({ type: "compaction", compaction: sortedCompactions[compIdx] });
        compIdx++;
      }
    }

    for (let i = 0; i < visibleMsgs.length; i++) {
      const m = visibleMsgs[i];
      items.push({ type: "message", msg: m });

      const nextMsgSeq = visibleMsgs[i + 1]?.seq ?? Infinity;
      while (
        compIdx < sortedCompactions.length &&
        sortedCompactions[compIdx].endSeq >= m.seq &&
        sortedCompactions[compIdx].endSeq < nextMsgSeq
      ) {
        items.push({ type: "compaction", compaction: sortedCompactions[compIdx] });
        compIdx++;
      }
    }

    // 兜底：处理剩余的压缩卡片
    while (compIdx < sortedCompactions.length) {
      items.push({ type: "compaction", compaction: sortedCompactions[compIdx] });
      compIdx++;
    }

    return items;
  }, [msgs, compactions]);

  // 按轮次将连续多步 assistant 工具执行过程聚合成折叠抽屉卡片，突出最终交付答复
  const groupedItems = useMemo(() => {
    return groupTimelineItems(
      timelineItems,
      turnMetricsMap,
      running,
      intentAlignments,
      currentIntentAlignment,
      currentId
    );
  }, [timelineItems, turnMetricsMap, running, intentAlignments, currentIntentAlignment, currentId]);

  const [showScrollBottom, setShowScrollBottom] = useState(false);

  useEffect(() => {
    const el = boxRef.current;
    if (el && stick.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [msgs, running]);

  const onScroll = () => {
    const el = boxRef.current;
    if (!el) return;
    const isAtBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 120;
    stick.current = isAtBottom;
    setShowScrollBottom(!isAtBottom);
  };

  // 轮次完结态切换：当一轮执行完结并产生最终答复时，平滑滚动触底，确保结论完整可见
  const wasRunningRef = useRef(running);
  useEffect(() => {
    if (wasRunningRef.current && !running) {
      const el = boxRef.current;
      if (el) {
        el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
        stick.current = true;
        setShowScrollBottom(false);
      }
    }
    wasRunningRef.current = running;
  }, [running]);

  const lastUserMsgId = useMemo(() => {
    return [...msgs].reverse().find((m) => m.role === "user" && !m.queued)?.id;
  }, [msgs]);

  // 新发起用户提问时强制锚定贴底
  const prevLastUserRef = useRef(lastUserMsgId);
  useEffect(() => {
    if (lastUserMsgId && lastUserMsgId !== prevLastUserRef.current) {
      stick.current = true;
      setShowScrollBottom(false);
      const el = boxRef.current;
      if (el) el.scrollTop = el.scrollHeight;
    }
    prevLastUserRef.current = lastUserMsgId;
  }, [lastUserMsgId]);

  // 当切换到一个已有消息历史但本地尚未拉取完毕的会话时，展示轻量 loading，消除空会话卡片闪烁
  const messagesLoaded = useStore((s) => s.messagesLoaded);
  const isInitialLoading = Boolean(
    currentId &&
    currentId !== DRAFT_ID &&
    !messagesLoaded[currentId] &&
    session?.lastMessageAt
  );
  if (isInitialLoading) {
    return (
      <div className="flex-1 flex items-center justify-center select-none text-inkdim text-[13px] gap-2 animate-in fade-in duration-100">
        <Loader2 size={16} className="animate-spin text-accent" />
        <span>加载对话记录…</span>
      </div>
    );
  }

  if (!currentId || msgs.length === 0) {
    const noProvider = !hasConfiguredModels;
    const noWorkspace = currentId === DRAFT_ID ? !draft?.workspacePath : !session?.workspacePath;
    const isTempDraft = currentId === DRAFT_ID ? !!draft?.temp : !!session?.isTemp;
    const project = currentId === DRAFT_ID
      ? (draft?.projectId ? projects.find((p) => p.id === draft.projectId) : null)
      : (session?.projectId ? projects.find((p) => p.id === session.projectId) : null);
    return (
      <div className="flex-1 flex items-center justify-center overflow-y-auto select-none">
        <div className="max-w-[480px] px-6 text-center animate-in fade-in zoom-in-95 duration-200">
          <div className="w-14 h-14 rounded-2xl bg-panel2 border border-edge flex items-center justify-center mx-auto mb-4 shadow-lg text-accent">
            <Bot size={28} strokeWidth={1.8} />
          </div>
          <div className="text-lg font-semibold mb-2 text-ink">{session?.title ?? (project ? project.name : "harness_mini")}</div>
          {noProvider ? (
            <div className="text-inkdim text-[13px] leading-relaxed">
              尚未配置模型。请先点击左下角 <b className="text-ink">设置</b>，添加一个 OpenAI 兼容厂商（Base URL / API Key / 模型名）。
              <div className="mt-3">
                <button className="px-3.5 py-1.5 rounded-lg bg-accent hover:bg-blue-500 text-white text-[13px] transition-colors shadow-sm" onClick={() => setShowSettings(true)}>
                  打开设置
                </button>
              </div>
            </div>
          ) : noWorkspace ? (
            <div className="text-inkdim text-[13px] leading-relaxed">
              未选择工作区，可直接开始<b className="text-ink">纯对话</b>；如需读写文件、执行命令，请先在顶栏选择已有项目或工作区目录（保存对话时自动归入对应项目）。
              <div className="mt-2 text-[12px] opacity-80">例如：「用通俗的话解释一下 Rust 的所有权机制」</div>
            </div>
          ) : isTempDraft ? (
            <div className="text-inkdim text-[13px] leading-relaxed">
              当前为「{project?.name ?? "项目"}」的<b className="text-ink">临时空间对话</b>。
              发送第一条消息后创建临时空间，并把主项目与关联项目拷贝进去（原目录不受影响，可随时合并或清空）。
              <div className="mt-2 text-[12px] opacity-80">Agent 可以读写临时副本中的文件、执行命令（需确认）、搜索代码。</div>
            </div>
          ) : session ? (
            <div className="text-inkdim text-[13px] leading-relaxed">
              <div className="font-semibold text-ink text-[14px] mb-1.5 flex items-center justify-center gap-1.5">
                <Zap size={15} className="text-amber-400 shrink-0" />
                <span>主进程与统筹协调者已就绪</span>
              </div>
              <div>当前会话作为主架构师与统筹核心，您可以在此输入指令让主进程统领全局，也可以在上方协作者栏与专属专家协同工作。</div>
            </div>
          ) : (
            <div className="text-inkdim text-[13px] leading-relaxed">
              {project
                ? "当前为项目下的临时对话，发送第一条消息后自动保存到该项目。"
                : "当前为临时对话，发送第一条消息后才会保存。"}
              <div className="mt-2 text-[12px] opacity-80">Agent 可以读写文件、执行命令（需确认）、搜索代码。</div>
            </div>
          )}
          {!currentId && (
            <div className="mt-4">
              <button className="inline-flex items-center gap-1.5 px-3.5 py-1.5 rounded-lg bg-accent/15 text-accent hover:bg-accent/25 text-[13px] transition-colors font-medium" onClick={() => newDraft(null)}>
                <Plus size={15} strokeWidth={2} />
                <span>新建会话</span>
              </button>
            </div>
          )}
        </div>
      </div>
    );
  }

  const isTempConv = !!session?.isTemp || (currentId === DRAFT_ID && !!draft?.temp);

  return (
    <div className="flex-1 min-h-0 relative z-0 flex flex-col">
      <FloatingTaskPanel />
      <ToolRetryBanner />
      {/* 统一审批坞：左侧浮窗（与右侧任务看板镜像对称），点击小条展开为浮动列表 */}
      {currentId && currentId !== DRAFT_ID && <ApprovalDock ownerSessionId={currentId} />}
      <TruncationNoticeList />
      <div className="flex-1 overflow-y-auto" ref={boxRef} onScroll={onScroll}>
        <div className={`max-w-[820px] mx-auto px-4 pt-6 ${isTempConv ? "pb-16" : "pb-6"} flex flex-col gap-5`}>
          {hasMore && (
            <button className="self-center text-[12px] text-inkdim hover:text-ink px-3 py-1 rounded-lg hover:bg-panel2" onClick={() => void loadEarlier(currentId)}>
              加载更早的消息
            </button>
          )}
          {/* 按时间线渲染全部历史对话消息、执行过程聚合抽屉卡片与内联压缩卡片 */}
          {groupedItems.map((item) => {
            if (item.type === "compaction") {
              return <CompactedHistoryCard key={item.compaction.id} compaction={item.compaction} />;
            }
            if (item.type === "process") {
              return (
                <ExecutionProcessBlock
                  key={item.id}
                  steps={item.steps}
                  isRunning={Boolean(item.isRunning ?? (running && item.turnMetrics?.isCurrentRunningTurn))}
                  sessionWorkspace={session?.workspacePath}
                  streamingMsgId={running ? msgs[msgs.length - 1]?.id : undefined}
                  turnMetrics={item.turnMetrics}
                  readOnly={readOnly}
                  turnMetricsMap={turnMetricsMap}
                  intentAlignment={item.intentAlignment}
                />
              );
            }
            const m = item.msg;
            return (
              <MessageItem
                key={m.id}
                msg={m}
                isLastUser={m.id === lastUserMsgId}
                streaming={Boolean(running && m.role === "assistant" && (m.id === msgs[msgs.length - 1]?.id || m.id.startsWith("pending-")))}
                readOnly={readOnly}
                running={running}
                editBlocked={mergedBoundary != null && m.seq <= mergedBoundary}
                turnMetrics={turnMetricsMap.get(m.id)}
              />
            );
          })}
          {/* 当前会话待审阅的成长提案卡片 */}
          {proposals.map((item) => (
            <GrowthCard key={item.id} item={item} />
          ))}
          {/* 经验反思提炼进行中指示 */}
          {currentGrowthStatus?.status === "analyzing" && (
            <div className="rounded-xl border border-emerald-500/30 bg-emerald-500/10 p-3 flex items-center gap-2.5 text-[13px] text-emerald-400 shadow-sm animate-in fade-in duration-200">
              <Sprout size={16} className="shrink-0 animate-pulse text-emerald-400" />
              <span className="font-medium">{currentGrowthStatus.message || "AI 正在反思并提炼经验规则..."}</span>
            </div>
          )}
          {/* 交付前 SOP 自检状态指示 */}
          {currentSopStatus && running && currentSopStatus.status === "checking" && (
            <div className="rounded-xl border border-blue-500/30 bg-blue-500/10 p-3 flex items-center justify-between text-[13px] text-blue-400 shadow-sm">
              <div className="flex items-center gap-2.5">
                <ShieldCheck size={16} className="shrink-0 text-blue-400 animate-pulse" />
                <span className="font-medium">交付前 SOP 自检中: <code className="bg-panel2 px-1.5 py-0.5 rounded text-[12px] font-mono border border-blue-500/20">{currentSopStatus.command}</code></span>
              </div>
              <span className="text-[11px] text-blue-300/80 hidden sm:inline">检测到代码已修改，正在执行编译/测试...</span>
            </div>
          )}
          {currentSopStatus && currentSopStatus.status === "failed" && running && (
            <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 p-3 flex items-center justify-between text-[13px] text-amber-400 shadow-sm">
              <div className="flex items-center gap-2.5">
                <AlertTriangle size={16} className="shrink-0 text-amber-400" />
                <span className="font-medium">交付自检未通过 (<code className="bg-panel2 px-1.5 py-0.5 rounded text-[12px] font-mono border border-amber-500/20">{currentSopStatus.command}</code>)，Agent 正在自动排查并自愈修复...</span>
              </div>
            </div>
          )}
          {currentSopStatus && currentSopStatus.status === "passed" && !running && (
            <div className="rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3 py-2 flex items-center gap-2 text-[12px] text-emerald-400 shadow-sm">
              <ShieldCheck size={15} className="shrink-0 text-emerald-400" />
              <span>交付前 SOP 自检已通过 (<code className="bg-panel2 px-1.5 py-0.5 rounded text-[12px] font-mono text-emerald-300 border border-emerald-500/20">{currentSopStatus.command}</code>)</span>
            </div>
          )}
          {/* 步数耗尽原地挂起时的吸底审核卡片（全量列表，支持多子任务并存） */}
          {!readOnly && stepApprovalReqs.length > 0 && (
            <div className="flex flex-col gap-2">
              {stepApprovalReqs.map((req) => (
                <StepApprovalCard key={req.eventId} request={req} />
              ))}
            </div>
          )}
          {/* 常驻运行计时器：钉在对话末尾，形成「消息流下方一直有计时」的观感。
              这是运行中实时计时的**唯一**出口（消息页脚已不再渲染任何实时计时）。
              样式对齐消息页脚计时：Clock size=12 animate-spin + text-accent font-mono。
              ⚠️ 必须是独立叶组件：tick 的 now state 只存在于 RunningClock 内部，
              这样 500ms 一次的刷新只重渲染这一段文本，绝不触发 ChatView 整树重渲染。 */}
          {running && <RunningClock anchorMs={runElapsedAnchor} active={running} />}
          {/* 中断或异常失败时的恢复操作栏 */}
          {isInterruptedOrFailed && !readOnly && currentId && (
            <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 p-3.5 flex flex-col sm:flex-row items-start sm:items-center justify-between gap-3 text-[13px] shadow-sm animate-in fade-in duration-200">
              <div className="flex items-center gap-2.5">
                <AlertTriangle size={18} className="shrink-0 text-amber-400" />
                <div>
                  <div className="font-medium text-amber-300">
                    {isMaxStepsStopped
                      ? "任务已达到单次运行最大步数上限"
                      : lastRunOutcome === "cancelled"
                      ? "对话执行已手动中止"
                      : "对话执行中断或遇到异常"}
                  </div>
                  <div className="text-[12px] text-amber-200/70 mt-0.5">
                    {isMaxStepsStopped
                      ? "您可以一键为当前对话追加步数并无缝继续执行，或重试本轮。"
                      : "您可以选择重试本轮，或让 Agent 基于当前已有上下文继续向下推进。"}
                  </div>
                </div>
              </div>
              <div className="flex items-center gap-2 shrink-0 self-end sm:self-auto flex-wrap">
                {isMaxStepsStopped && (
                  <button
                    onClick={async () => {
                      const cur = session?.maxSteps ?? defaultMaxSteps;
                      const next = cur + 20;
                      try {
                        await ipc.setSessionMaxSteps(currentId, next);
                        pushToast(`已为本会话追加 20 步（当前上限：${next} 步）`, "success");
                        void continueTurn(currentId);
                      } catch (err: any) {
                        pushToast(String(err));
                      }
                    }}
                    className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-emerald-600/30 hover:bg-emerald-600/40 text-emerald-200 border border-emerald-500/40 text-[12px] font-medium transition-colors shadow-sm"
                    title="为当前会话步数上限增加 20 步并继续推进任务"
                  >
                    <Plus size={13} />
                    <span>追加 20 步并继续</span>
                  </button>
                )}
                <button
                  onClick={() => void retryTurn(currentId)}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-amber-500/20 hover:bg-amber-500/30 text-amber-200 border border-amber-500/30 text-[12px] font-medium transition-colors shadow-sm"
                  title="清除最后一步未完成的内容，重新发起请求"
                >
                  <RotateCcw size={13} />
                  <span>重试本轮</span>
                </button>
                <button
                  onClick={() => void continueTurn(currentId)}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-accent hover:bg-accent/80 text-white text-[12px] font-medium transition-colors shadow-sm"
                  title="基于当前已产生的结果继续推进任务"
                >
                  <Play size={13} />
                  <span>继续执行</span>
                </button>
              </div>
            </div>
          )}


        </div>
      </div>
      {showScrollBottom && (
        <button
          type="button"
          onClick={() => {
            const el = boxRef.current;
            if (el) {
              el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
              stick.current = true;
              setShowScrollBottom(false);
            }
          }}
          className="absolute bottom-6 right-8 z-30 flex items-center gap-1.5 px-3 py-1.5 rounded-full bg-panel2/95 hover:bg-panel border border-edge hover:border-accent/50 shadow-xl text-[12px] font-medium text-inkdim hover:text-ink backdrop-blur-md transition-all cursor-pointer select-none animate-in fade-in slide-in-from-bottom-2 duration-150"
          title="回到底部最新答复"
        >
          <ChevronDown size={14} className="text-accent shrink-0" />
          <span>最新答复</span>
        </button>
      )}
    </div>
  );
}
