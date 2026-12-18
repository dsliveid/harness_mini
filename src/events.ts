import { listen, UnlistenFn } from "@tauri-apps/api/event";
import { useEffect } from "react";
import {
  normalizeSessionClosedPayload,
  normalizeSessionStartedPayload,
} from "./desktop-panel/bridge";
import { useStore } from "./store";
import type { Message, Session } from "./types";

export function useAppEvents() {
  useEffect(() => {
    const s = useStore.getState();
    const unlisteners: UnlistenFn[] = [];
    // StrictMode 下 effect 会立即 cleanup 一次，而注销函数要等 Promise 返回后才入队；
    // 若 cleanup 先发生，必须在 Promise 返回时直接注销，否则监听器残留导致
    // 每个事件被处理两次（表现为流式输出内容重复）
    let cancelled = false;
    const regs: Promise<UnlistenFn>[] = [
      listen<any>("message:delta", (e) => s.onMessageDelta(e.payload)),
      listen<any>("message:reasoning:delta", (e) => s.onMessageReasoningDelta(e.payload)),
      listen<any>("step:started", (e) => s.onStepStarted(e.payload)),
      listen<any>("tool:preparing", (e) => s.onToolPreparing(e.payload)),
      listen<any>("tool:preparing_delta", (e) => s.onToolPreparingDelta(e.payload)),
      listen<any>("message:reset", (e) => s.onMessageReset(e.payload)),
      listen<any>("run:retry", (e) => s.onRunRetry(e.payload)),
      listen<Message>("message:final", (e) => s.onMessageFinal(e.payload as Message)),
      listen<Message>("message:update", (e) => s.onMessageUpdate(e.payload as Message)),
      listen<any>("tool:update", (e) => s.onToolUpdate(e.payload)),
      listen<any>("tool:output", (e) => s.onToolOutput(e.payload)),
      listen<any>("approval:request", (e) => s.onApprovalRequest(e.payload)),
      // 步数扩展 30s 到期自动通过时广播（R8/R9）：刷新侧栏权威列表以呈现 settled 条目
      listen<any>("approval:auto_granted", () => {
        const cur = useStore.getState().currentId;
        if (cur) void useStore.getState().loadSidebarPending(cur);
      }),
      // 切到「完全访问」时后端会放行挂起的审批条，前端据此收起审批卡片
      listen<any>("approval:resolved", (e) => s.approvalDone(e.payload?.eventId)),
      listen<any>("compaction:request", (e) => s.onCompactionRequest(e.payload)),
      listen<any>("compaction:resolved", (e) => s.compactionDone(e.payload?.eventId)),
      listen<any>("compaction:timeout", (e) => s.onCompactionTimeout(e.payload?.eventId)),
      listen<any>("compaction:applied", (e) => s.onCompactionApplied(e.payload)),
      listen<any>("session:compacted", (e) => s.onSessionCompacted(e.payload?.sessionId)),
      listen<any>("context:truncated", (e) => s.onTruncationNotice(e.payload)),
      listen<any>("run:status", (e) => s.onRunStatus(e.payload)),
      listen<any>("queue:update", (e) => s.onQueueUpdate(e.payload)),
      listen<Session>("session:update", (e) => s.onSessionUpdate(e.payload as Session)),
      listen<any>("settings:changed", (e) => s.onSettingsChanged(e.payload)),
      listen<any>("session:rules", (e) => s.onSessionRules(e.payload)),
      listen<any>("session:plans", (e) => s.onSessionPlans(e.payload)),
      listen<any>("board:updated", (e) => s.onBoardUpdated(e.payload)),
      listen<any>("sessions:changed", (e) => s.onSessionsChanged(e.payload)),
      // 未读标记变更：侧栏蓝点/黄点与项目琥珀胶囊数量随之刷新
      listen<any>("unread:changed", (e) => s.onUnreadChanged(e.payload)),
      listen<any>("projects:changed", () => s.onProjectsChanged()),
      listen<any>("temp:update", (e) => s.onTempUpdate(e.payload)),
      listen<any>("messages:changed", (e) => {
        const sid = e.payload?.sessionId;
        if (!sid) return;
        if (sid === useStore.getState().currentId) {
          void s.reloadMessages(sid);
        } else {
          s.markSessionDirty(sid);
        }
      }),
      listen<any>("growth:proposed", (e) => s.onGrowthProposed(e.payload)),
      listen<any>("growth:status", (e) => s.onGrowthStatus(e.payload)),
      listen<any>("growth:updated", (e) => s.onGrowthUpdated(e.payload)),
      listen<any>("growth:deleted", (e) => s.onGrowthDeleted(e.payload?.id)),
      listen<any>("sop:status", (e) => s.onSopStatus(e.payload)),
      listen<any>("tool:retry_guidance", (e) => s.onToolRetryGuidance(e.payload)),
      listen<any>("collaborators:changed", (e) => s.onCollaboratorsChanged(e.payload)),
      // 【2026-12-03 独立窗口化】接收独立调试窗口回传的视图状态，保持主窗口 store 与之一致。
      // 注意：主窗口浮窗打开时不会同时存在独立窗口（入口互斥），故无需担心回声互相覆盖；
      // 即便两者都存在，这里也仅合并「白名单/激活/内容分页」，属于幂等操作。
      listen<any>("browser_panel:sync", (e) => {
        const p = e.payload;
        if (!p || !Array.isArray(p.sessions)) return;
        // 忽略主窗口自己发出的广播（emit 是全局广播，会收到自己的事件）
        if (p.source === "main") return;
        useStore.setState((st) => ({
          browserInspectorSessions: p.sessions,
          browserInspectorActive:
            p.active && p.sessions.includes(p.active) ? p.active : p.sessions[0] ?? null,
          browserInspectorContentTab: p.contentTab ?? st.browserInspectorContentTab,
        }));
        // 同步写回 localStorage，保证主窗口下次读取时与独立窗口一致
        try {
          const raw = localStorage.getItem("harness_browser_inspector_v1");
          const base = raw ? JSON.parse(raw) : {};
          localStorage.setItem(
            "harness_browser_inspector_v1",
            JSON.stringify({ ...base, sessions: p.sessions, active: p.active, contentTab: p.contentTab }),
          );
        } catch {
          /* 持久化失败不影响运行 */
        }
      }),
      listen<Session>("collaborator:created", (e) => s.onCollaboratorCreated(e.payload as Session)),
      listen<any>("collaborator:update", (e) => s.onCollaboratorUpdate(e.payload)),
      listen<any>("collaborator:updated", (e) => s.onCollaboratorUpdate(e.payload)),
      listen<any>("collaborator:reported", (e) => s.onCollaboratorReported(e.payload)),
      listen<any>("subprocesses:changed", (e) => s.loadSubprocesses(e.payload?.parentId || e.payload?.parentSessionId)),
      listen<any>("subprocess:update", (e) => s.onSubprocessUpdate(e.payload)),
      listen<any>("subprocess:updated", (e) => s.onSubprocessUpdate(e.payload)),
      listen<any>("subprocess:created", (e) => {
        const pid = e.payload?.parentId || e.payload?.parentSessionId;
        const sub = e.payload?.subprocess;
        const toolEventId = e.payload?.toolEventId;
        if (pid && sub) {
          useStore.setState((st) => {
            const existing = st.subprocesses[pid] ?? [];
            const updated = existing.some((s) => s.id === sub.id)
              ? existing.map((s) => (s.id === sub.id ? sub : s))
              : [...existing, sub];

            // 若有对应的工具调用事件，立即打上强关联
            let nextMessages = st.messages;
            if (toolEventId && st.messages[pid]) {
              const msgs = st.messages[pid].map((m) => {
                if (!m.toolEvents || m.toolEvents.length === 0) return m;
                const updatedEvs = m.toolEvents.map((ev) => {
                  if (ev.id === toolEventId) {
                    return {
                      ...ev,
                      subprocessId: sub.id,
                      params: { ...(ev.params || {}), subprocess_id: sub.id },
                    };
                  }
                  return ev;
                });
                return { ...m, toolEvents: updatedEvs };
              });
              nextMessages = { ...st.messages, [pid]: msgs };
            }

            return {
              subprocesses: { ...st.subprocesses, [pid]: updated },
              messages: nextMessages,
            };
          });
        }
        if (pid) void s.loadSubprocesses(pid);
      }),
      listen<any>("subagents:changed", (e) => s.onSubagentsChanged(e.payload)),
      listen<Session>("subagent:created", (e) => s.onSubagentCreated(e.payload as Session)),
      listen<any>("subagent:update", (e) => s.onSubagentUpdate(e.payload)),
      listen<any>("subagents:wait_heartbeat", (e) => s.onWaitHeartbeat(e.payload)),
      listen<any>("task:update", (e) => s.onTaskUpdate(e.payload)),
      listen<any>("task:checkpoint", (e) => s.onTaskCheckpoint(e.payload)),
      listen<any>("task:finished", () => s.pushToast("长任务已圆满完成！", "success")),
      listen<any>("intent:alignment", (e) => s.onIntentAlignment(e.payload)),
      listen<any>("intent:intervention_required", (e) => s.onIntentInterventionRequired(e.payload)),
      listen<any>("run:error", (ev) => s.pushToast(ev.payload?.message || "运行遇到异常", "error")),
      listen<any>("error", (ev) => s.onError(ev.payload)),
      // 【桌面面板会话联动】Agent 侧 desktop_launch 成功后自动接管面板。
      // 放在本文件的理由：这里是全应用唯一的「事件总线注册表」，已有统一的
      // StrictMode 双挂载防护 + Promise 归队 unlisten 机制（见下方 cancelled 逻辑），
      // 若挪到 App.tsx 另写一份 useEffect，就要重新实现这套防重复/防泄漏机制。
      listen<any>("desktop:session_started", (e) =>
        useStore.getState().onDesktopSessionStarted(normalizeSessionStartedPayload(e.payload)),
      ),
      listen<any>("desktop:session_closed", (e) =>
        useStore.getState().onDesktopSessionClosed(normalizeSessionClosedPayload(e.payload)),
      ),
    ];
    Promise.all(regs).then((ls) => {
      if (cancelled) {
        ls.forEach((u) => u());
        return;
      }
      unlisteners.push(...ls);
    });
    return () => {
      cancelled = true;
      unlisteners.splice(0).forEach((u) => u());
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
}
