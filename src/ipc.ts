import { invoke } from "@tauri-apps/api/core";
import type { ActivePlanDetail, ApprovalRule, Attachment, CollaboratorCreateInput, CollaboratorUpdateInput, ContextViewport, CurrentBoard, DataStatus, DbStats, OptimizeResult, FileTextContent, GrowthItem, Message, MergeSummary, PlanSummary, TimelineTask, TimelineTaskItem, TaskType, TaskStatus, FocusFloatingTarget, Project, ProjectLink, ProjectSopInfo, RunningSession, Session, SessionActiveState, SessionCompaction, SessionCreateInput, SessionModelsUpdateInput, Settings, SkillItem, TempAlloc, TempChanges, TempFileDiff, TempInfo, TokenStatsReport, ToolEvent, ToolInfo, ViewerTabItem, DiffHunk, FileOutlineItem, LongTask, TaskCheckpoint, TaskSubItem, PathInspectResult, SnapshotFileDiff, RevertResult, ReapplyResult, PurgeResult, JevCfg, PlanReviewReport, ToolLogFilter, ToolLogQueryResult, LlmRequestTrace, DirectDecisionResult, BrowserDebugState, ViewportInfo, InteractiveElement, McpServerConfig, McpToolDefinition, PageHealthState, BrowserInteractResult, FocusedElementInfo, JournalSummary, JournalEvent, JournalQuery, JournalPage, JournalStats, JournalKind, SidebarPendingItem } from "./types";

/**
 * 读请求防重入去重拦截器：
 * 当同一命令和参数的异步查询正在进行时，后续相同的调用直接复用正在 pending 的 Promise，
 * 避免高频重渲染时微任务队列向底层 Windows 消息泵（PostMessageW）狂轰滥炸打爆 10,000 配额。
 */
const inFlightQueries = new Map<string, Promise<any>>();

export function deduplicatedInvoke<T>(cmd: string, args?: Record<string, any>): Promise<T> {
  const key = `${cmd}:${JSON.stringify(args ?? {})}`;
  const existing = inFlightQueries.get(key);
  if (existing) {
    return existing as Promise<T>;
  }
  const promise = invoke<T>(cmd, args).finally(() => {
    inFlightQueries.delete(key);
  });
  inFlightQueries.set(key, promise);
  return promise;
}

export const ipc = {
  getSettings: () => deduplicatedInvoke<Settings>("get_settings"),
  setSettings: (settings: Settings) => invoke<void>("set_settings", { settings }),
  listTools: () => deduplicatedInvoke<ToolInfo[]>("list_tools"),
  listAgentSops: () => deduplicatedInvoke<import("./types").AgentSopInfo[]>("list_agent_sops"),
  testProvider: (provider: any) => invoke<string>("test_provider", { provider }),
  listProviderModels: (provider: any) => invoke<string[]>("list_provider_models", { provider }),
  testProxyConnection: (proxyUrl: string) => invoke<number>("test_proxy_connection", { proxyUrl }),
  testJev: (jevCfg: JevCfg) => invoke<string>("test_jev", { jevCfg }),
  evaluatePlan: (planId: string, workspace: string) =>
    deduplicatedInvoke<PlanReviewReport>("evaluate_plan", { planId, workspace }),
  runDirectDecision: (input: {
    sessionId: string;
    kind: string;
    prompt: string;
    options?: string[] | null;
    rubric?: string[] | null;
  }) =>
    invoke<DirectDecisionResult>("run_direct_decision", {
      sessionId: input.sessionId,
      kind: input.kind,
      prompt: input.prompt,
      options: input.options ?? null,
      rubric: input.rubric ?? null,
    }),
  respondIntentIntervention: (id: string, action: string, hint?: string | null) =>
    invoke<void>("respond_intent_intervention", { id, action, hint: hint ?? null }),

  // 数据目录与数据库优化
  getDataStatus: () => deduplicatedInvoke<DataStatus>("get_data_status"),
  setDataDir: (path: string) => invoke<void>("set_data_dir", { path }),
  resetDataDir: () => invoke<void>("reset_data_dir"),
  optimizeDatabase: () => invoke<OptimizeResult>("optimize_database"),
  getDatabaseStats: () => deduplicatedInvoke<DbStats>("get_database_stats"),
  exitApp: () => invoke<void>("exit_app"),

  // 存储模式开关（single | hybrid | split）
  getStorageMode: () => invoke<string>("get_storage_mode"),
  setStorageMode: (mode: string) => invoke<void>("set_storage_mode", { mode }),

  listProjects: () => deduplicatedInvoke<Project[]>("list_projects"),
  createProject: (name: string, path?: string) =>
    invoke<Project>("create_project", { name, path: path ?? null }),
  removeProject: (id: string) => invoke<void>("remove_project", { id }),
  setProjectPinned: (id: string, pinned: boolean) =>
    invoke<void>("set_project_pinned", { id, pinned }),

  // 项目设置：项目约束 / 执行策略 / 关联项目
  setProjectConstraints: (id: string, constraints: string) =>
    invoke<void>("set_project_constraints", { id, constraints }),
  setProjectPlanMode: (id: string, mode: string) =>
    invoke<void>("set_project_plan_mode", { id, mode }),
  listProjectLinks: (projectId: string) =>
    invoke<ProjectLink[]>("list_project_links", { projectId }),
  addProjectLink: (projectId: string, path: string, description: string) =>
    invoke<ProjectLink>("add_project_link", { projectId, path, description }),
  updateProjectLink: (id: string, path: string, description: string) =>
    invoke<ProjectLink>("update_project_link", { id, path, description }),
  deleteProjectLink: (id: string) => invoke<void>("delete_project_link", { id }),

  listSessions: () => deduplicatedInvoke<Session[]>("list_sessions"),
  getSession: (sessionId: string) => invoke<Session | null>("get_session", { sessionId }),
  createSession: (input: SessionCreateInput) =>
    invoke<Session>("create_session", {
      workspacePath: input.workspacePath ?? null,
      projectId: input.projectId ?? null,
      title: input.title ?? null,
      accessMode: input.accessMode ?? null,
      contextTokenLimit: input.contextTokenLimit ?? null,
      temp: input.temp ?? null,
      providerId: input.providerId ?? null,
      modelId: input.modelId ?? null,
      imageProviderId: input.imageProviderId ?? null,
      imageModelId: input.imageModelId ?? null,
      visionProviderId: input.visionProviderId ?? null,
      visionModelId: input.visionModelId ?? null,
      decisionProviderId: input.decisionProviderId ?? null,
      decisionModelId: input.decisionModelId ?? null,
      reasoningEffort: input.reasoningEffort ?? null,
    }),
  forkSessionAtMessage: (sessionId: string, messageId: string, newTitle?: string, includeTarget: boolean = true) =>
    invoke<Session>("fork_session_at_message", {
      sessionId,
      messageId,
      newTitle: newTitle ?? null,
      includeTarget,
    }),
  listArchived: () => deduplicatedInvoke<Session[]>("list_archived"),
  renameSession: (id: string, title: string) => invoke<void>("rename_session", { id, title }),
  deleteSession: (id: string) => invoke<void>("delete_session", { id }),
  archiveSession: (id: string) => invoke<void>("archive_session", { id }),
  unarchiveSession: (id: string) => invoke<void>("unarchive_session", { id }),
  setSessionMode: (id: string, mode: string) => invoke<void>("set_session_mode", { id, mode }),
  setSessionContextLimit: (id: string, limit: number | null) =>
    invoke<void>("set_session_context_limit", { id, limit }),
  setSessionMaxSteps: (id: string, maxSteps: number | null) =>
    invoke<void>("set_session_max_steps", { id, maxSteps }),
  setSessionWorkspace: (id: string, path: string) =>
    invoke<void>("set_session_workspace", { id, path }),
  setSessionProject: (id: string, projectId: string | null) =>
    invoke<void>("set_session_project", { id, projectId }),

  getMessages: (sessionId: string, beforeSeq?: number, limit?: number) =>
    invoke<Message[]>("get_messages", { sessionId, beforeSeq: beforeSeq ?? null, limit: limit ?? 200 }),

  getSessionTurns: (sessionId: string, beforeSeq?: number, turns?: number) =>
    invoke<{ messages: Message[]; hasMore: boolean }>("get_session_turns", {
      sessionId,
      beforeSeq: beforeSeq ?? null,
      turns: turns ?? 2,
    }),

  saveAttachment: (input: {
    sessionId?: string | null;
    name: string;
    mimeType: string;
    base64Data?: string | null;
    sourcePath?: string | null;
  }) =>
    invoke<Attachment>("save_attachment", {
      sessionId: input.sessionId ?? null,
      name: input.name,
      mimeType: input.mimeType,
      base64Data: input.base64Data ?? null,
      sourcePath: input.sourcePath ?? null,
    }),

  sendMessage: (
    sessionId: string | null,
    text: string,
    workspacePath?: string,
    projectId?: string,
    temp?: TempAlloc,
    accessMode?: string,
    contextTokenLimit?: number | null,
    attachments?: Attachment[] | null,
    providerId?: string | null,
    modelId?: string | null,
    imageProviderId?: string | null,
    imageModelId?: string | null,
    visionProviderId?: string | null,
    visionModelId?: string | null,
    decisionProviderId?: string | null,
    decisionModelId?: string | null,
    reasoningEffort?: string | null,
  ) =>
    invoke<{ sessionId: string; messageId: string; queued: boolean; session?: Session | null }>("send_message", {
      sessionId,
      text,
      workspacePath: workspacePath ?? null,
      projectId: projectId ?? null,
      temp: temp ?? null,
      accessMode: accessMode ?? null,
      contextTokenLimit: contextTokenLimit ?? null,
      attachments: attachments ?? null,
      providerId: providerId ?? null,
      modelId: modelId ?? null,
      imageProviderId: imageProviderId ?? null,
      imageModelId: imageModelId ?? null,
      visionProviderId: visionProviderId ?? null,
      visionModelId: visionModelId ?? null,
      decisionProviderId: decisionProviderId ?? null,
      decisionModelId: decisionModelId ?? null,
      reasoningEffort: reasoningEffort ?? null,
    }),
  setSessionReasoningEffort: (sessionId: string, reasoningEffort: string | null) =>
    invoke<Session>("set_session_reasoning_effort", { sessionId, reasoningEffort: reasoningEffort ?? null }),
  listQueued: (sessionId: string) => invoke<Message[]>("list_queued", { sessionId }),
  guideMessage: (sessionId: string, messageId: string) =>
    invoke<void>("guide_message", { sessionId, messageId }),
  deleteQueuedMessage: (sessionId: string, messageId: string) =>
    invoke<void>("delete_queued_message", { sessionId, messageId }),
  stopRun: (sessionId: string) => invoke<void>("stop_run", { sessionId }),
  retryTurn: (sessionId: string) => invoke<void>("retry_turn", { sessionId }),
  continueTurn: (sessionId: string) => invoke<void>("continue_turn", { sessionId }),
  /** 会话运行取证：把 run_diagnostics 证据链归因为可读结论（含证据 id 与建议） */
  diagnoseSession: (sessionId: string, limit?: number) =>
    invoke<import("./types").SessionDiagnosis>("diagnose_session", {
      sessionId,
      limit: limit ?? null,
    }),
  // 协作者与子进程协作
  listCollaborators: (parentSessionId: string) =>
    invoke<Session[]>("list_collaborators", { parentSessionId }),
  listSubprocesses: (parentSessionId: string) =>
    invoke<Session[]>("list_subprocesses", { parentSessionId }),
  /** 一次性拉取全部衍生子会话（subagent/subprocess/collaborator），替代三路重复查询 */
  listChildSessions: (parentSessionId: string) =>
    invoke<Session[]>("list_child_sessions", { parentSessionId }),
  createCollaborator: (input: CollaboratorCreateInput) =>
    invoke<Session>("create_collaborator", {
      parentSessionId: input.parentSessionId,
      role: input.role,
      title: input.title ?? `${input.role}协作者`,
      taskPrompt: input.taskPrompt,
      subpath: input.subpath ?? null,
      workspacePath: input.workspacePath ?? null,
      autoReport: input.autoReport ?? true,
      providerId: input.providerId ?? null,
      modelId: input.modelId ?? null,
      dispatchRule: input.dispatchRule ?? null,
      imageProviderId: input.imageProviderId ?? null,
      imageModelId: input.imageModelId ?? null,
      visionProviderId: input.visionProviderId ?? null,
      visionModelId: input.visionModelId ?? null,
      decisionProviderId: input.decisionProviderId ?? null,
      decisionModelId: input.decisionModelId ?? null,
    }),
  updateCollaborator: (input: CollaboratorUpdateInput) =>
    invoke<Session>("update_collaborator", {
      collaboratorId: input.collaboratorId,
      title: input.title,
      role: input.role,
      taskPrompt: input.taskPrompt,
      dispatchRule: input.dispatchRule ?? null,
      subpath: input.subpath ?? null,
      workspacePath: input.workspacePath ?? null,
      autoReport: input.autoReport ?? true,
      providerId: input.providerId ?? null,
      modelId: input.modelId ?? null,
      imageProviderId: input.imageProviderId ?? null,
      imageModelId: input.imageModelId ?? null,
      visionProviderId: input.visionProviderId ?? null,
      visionModelId: input.visionModelId ?? null,
      decisionProviderId: input.decisionProviderId ?? null,
      decisionModelId: input.decisionModelId ?? null,
    }),
  setSessionModels: (input: SessionModelsUpdateInput) =>
    invoke<Session>("set_session_models", {
      sessionId: input.sessionId,
      providerId: input.providerId ?? null,
      modelId: input.modelId ?? null,
      imageProviderId: input.imageProviderId ?? null,
      imageModelId: input.imageModelId ?? null,
      visionProviderId: input.visionProviderId ?? null,
      visionModelId: input.visionModelId ?? null,
      decisionProviderId: input.decisionProviderId ?? null,
      decisionModelId: input.decisionModelId ?? null,
      reasoningEffort: input.reasoningEffort ?? null,
    }),
  setCollaboratorAutoReport: (collaboratorId: string, autoReport: boolean) =>
    invoke<void>("set_collaborator_auto_report", { collaboratorId, autoReport }),
  reportCollaboratorIncrement: (collaboratorId: string) =>
    invoke<string>("report_collaborator_increment", { collaboratorId }),
  listSubagents: (parentSessionId: string) =>
    invoke<Session[]>("list_subagents", { parentSessionId }),
  spawnSubagent: (input: { parentSessionId: string; role: string; taskPrompt: string; title?: string; subpath?: string | null; workspacePath?: string | null }) =>
    invoke<Session>("spawn_subagent", {
      parentSessionId: input.parentSessionId,
      role: input.role,
      title: input.title ?? `${input.role}任务`,
      task: input.taskPrompt,
      subpath: input.subpath ?? null,
      workspacePath: input.workspacePath ?? null,
    }),
  stopSubagent: (subagentId: string) =>
    invoke<void>("stop_subagent", { subagentId }),
  restartSubagent: (subagentId: string) =>
    invoke<void>("restart_subagent", { subagentId }),
  restartAllSubagents: (parentSessionId: string) =>
    invoke<number>("restart_all_subagents", { parentSessionId }),
  deleteSubagent: (subagentId: string) =>
    invoke<void>("delete_subagent", { subagentId }),
  reportSubagentToParent: (subagentId: string) =>
    invoke<string>("report_subagent_to_parent", { subagentId }),
  killCommand: (eventId: string) => invoke<void>("kill_command", { eventId }),
  listRunningSessions: () => invoke<RunningSession[]>("list_running_sessions"),
  editAndResend: (sessionId: string, messageId: string, newText: string, attachments?: Attachment[]) =>
    invoke<void>("edit_and_resend", {
      sessionId,
      messageId,
      newText,
      attachments: attachments && attachments.length > 0 ? attachments : undefined,
    }),

  respondApproval: (eventId: string, decision: string, reason?: string) =>
    invoke<void>("respond_approval", { eventId, decision, reason: reason ?? null }),

  respondCompaction: (eventId: string, approved: boolean, finalSummary: string) =>
    invoke<void>("respond_compaction", { eventId, approved, finalSummary }),

  /** 列出某归属会话下所有待办（含已自动通过待确认的 settled 条目）——权威数据源 */
  listSidebarPending: (ownerSessionId: string) =>
    invoke<SidebarPendingItem[]>("list_sidebar_pending", { ownerSessionId }),

  /** 暂停压缩倒计时（点「查看」时调用），后端转为手动模式、永不自动超时 */
  pauseCompaction: (eventId: string) => invoke<void>("pause_compaction", { eventId }),

  /** 用户确认「已自动应用/自动通过」的 settled 条目，移除并广播 resolved */
  acknowledgeSettled: (eventId: string) => invoke<void>("acknowledge_settled", { eventId }),

  /** 标记会话已读：清除后端未读标记（蓝点/黄点消失，托盘红点同步熄灭） */
  markSessionRead: (sessionId: string) => invoke<void>("mark_session_read", { sessionId }),

  /** 上报当前前台会话；传 null 表示窗口失焦或未进入会话（此后完成的 run 会点亮未读） */
  setActiveSession: (sessionId: string | null) =>
    invoke<void>("set_active_session", { sessionId }),

  triggerCompaction: (sessionId: string, focus?: string) =>
    invoke<boolean>("trigger_compaction", { sessionId, focus: focus ?? null }),

  getContextViewport: (sessionId: string) =>
    invoke<ContextViewport>("get_context_viewport", { sessionId }),

  listSessionCompactions: (sessionId: string) =>
    invoke<SessionCompaction[]>("list_session_compactions", { sessionId }),

  // 审批规则（会话级：仅对所属对话生效）
  listSessionRules: (sessionId: string) =>
    invoke<ApprovalRule[]>("list_session_rules", { sessionId }),
  deleteSessionRule: (sessionId: string, id: string) =>
    invoke<ApprovalRule[]>("delete_session_rule", { sessionId, id }),

  // 临时空间
  allocTempCode: (projectId: string) => invoke<TempAlloc>("alloc_temp_code", { projectId }),
  getTempInfo: (sessionId: string) => invoke<TempInfo>("get_temp_info", { sessionId }),
  listTempChanges: (sessionId: string) => invoke<TempChanges>("list_temp_changes", { sessionId }),
  getTempChangeDiff: (sessionId: string, projectKey: string, path: string) =>
    invoke<TempFileDiff>("get_temp_change_diff", { sessionId, projectKey, path }),
  mergeTempSpace: (sessionId: string) => invoke<MergeSummary>("merge_temp_space", { sessionId }),
  clearTempSpace: (sessionId: string) => invoke<void>("clear_temp_space", { sessionId }),

  // 打开目录（系统文件管理器）
  openDir: (path: string, workspacePath?: string | null) =>
    invoke<void>("open_dir", { path, workspacePath: workspacePath ?? null }),

  // 探测并解析路径属性
  inspectPath: (path: string, workspacePath?: string | null) =>
    invoke<PathInspectResult>("inspect_path", { path, workspacePath: workspacePath ?? null }),

  // 成长演进 (Growth)
  listGrowths: (projectId?: string | null, status?: string | null) =>
    invoke<GrowthItem[]>("list_growths", { projectId: projectId ?? null, status: status ?? null }),
  updateGrowthStatus: (id: string, status: string) =>
    invoke<void>("update_growth_status", { id, status }),
  updateGrowthRule: (id: string, title: string, ruleContent: string, category: string) =>
    invoke<void>("update_growth_rule", { id, title, ruleContent, category }),
  deleteGrowth: (id: string) => invoke<void>("delete_growth", { id }),
  triggerGrowthReflection: (sessionId: string, userInstruction?: string) =>
    invoke<void>("trigger_growth_reflection", { sessionId, userInstruction: userInstruction ?? null }),

  // 技能库 (Skills)
  listProjectSkills: (workspacePath: string) =>
    invoke<SkillItem[]>("list_project_skills", { workspacePath }),
  saveProjectSkill: (workspacePath: string, name: string, description: string, scriptType: string, content: string) =>
    invoke<SkillItem>("save_project_skill", { workspacePath, name, description, scriptType, content }),
  deleteProjectSkill: (workspacePath: string, skillName: string) =>
    invoke<void>("delete_project_skill", { workspacePath, skillName }),

  // 交付自检 SOP
  getProjectSop: (workspacePath: string, projectId?: string | null) =>
    invoke<ProjectSopInfo>("get_project_sop", { workspacePath, projectId: projectId ?? null }),
  setProjectSop: (projectId: string, verifyCmd: string | null, enabled: boolean) =>
    invoke<void>("set_project_sop", { projectId, verifyCmd, enabled }),
  runWorkspaceSop: (workspacePath: string, cmd: string) =>
    invoke<string>("run_workspace_sop", { workspacePath, cmd }),
  getTokenStats: (
    projectId?: string | null,
    days?: number | null,
    startDate?: string | null,
    endDate?: string | null,
  ) =>
    invoke<TokenStatsReport>("get_token_stats", {
      projectId: projectId ?? null,
      days: days ?? null,
      startDate: startDate ?? null,
      endDate: endDate ?? null,
    }),
  queryToolLogs: (filter: ToolLogFilter) =>
    invoke<ToolLogQueryResult>("query_tool_logs", { filter }),
  getLlmRequestTrace: (messageId: string) =>
    invoke<LlmRequestTrace | null>("get_llm_request_trace", { messageId }),
  getSessionActiveState: (sessionId: string) =>
    invoke<SessionActiveState>("get_session_active_state", { sessionId }),
  readFileBase64: (path: string) => invoke<string>("read_file_base64", { path }),

  // 任务方案计划中枢 (Plans)
  getCurrentBoard: (sessionId: string) =>
    invoke<CurrentBoard | null>("get_current_board", { sessionId }),
  getActivePlan: (sessionId: string) =>
    deduplicatedInvoke<ActivePlanDetail | null>("get_active_plan", { sessionId }),
  listWorkspacePlans: (workspacePath: string, sessionId?: string | null, includeArchived?: boolean) =>
    deduplicatedInvoke<PlanSummary[]>("list_workspace_plans", {
      workspacePath,
      sessionId: sessionId ?? null,
      includeArchived: includeArchived ?? false,
    }),
  getPlanDetail: (workspacePath: string, sessionId?: string | null, planId?: string | null) =>
    deduplicatedInvoke<ActivePlanDetail | null>("get_plan_detail", {
      workspacePath,
      sessionId: sessionId ?? null,
      planId: planId ?? null,
    }),
  updatePlanStepStatus: (
    workspacePath: string,
    planId: string | null | undefined,
    stepIndex: number,
    status: string,
    sessionId?: string | null
  ) =>
    invoke<void>("update_plan_step_status", {
      workspacePath,
      sessionId: sessionId ?? null,
      planId: planId ?? null,
      stepIndex,
      status,
    }),
  switchPlan: (workspacePath: string, sessionId: string, planId: string) =>
    invoke<string>("switch_plan", { workspacePath, sessionId, planId }),

  // 文件与变更查看器 (File Viewer)
  openFileViewer: (payload?: ViewerTabItem) =>
    invoke<void>("open_file_viewer", { payload: payload ?? null }),
  getFileViewerInitTab: () =>
    invoke<ViewerTabItem | null>("get_file_viewer_init_tab"),
  /**
   * 打开浏览器调试独立窗口（2026-12-03）。
   * 后端为单例：窗口已存在则聚焦，不重复创建。
   * 窗口内的 tab 白名单/激活会话由 localStorage + browser_panel:sync 事件同步。
   */
  openBrowserPanel: () => invoke<void>("open_browser_panel"),
  /** 关闭浏览器调试独立窗口（幂等；窗口不存在也算成功） */
  closeBrowserPanel: () => invoke<void>("close_browser_panel"),
  /**
   * 打开虚拟桌面工作台独立窗口（2026-12-24）。
   *
   * 后端为单例：窗口已存在则 unminimize/show/set_focus，不重复创建。
   * 窗口内的 tab 列表与激活会话**不走跨窗口同步** —— 虚拟桌面会话由后端
   * `desktop_list_sessions` 探活 + `desktop:session_started/closed` 事件驱动，
   * 那些事件是 `app.emit()` 全局广播，独立窗口自己 listen 即可（见 desktop-panel/store.ts）。
   */
  openDesktopPanel: () => invoke<void>("open_desktop_panel"),
  /** 关闭虚拟桌面工作台独立窗口（幂等） */
  closeDesktopPanel: () => invoke<void>("close_desktop_panel"),
  /**
   * 打开设计器独立窗口（2026-12-24，按项目分片：一项目一窗口）。
   *
   * 必须传 workspacePath —— 后端据此生成窗口 label，不同项目各自独立窗口；
   * 同一项目重复打开只聚焦。面板内部的产物读写走 `designer-panel/bridge.ts`。
   */
  openDesignPanel: (workspacePath: string) =>
    invoke<string>("open_design_panel", { workspacePath: workspacePath ?? "" }),
  /** 关闭设计器独立窗口（按项目定位，幂等） */
  closeDesignPanel: (workspacePath: string) =>
    invoke<void>("close_design_panel", { workspacePath: workspacePath ?? "" }),
  readTextFile: (path: string, maxBytes?: number) =>
    invoke<FileTextContent>("read_text_file", { path, maxBytes: maxBytes ?? null }),
  saveTextFile: (path: string, content: string, sessionId?: string | null) =>
    invoke<void>("save_text_file", { path, content, sessionId: sessionId ?? null }),
  getFileDiff: (path: string, oldContent?: string, newContent?: string, workspacePath?: string) =>
    invoke<TempFileDiff>("get_file_diff", {
      path,
      oldContent: oldContent ?? null,
      newContent: newContent ?? null,
      workspacePath: workspacePath ?? null,
    }),
  openInExternalEditor: (path: string, line?: number) =>
    invoke<void>("open_in_external_editor", { path, line: line ?? null }),
  getFileOutline: (path: string) =>
    invoke<FileOutlineItem[]>("get_file_outline", { path }),
  revertFileHunk: (path: string, hunk: DiffHunk) =>
    invoke<void>("revert_file_hunk", { path, hunk }),

  // 长任务（Long-Running Task）
  startLongTask: (sessionId: string, goal: string, maxBudgetTokens?: number | null) =>
    invoke<LongTask>("start_long_task", {
      sessionId,
      goal,
      maxBudgetTokens: maxBudgetTokens ?? null,
    }),
  pauseLongTask: (taskId: string) =>
    invoke<void>("pause_long_task", { taskId }),
  resumeLongTask: (taskId: string) =>
    invoke<LongTask>("resume_long_task", { taskId }),
  cancelLongTask: (taskId: string) =>
    invoke<void>("cancel_long_task", { taskId }),
  completeLongTask: (taskId: string, summary?: string | null, evidence?: string | null) =>
    invoke<LongTask>("complete_long_task", { taskId, summary: summary ?? null, evidence: evidence ?? null }),
  getActiveTask: (sessionId: string) =>
    invoke<LongTask | null>("get_active_task", { sessionId }),
  listTaskCheckpoints: (taskId: string) =>
    invoke<TaskCheckpoint[]>("list_task_checkpoints", { taskId }),
  rollbackToCheckpoint: (checkpointId: string) =>
    invoke<LongTask>("rollback_to_checkpoint", { checkpointId }),
  updateTaskSubtasks: (taskId: string, subtasks: TaskSubItem[]) =>
    invoke<LongTask>("update_task_subtasks", { taskId, subtasks }),

  // 影子快照与时光机（多轮撤回/重做/Diff审查）
  revertToMessage: (messageId: string, force?: boolean) =>
    invoke<RevertResult>("revert_to_message", { messageId, force: force ?? null }),
  reapplyFromMessage: (messageId: string, force?: boolean) =>
    invoke<ReapplyResult>("reapply_from_message", { messageId, force: force ?? null }),
  purgeWithdrawnMessages: (sessionId: string) =>
    invoke<PurgeResult>("purge_withdrawn_messages", { sessionId }),
  revertMessageTurn: (messageId: string, force?: boolean) =>
    invoke<RevertResult>("revert_message_turn", { messageId, force: force ?? null }),
  reapplyMessageTurn: (messageId: string, force?: boolean) =>
    invoke<ReapplyResult>("reapply_message_turn", { messageId, force: force ?? null }),
  revertToolEvent: (toolEventId: string, force?: boolean) =>
    invoke<RevertResult>("revert_tool_event", { toolEventId, force: force ?? null }),
  reapplyToolEvent: (toolEventId: string, force?: boolean) =>
    invoke<ReapplyResult>("reapply_tool_event", { toolEventId, force: force ?? null }),
  revertTurnFile: (messageId: string, filePath: string, force?: boolean) =>
    invoke<RevertResult>("revert_turn_file", { messageId, filePath, force: force ?? null }),
  reapplyTurnFile: (messageId: string, filePath: string, force?: boolean) =>
    invoke<ReapplyResult>("reapply_turn_file", { messageId, filePath, force: force ?? null }),
  getTurnDiff: (messageId: string) =>
    invoke<SnapshotFileDiff[]>("get_turn_diff", { messageId }),

  // 网页调试 (Browser Debugging)
  getBrowserDebugState: (sessionId: string) =>
    invoke<BrowserDebugState>("get_browser_debug_state", { sessionId }),
  browserNavigateUrl: (sessionId: string, url: string) =>
    invoke<BrowserDebugState>("browser_navigate_url", { sessionId, url }),
  /** 真正重加载当前页面（等价 F5）。区别于 getBrowserDebugState（只重取快照）。 */
  browserReloadPage: (sessionId: string) =>
    invoke<BrowserDebugState>("browser_reload_page", { sessionId }),
  browserUserInteract: (sessionId: string, action: string, x?: number, y?: number, text?: string) =>
    invoke<BrowserInteractResult>("browser_user_interact", {
      sessionId,
      action,
      x: x ?? null,
      y: y ?? null,
      text: text ?? null,
    }),
  browserCaptureScreenshot: (sessionId: string, fullPage?: boolean) =>
    invoke<string>("browser_capture_screenshot", { sessionId, fullPage: fullPage ?? null }),
  browserUserWheel: (sessionId: string, x: number, y: number, deltaX: number, deltaY: number) =>
    invoke<void>("browser_user_wheel", { sessionId, x, y, deltaX, deltaY }),
  browserScrollViewport: (sessionId: string, direction?: string, distance?: number, target?: string) =>
    invoke<BrowserDebugState>("browser_scroll_viewport", {
      sessionId,
      direction: direction ?? null,
      distance: distance ?? null,
      target: target ?? null,
    }),
  browserOpenDevtoolsWindow: (sessionId: string) =>
    invoke<void>("browser_open_devtools_window", { sessionId }),
  closeBrowserSession: (sessionId: string) =>
    invoke<void>("close_browser_session", { sessionId }),

  // MCP 服务管理 (Model Context Protocol)
  listMcpServers: () =>
    invoke<McpServerConfig[]>("list_mcp_servers"),
  saveMcpServer: (cfg: McpServerConfig) =>
    invoke<McpToolDefinition[]>("save_mcp_server", { cfg }),
  deleteMcpServer: (id: string) =>
    invoke<boolean>("delete_mcp_server", { id }),
  testMcpServer: (command: string, args: string[], env: Record<string, string>) =>
    invoke<McpToolDefinition[]>("test_mcp_server", { command, args, env }),
  reloadMcpServers: () =>
    invoke<void>("reload_mcp_servers"),

  // ==================== 浏览器调试日志（Browser Journal） ====================
  journalSetEnabled: (enabled: boolean) =>
    invoke<boolean>("browser_journal_set_enabled", { enabled }),
  journalQuery: (q: JournalQuery) =>
    invoke<JournalPage>("browser_journal_query", { q }),
  journalEvent: (id: number) =>
    invoke<JournalEvent>("browser_journal_event", { id }),
  journalText: (id: number) =>
    invoke<string>("browser_journal_text", { id }),
  journalClear: () =>
    invoke<void>("browser_journal_clear"),
  journalExport: (target?: string) =>
    invoke<string>("browser_journal_export", { target: target ?? null }),
  journalStats: () =>
    invoke<JournalStats>("browser_journal_stats"),
};

export type { ActivePlanDetail, PlanSummary, TimelineTask, TimelineTaskItem, TaskType, TaskStatus, FocusFloatingTarget, Message, Session, SessionActiveState, Project, ProjectLink, RunningSession, Settings, ToolEvent, DataStatus, TempAlloc, TempInfo, MergeSummary, GrowthItem, SkillItem, ProjectSopInfo, TokenStatsReport, CollaboratorCreateInput, CollaboratorUpdateInput, SessionCreateInput, SessionModelsUpdateInput, FileTextContent, ViewerTabItem, FileOutlineItem, DiffHunk, LongTask, TaskCheckpoint, TaskSubItem, PathInspectResult, SnapshotFileDiff, RevertResult, ReapplyResult, BrowserDebugState, ViewportInfo, InteractiveElement, McpServerConfig, McpToolDefinition, PageHealthState, BrowserInteractResult, FocusedElementInfo, JournalSummary, JournalEvent, JournalQuery, JournalPage, JournalStats, JournalKind };




