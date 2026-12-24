import type { LucideIcon } from "lucide-react";
import { MessageSquare, Palette, Eye, Scale } from "lucide-react";

export type RequestProtocol = "chat_completions" | "messages" | "response" | "systemone";

export interface Provider {
  id: string;
  name: string; // 厂商名称
  baseUrl: string;
  models: string[]; // 该厂商下配置的模型列表
  apiKey: string;
  modelProtocols?: Record<string, RequestProtocol>;
}

export function inferRequestProtocol(baseUrl: string, modelId: string): RequestProtocol {
  const b = (baseUrl || "").toLowerCase();
  const m = (modelId || "").toLowerCase();
  if (
    b.includes("systemone") ||
    b.includes("typesafe") ||
    m.includes("systemone") ||
    m.startsWith("jev") ||
    (b.includes("opencode.ai/zen") && m.includes("jev"))
  ) {
    return "systemone";
  }
  if (b.includes("anthropic") || m.startsWith("claude")) {
    return "messages";
  }
  if (b.includes("responses") || b.endsWith("/responses")) {
    return "response";
  }
  return "chat_completions";
}

export function getModelProtocol(provider: Provider, model: string): RequestProtocol {
  if (provider.modelProtocols?.[model]) {
    return provider.modelProtocols[model];
  }
  return inferRequestProtocol(provider.baseUrl, model);
}

export function isChatCapableProtocol(protocol: RequestProtocol): boolean {
  return protocol !== "systemone";
}

export interface ApprovalRule {
  id: string;
  /** 所属对话：规则仅在该对话内参与判定，随对话删除一并清理 */
  sessionId: string;
  kind: string; // command_prefix | path_write | tool
  pattern: string;
  createdAt: string;
}

export interface PlanMeta {
  id: string;
  title: string;
  status: "drafting" | "in_progress" | "completed" | "suspended" | "archived" | string;
  created_at: string;
  updated_at: string;
  version: number;
  session_id: string;
}

export interface PlanStep {
  index: number;
  content: string;
  status: "pending" | "in_progress" | "done" | string;
}

export interface PlanSummary {
  id: string;
  title: string;
  status: string;
  version: number;
  filename: string;
  created_at: string;
  updated_at: string;
  session_id: string;
  total_steps: number;
  completed_steps: number;
  is_active: boolean;
  /** 归属消息 id：方案由哪条消息触发生成（null = 无归属，老方案文件） */
  source_message_id?: string | null;
  /** 归属工具事件 id：方案由哪次工具调用触发生成（null = 无归属） */
  source_tool_event_id?: string | null;
  steps?: PlanStep[];
  body?: string;
}

export interface ActivePlanDetail {
  meta: PlanMeta;
  filename: string;
  body: string;
  steps: PlanStep[];
}

export interface BoardItem {
  index: number;
  content: string;
  status: "pending" | "in_progress" | "done" | string;
}

export interface CurrentBoard {
  id: string;
  board_type: "plan" | "todo";
  title: string;
  status: string;
  items: BoardItem[];
  total_steps: number;
  completed_steps: number;
  progress_pct: number;
  version?: number;
  filename?: string;
  body?: string;
  message_id?: string;
  tool_event_id?: string;
  updated_at: string;
}

export type TaskType = "plan" | "todo";
export type TaskStatus = "pending" | "in_progress" | "completed" | "suspended" | "done" | string;

export interface TimelineTaskItem {
  index: number;
  content: string;
  status: "pending" | "in_progress" | "done" | string;
}

export interface FocusFloatingTarget {
  eventId?: string;
  planId?: string;
  filename?: string;
  title?: string;
}

export interface TimelineTask {
  id: string;
  type: TaskType;
  title: string;
  version?: number;
  filename?: string;
  status: TaskStatus;
  items: TimelineTaskItem[];
  body?: string;
  messageId?: string;
  toolEventId?: string;
  toolEventIds?: string[];
  createdAt?: string;
  updatedAt?: string;
}

export interface ToolInfo {
  name: string;
  description: string;
  risk: "read" | "write" | "execute";
  isTemp: boolean;
  scope?: "universal" | "main_only" | "sub_only";
  scopeLabel?: string;
}

export type ReasoningEffort = "default" | "low" | "medium" | "high";

export interface Settings {
  providers: Provider[];
  activeProviderId?: string | null;
  activeModelId?: string | null; // 全局激活的模型，属于 activeProviderId 指向的厂商
  activeModel?: string | null; // 兼容后端 activeModel 字段
  globalAccessMode: "confirm" | "full_access";
  maxSteps: number;
  taskSubtaskMaxSteps?: number;
  commandTimeoutSecs: number;
  contextTokenLimit: number;
  modelContextLimits?: Record<string, number>;
  modelCapabilities?: Record<string, string[]>;
  activeImageProviderId?: string | null;
  activeImageModelId?: string | null;
  activeVisionProviderId?: string | null;
  activeVisionModelId?: string | null;
  activeDecisionProviderId?: string | null;
  activeDecisionModelId?: string | null;
  lastWorkspacePath?: string | null;
  disabledTools?: string[];
  disabledSops?: string[];
  reasoningEffort?: ReasoningEffort | string | null;
  proxyEnabled?: boolean;
  proxyUrl?: string;
  jev?: JevCfg;
}

export interface JevFeatures {
  memoryGate: boolean;
  thinkingDepth: boolean;
  commandGuard: boolean;
  planReviewManual: boolean;
  planReviewAuto: boolean;
}

export interface JevCfg {
  enabled: boolean;
  baseUrl: string;
  model: string;
  apiKey: string;
  timeoutMs: number;
  minConfidence: number;
  features: JevFeatures;
}

export interface PlanReviewReport {
  completenessProb?: number | null;
  consistencyProb?: number | null;
  verificationGapProb?: number | null;
  contextFitScore?: number | null;
  riskLevel?: string | null;
  overallVerdict: string;
  confidence: number;
  passed: boolean;
  details: string[];
}

export interface JevDecisionEvent {
  id: string;
  sessionId: string;
  runId?: string | null;
  scene: "task_complexity" | "memory_gate" | "command_guard" | "plan_review" | "auto_distill" | string;
  verdict: "allow" | "deny" | "abstain" | "choice" | "score" | string;
  decisionValue?: string | null;
  confidence: number;
  latencyMs: number;
  reason?: string | null;
  adaptedEffort?: string | null;
  needsResearch?: boolean | null;
  promptSummary?: string | null;
  createdAt: string;
}

export interface JevEventFilter {
  sessionId?: string;
  scene?: string;
  verdict?: string;
  limit?: number;
  offset?: number;
}

export interface JevStatsSummary {
  totalCount: number;
  avgLatencyMs: number;
  allowCount: number;
  denyCount: number;
  abstainCount: number;
  todayCount: number;
}

export interface JevEventQueryResult {
  items: JevDecisionEvent[];
  total: number;
  stats: JevStatsSummary;
}

export interface IntentAlignmentRound {
  attempt: number;
  understanding: string;
  plan: string;
  score: number;
  scorePercent: number;
  critique: string;
  passed: boolean;
  decisionType?: "score" | "judge" | "choice";
  verdict?: boolean | null;
  selectedChoice?: string | null;
}

export interface IntentAlignmentEvent {
  sessionId: string;
  runId: string;
  userMessage: string;
  status: "analyzing" | "evaluating" | "retrying" | "passed" | "requires_intervention" | "skipped";
  currentAttempt: number;
  maxRetries: number;
  understanding: string;
  plan: string;
  score: number;
  scorePercent: number;
  reason: string;
  attempt?: number;
  passed: boolean;
  history?: IntentAlignmentRound[];
  interventionId?: string | null;
  decisionType?: "score" | "judge" | "choice";
  verdict?: boolean | null;
  selectedChoice?: string | null;
}

export interface IntentInterventionRequest {
  id: string;
  sessionId: string;
  runId: string;
  userMessage: string;
  understanding: string;
  plan: string;
  score: number;
  critique: string;
  retryCount: number;
  rounds?: IntentAlignmentRound[];
  plan1?: string | null;
  plan2?: string | null;
}

export interface DirectDecisionResult {
  verdict?: boolean | null;
  choice?: string | null;
  score?: number | null;
  confidence: number;
  reason: string;
  latencyMs: number;
  model: string;
}

/** 提示词真实原文的一个变体（text 即模型实际收到的正文，不含序号） */
export interface AgentSopVariant {
  label: string;
  title: string;
  text: string;
}

export interface AgentSopInfo {
  id: string;
  /** 界面卡片标题 = variants[0].title（与模型实际收到的提示词标题同源） */
  name: string;
  phase: number;
  phaseLabel: string;
  category: "thinking" | "memory" | "orchestration" | "quality" | "workflow" | "safety" | string;
  categoryLabel: string;
  scope: "universal" | "main_only" | "sub_only" | string;
  scopeLabel: string;
  isHardRule?: boolean;
  description: string;
  disableEffect: string;
  variants: AgentSopVariant[];
}

export type PlanMode = "standard" | "always_plan" | "always_proceed";

export interface Project {
  id: string;
  name: string;
  /** 项目绑定的目录（工作区即项目）；早期手动创建的项目可能为空 */
  path?: string | null;
  pinned: boolean;
  createdAt: string;
  lastActivityAt?: string | null;
  /** 项目约束（Markdown：规范 / 注意事项等）；空 = 未设置。该项目下每个新对话注入 system prompt */
  constraints?: string | null;
  sopVerifyCmd?: string | null;
  sopEnabled?: boolean;
  /** 任务规划与执行策略模式："standard" | "always_plan" | "always_proceed" */
  planMode?: PlanMode;
}

/** 关联项目：对另一目录的引用 + 说明；对方项目实体存在且已设约束时，其约束一并注入 */
export interface ProjectLink {
  id: string;
  projectId: string;
  path: string;
  description: string;
  createdAt: string;
}

/**
 * 附件数据契约（与后端 Rust `models.rs::Attachment` 的 serde camelCase 序列化严格一致）
 * 注意：后端字段为 `mimeType` / `isImage`，切勿再使用 snake_case，否则 UI 侧判定恒为 undefined。
 */
export interface Attachment {
  id: string;
  name: string;
  mimeType: string;
  size: number;
  path: string;
  isImage: boolean;
}

export interface Session {
  id: string;
  title: string;
  workspacePath: string;
  accessMode?: "confirm" | "full_access" | null;
  projectId?: string | null;
  status: string; // active | archived | cancelled | completed | failed | interrupted
  lastMessageAt?: string | null;
  createdAt: string;
  updatedAt: string;
  /** 临时空间对话：工作区为项目/关联项目的临时副本 */
  isTemp: boolean;
  /** 临时空间来源：主项目原始目录 */
  sourceWorkspace?: string | null;
  mergedSeq?: number | null; // 最近一次合并的消息序号边界，之前的消息不可编辑
  mergedPending: boolean; // 已合并且临时空间未清空：禁止继续发送
  totalTokens?: number;
  promptTokens?: number;
  completionTokens?: number;
  cachedTokens?: number;
  cacheHitRate?: number;
  /** 最近一次 Run 执行终态（done | failed | interrupted | cancelled | running） */
  lastRunStatus?: "done" | "failed" | "interrupted" | "cancelled" | "running" | null;
  /**
   * 未读标记三态（后端持久化到 sessions.unread_kind）：
   * - `completed`：对话正常完成待查看 → 侧栏蓝点
   * - `aborted`：对话中途中断待查看 → 侧栏黄点（优先级高于 completed）
   * - `null` / 缺省：无未读
   * 仅顶层会话可能有值，子会话结束折算到父会话。
   */
  unreadKind?: "completed" | "aborted" | null;
  /** 父会话 ID（子 Agent 进程非空） */
  parentSessionId?: string | null;
  /** 会话类型：main | subagent */
  sessionType?: "main" | "subagent" | string;
  /** 子 Agent 角色标签（前端开发 / 后端开发 / 测试 等） */
  subagentRole?: string | null;
  /** 子 Agent 初始分配的任务描述 */
  subagentTask?: string | null;
  /** 会话专属上下文 Token 上限（覆盖全局及模型推荐值） */
  contextTokenLimit?: number | null;
  /** 增量汇报水位线游标：上次已汇报的消息 ID（仅协作者使用） */
  lastReportedMsgId?: string | null;
  /** 协作者执行完成后是否自动汇报主会话 */
  autoReport?: boolean | null;
  /** 触发派生该子任务的工具事件 ID */
  triggerToolEventId?: string | null;
  /** 专属模型厂商 ID */
  providerId?: string | null;
  provider_id?: string | null;
  /** 专属模型 ID */
  modelId?: string | null;
  model_id?: string | null;
  /** 主进程调度触发规则 */
  dispatchRule?: string | null;
  dispatch_rule?: string | null;
  /** 专属生图模型厂商 ID */
  imageProviderId?: string | null;
  image_provider_id?: string | null;
  /** 专属生图模型 ID */
  imageModelId?: string | null;
  image_model_id?: string | null;
  /** 专属视觉模型厂商 ID */
  visionProviderId?: string | null;
  vision_provider_id?: string | null;
  /** 专属视觉模型 ID */
  visionModelId?: string | null;
  vision_model_id?: string | null;
  /** 专属决策模型厂商 ID */
  decisionProviderId?: string | null;
  decision_provider_id?: string | null;
  /** 专属决策模型 ID */
  decisionModelId?: string | null;
  decision_model_id?: string | null;
  /** 分支来源会话 ID */
  forkedFromSessionId?: string | null;
  forked_from_session_id?: string | null;
  /** 分支来源消息 ID */
  forkedFromMessageId?: string | null;
  forked_from_message_id?: string | null;
  /** 思考程度（low / medium / high / default 即默认不传） */
  reasoningEffort?: ReasoningEffort | string | null;
  reasoning_effort?: string | null;
  /** 会话专属最大工具步数上限（为空则跟随全局默认） */
  maxSteps?: number | null;
  /**
   * 子 Agent 状态单一事实源（后端下发，读取时计算，不落库）。
   * 机器判定码：pending_approval | running | max_steps_reached | cancelled | failed | completed | interrupted
   * ⚠️ 禁止再用 status / lastRunStatus 自行推导展示态，必须走 src/utils/subagentStatus.ts 的统一映射。
   */
  subagentStatusCode?: string | null;
  /** 已本地化的展示文案（与 wait_subagents / get_subagent_status 完全同源） */
  subagentStatusLabel?: string | null;
  /** 是否计入「成功交付」——前端渲染成功态的唯一依据 */
  subagentDelivered?: boolean | null;
  /** 三库分离·分库元数据：消息数（后端增量维护，列表直读，替代消息表聚合） */
  msgCount?: number | null;
  toolEventCount?: number | null;
  /** 最近一条消息前 200 字符预览（列表展示，点开会话前即可识别内容） */
  lastPreview?: string | null;
  /** 存储状态：hot（活跃）| archived（已归档）| migrated（已迁移） */
  storageState?: string | null;
  /** 会话专属库（session.db + wal）占用字节 */
  bundleBytes?: number | null;
}

/** 判断会话是否处于未完结的活跃执行/待执行态 */
export function isSessionNonTerminal(status: string | undefined | null): boolean {
  return status === "active" || status === "running" || status === "pending" || status === "in_progress";
}

export interface SubagentCreateInput {
  role: string;
  title: string;
  task: string;
  subpath?: string;
  workspacePath?: string;
}

export interface CollaboratorCreateInput {
  parentSessionId: string;
  role: string;
  title?: string;
  taskPrompt: string;
  dispatchRule?: string | null;
  subpath?: string;
  workspacePath?: string;
  autoReport?: boolean;
  providerId?: string | null;
  modelId?: string | null;
  imageProviderId?: string | null;
  imageModelId?: string | null;
  visionProviderId?: string | null;
  visionModelId?: string | null;
  decisionProviderId?: string | null;
  decisionModelId?: string | null;
}

export interface CollaboratorUpdateInput {
  collaboratorId: string;
  title: string;
  role: string;
  taskPrompt: string;
  dispatchRule?: string | null;
  subpath?: string | null;
  workspacePath?: string | null;
  autoReport?: boolean;
  providerId?: string | null;
  modelId?: string | null;
  imageProviderId?: string | null;
  imageModelId?: string | null;
  visionProviderId?: string | null;
  visionModelId?: string | null;
  decisionProviderId?: string | null;
  decisionModelId?: string | null;
}

export interface SessionModelsUpdateInput {
  sessionId: string;
  providerId?: string | null;
  modelId?: string | null;
  imageProviderId?: string | null;
  imageModelId?: string | null;
  visionProviderId?: string | null;
  visionModelId?: string | null;
  decisionProviderId?: string | null;
  decisionModelId?: string | null;
  reasoningEffort?: ReasoningEffort | string | null;
}

export interface SessionCreateInput {
  workspacePath?: string;
  projectId?: string;
  title?: string;
  accessMode?: string;
  contextTokenLimit?: number | null;
  temp?: TempAlloc;
  providerId?: string | null;
  modelId?: string | null;
  imageProviderId?: string | null;
  imageModelId?: string | null;
  visionProviderId?: string | null;
  visionModelId?: string | null;
  decisionProviderId?: string | null;
  decisionModelId?: string | null;
  reasoningEffort?: ReasoningEffort | string | null;
}

/** 临时空间中被拷贝的单个项目条目（主项目 key="main"，关联项目 key="link:<id>"） */
export interface TempProjectEntry {
  key: string;
  name: string;
  source: string;
  temp: string;
  description: string;
  baseline?: string | null;
}

/** alloc_temp_code 返回的临时空间计划（草稿持有，首发落库时原样回传） */
export interface TempAlloc {
  code: string;
  root: string;
  mainTemp: string;
  sourceWorkspace: string;
  projects: TempProjectEntry[];
}

/** 临时空间运行时状态（后端 get_temp_info / temp:update 事件） */
export interface TempInfo {
  isTemp: boolean;
  exists: boolean;
  hasChanges: boolean;
  changedCount: number;
  merged: boolean;
  mergedPending: boolean;
  mergedSeq?: number | null;
  tempRoot?: string | null;
  sourceWorkspace?: string | null;
}

/** 合并结果汇总 */
export interface MergeSummary {
  projects: { name: string; source: string; applied: number; aiMerged: number; skipped: string[] }[];
  totalApplied: number;
  totalAiMerged: number;
  totalSkipped: number;
}

// ---------- 临时空间变更列表 / 文件 diff ----------

/** 变更文件条目（弹窗左侧列表项） */
export interface TempChangeFile {
  path: string;
  name: string;
  change: "added" | "modified" | "deleted";
  added: number;
  removed: number;
  binary: boolean;
  tooLarge: boolean;
}

/** 按项目分组的变更（弹窗左侧分组头） */
export interface TempChangeProject {
  key: string;
  name: string;
  source: string;
  temp: string;
  files: TempChangeFile[];
}

export interface TempChanges {
  totalFiles: number;
  projects: TempChangeProject[];
}

/** diff 行：tag = same | del | add；oldNo / newNo 为 1 起始行号（该侧无对应行时为 null） */
export interface DiffLine {
  tag: "same" | "del" | "add";
  oldNo?: number | null;
  newNo?: number | null;
  text: string;
}

/** diff 分块（±3 行上下文），统一视图与并排对比共用 */
export interface DiffHunk {
  oldStart: number;
  oldLines: number;
  newStart: number;
  newLines: number;
  lines: DiffLine[];
}

/** 单文件 diff（弹窗右侧） */
export interface TempFileDiff {
  projectKey: string;
  projectName: string;
  path: string;
  name: string;
  change: "added" | "modified" | "deleted";
  binary: boolean;
  tooLarge: boolean;
  added: number;
  removed: number;
  truncated: boolean;
  hunks: DiffHunk[];
}

export interface ToolEvent {
  id: string;
  messageId: string;
  toolName: string;
  toolCallId?: string | null;
  params: any;
  resultText?: string | null;
  status: string; // pending_approval | running | success | failed | denied | timeout
  approvalScope?: string | null;
  createdAt: string;
  subprocessId?: string | null;
  revertedAt?: string | null;
}

export interface ToolLogFilter {
  category?: "all" | "conversation" | "tool" | null;
  projectId?: string | null;
  sessionId?: string | null;
  status?: string | null; // "all" | "error_only" | "failed" | "denied" | "timeout" | "success"
  toolName?: string | null;
  keyword?: string | null;
  startDate?: string | null;
  endDate?: string | null;
  page?: number;
  pageSize?: number;
}

export interface ToolLogItem {
  id: string;
  messageId: string;
  toolName: string;
  toolCallId?: string | null;
  params: any;
  resultText?: string | null;
  status: string;
  approvalScope?: string | null;
  createdAt: string;
  subprocessId?: string | null;
  sessionId: string;
  sessionTitle: string;
  projectId?: string | null;
  projectName?: string | null;
  reasoning?: string | null;
  logType?: "tool" | "user" | "assistant" | "system" | null;
  role?: string | null;
  content?: string | null;
}

export interface TopErrorSummary {
  toolName: string;
  errorSummary: string;
  count: number;
  sessionCount: number;
  latestAt: string;
}


export interface LlmRequestTrace {
  id: string;
  sessionId: string;
  messageId: string;
  runId?: string | null;
  model: string;
  endpoint: string;
  payloadJson: string;
  createdAt: string;
}

export interface ToolLogQueryResult {
  totalCount: number;
  errorCount: number;
  items: ToolLogItem[];
  topErrors: TopErrorSummary[];
  page: number;
  pageSize: number;
  totalPages: number;
}

export interface Message {
  id: string;
  sessionId: string;
  runId?: string | null;
  seq: number;
  role: string; // user | assistant | tool | system
  content?: string | null;
  /** 模型思考过程（reasoning_content），仅用于展示与存档，不进入上下文组装 */
  reasoning?: string | null;
  toolCalls?: any[] | null;
  toolCallId?: string | null;
  queued: boolean;
  attachments?: Attachment[] | null;
  usage?: any;
  createdAt: string;
  toolEvents: ToolEvent[];
  durationMs?: number;
  turnDurationMs?: number;
  promptTokens?: number;
  completionTokens?: number;
  totalTokens?: number;
  cachedTokens?: number;
  isEstimated?: boolean;
  revertedAt?: string | null;
  runtimeAnchor?: string | null;
  turnToolEvents?: ToolEvent[];
}

/**
 * AI Agent 轮次领域模型 (Turn Domain Model)
 * 工业级规范（方案 A）：会话由严格的 Turn 结构构成，物理分离过程轨与交付轨。
 */
export interface TurnExecutionTrack {
  id: string;
  steps: Message[];
  isRunning: boolean;
  turnMetrics?: TurnMetrics;
  intentAlignment?: IntentAlignmentEvent;
}

export interface TurnDeliverableTrack {
  message: Message;
  cleanContent: string;
}

export interface AgentTurn {
  id: string;
  runId?: string;
  triggerUserMsg?: Message;
  status: "idle" | "running" | "completed" | "failed" | "cancelled";
  process?: TurnExecutionTrack;
  deliverable?: TurnDeliverableTrack;
}

export interface SnapshotFileDiff {
  filePath: string;
  isNewFile: boolean;
  added: number;
  removed: number;
  diffText: string;
  beforeContent?: string | null;
  afterContent: string;
  toolEventId?: string;
  snapshotId?: string;
  revertedAt?: string | null;
  modifyCount?: number;
  toolEventIds?: string[];
}

export interface RevertResult {
  success: boolean;
  revertedFiles: string[];
  hasConflict: boolean;
  conflictedFiles: string[];
  message: string;
}

export interface ReapplyResult {
  success: boolean;
  reappliedFiles: string[];
  hasConflict: boolean;
  conflictedFiles: string[];
  message: string;
}

/** 删除已撤回内容（物理删除，不可恢复）的结果统计 */
export interface PurgeResult {
  deletedMessages: number;
  deletedToolEvents: number;
  deletedSnapshots: number;
  deletedRuns: number;
  deletedBlobs: number;
}

export interface QueuedItem {
  id: string;
  content: string;
  createdAt: string;
}

export interface TurnMetrics {
  isTurnEnd: boolean;
  turnDurationMs: number | null;
  turnTokens: number;
  turnPromptTokens?: number;
  turnCompletionTokens?: number;
  turnCachedTokens?: number;
  turnCacheHitRate?: number;
  turnIsEstimated?: boolean;
  turnStepCount: number;
  stepIndex?: number;
  turnStartTime: number;
  isCurrentRunningTurn: boolean;
  isLatestTurn?: boolean;
}

/**
 * 确保消息列表严格单调递增排序（按 seq 升序；占位符按创建时间稳定置于末尾）。
 */
export function sortMessages(msgs: Message[]): Message[] {
  if (msgs.length <= 1) return msgs;
  let sorted = true;
  for (let i = 0; i < msgs.length - 1; i++) {
    const a = msgs[i];
    const b = msgs[i + 1];
    if (a.seq > b.seq) {
      sorted = false;
      break;
    }
    if (a.seq === b.seq) {
      const tA = a.createdAt ? new Date(a.createdAt).getTime() : 0;
      const tB = b.createdAt ? new Date(b.createdAt).getTime() : 0;
      if (tA > tB) {
        sorted = false;
        break;
      }
    }
  }
  if (sorted) return msgs;

  return [...msgs].sort((a, b) => {
    if (a.seq !== b.seq) return a.seq - b.seq;
    const tA = a.createdAt ? new Date(a.createdAt).getTime() : 0;
    const tB = b.createdAt ? new Date(b.createdAt).getTime() : 0;
    return tA - tB;
  });
}

/**
 * 按轮次分组计算对话消息的耗时和 Token 指标。
 * 一轮对话以 user 消息发起，以该 user 后的最后一条 assistant 消息结束。
 */
export function computeTurnMetrics(messages: Message[], running: boolean): Map<string, TurnMetrics> {
  const map = new Map<string, TurnMetrics>();
  const sorted = sortMessages(messages);

  let currentTurnUser: Message | null = null;
  let currentTurnAssistants: Message[] = [];

  const flushTurn = (isLastTurn: boolean) => {
    if (currentTurnAssistants.length === 0) return;

    const rawUserTime = currentTurnUser?.createdAt ? new Date(currentTurnUser.createdAt).getTime() : NaN;
    const rawAsstTime = currentTurnAssistants[0]?.createdAt ? new Date(currentTurnAssistants[0].createdAt).getTime() : NaN;
    const turnStartTime = !isNaN(rawUserTime) ? rawUserTime : (!isNaN(rawAsstTime) ? rawAsstTime : Date.now());

    const totalSteps = currentTurnAssistants.length;
    const isCurrentRunning = isLastTurn && running;

    // 累计整个轮次的 token
    let turnTokens = 0;
    let turnPromptTokens = 0;
    let turnCompletionTokens = 0;
    let turnCachedTokens = 0;
    let turnIsEstimated = false;
    for (const a of currentTurnAssistants) {
      const tt = a.totalTokens ?? (a.usage?.totalTokens || (a.usage?.inputEst || 0) + (a.usage?.outputEst || 0)) ?? 0;
      const pt = a.promptTokens ?? (a.usage?.promptTokens || a.usage?.inputEst) ?? 0;
      const ct = a.completionTokens ?? (a.usage?.completionTokens || a.usage?.outputEst) ?? 0;
      const ckt = a.cachedTokens ?? (a.usage?.cachedTokens || a.usage?.promptCacheHitTokens || a.usage?.cacheReadInputTokens) ?? 0;
      const isEst = a.isEstimated ?? (a.usage?.isEstimated || (a.usage?.inputEst != null && a.usage?.promptTokens == null)) ?? false;
      turnTokens += Number(tt) || 0;
      turnPromptTokens += Number(pt) || 0;
      turnCompletionTokens += Number(ct) || 0;
      turnCachedTokens += Number(ckt) || 0;
      if (isEst) turnIsEstimated = true;
    }
    const turnCacheHitRate = turnPromptTokens > 0
      ? Math.round((turnCachedTokens / turnPromptTokens) * 1000) / 10
      : 0;

    // 遍历本轮所有 assistant 消息
    for (let i = 0; i < totalSteps; i++) {
      const a = currentTurnAssistants[i];
      const isTurnEnd = i === totalSteps - 1;

      let turnDurationMs: number | null = null;
      if (isTurnEnd) {
        if (isCurrentRunning) {
          turnDurationMs = null;
        } else if (a.turnDurationMs != null && a.turnDurationMs > 0) {
          turnDurationMs = a.turnDurationMs;
        } else {
          // 历史数据兜底
          const aTime = new Date(a.createdAt).getTime();
          const durationFallback = aTime >= turnStartTime ? aTime - turnStartTime + (a.durationMs ?? 0) : (a.durationMs ?? 0);
          const sumSteps = currentTurnAssistants.reduce((sum, item) => sum + (item.durationMs ?? 0), 0);
          turnDurationMs = Math.max(durationFallback, sumSteps) || (a.durationMs ?? null);
        }
      }

      map.set(a.id, {
        isTurnEnd,
        turnDurationMs,
        turnTokens,
        turnPromptTokens,
        turnCompletionTokens,
        turnCachedTokens,
        turnCacheHitRate,
        turnIsEstimated,
        turnStepCount: totalSteps,
        stepIndex: i + 1,
        turnStartTime,
        isCurrentRunningTurn: isCurrentRunning && isTurnEnd,
        isLatestTurn: isLastTurn,
      });
    }
  };

  for (const m of sorted) {
    if (m.role === "tool" || m.queued) continue;
    if (m.role === "user") {
      flushTurn(false);
      currentTurnUser = m;
      currentTurnAssistants = [];
    } else if (m.role === "assistant") {
      // 强化隔离：若相邻 assistant 的 runId 明确不同，即使因历史截断丢失了中间 user 消息，也绝不跨轮混合
      if (
        currentTurnAssistants.length > 0 &&
        currentTurnAssistants[0].runId &&
        m.runId &&
        currentTurnAssistants[0].runId !== m.runId
      ) {
        flushTurn(false);
        currentTurnUser = null;
        currentTurnAssistants = [];
      }
      currentTurnAssistants.push(m);
    }
  }

  // 最后一轮
  flushTurn(true);

  return map;
}

export interface StepExtensionData {
  currentSteps: number;
  maxSteps: number;
  sessionRole?: string | null;
}

export interface ApprovalReq {
  eventId: string;
  sessionId: string;
  toolName: string;
  params: any;
  risk: string; // write | execute | path | step_extension
  preview: string;
  forceOnce: boolean;
  riskSource?: "rule" | "regex" | "jev" | string;
  jevReason?: string | null;
  kind?: "tool" | "step_extension" | string;
  stepData?: StepExtensionData | null;

  // ---- v1.0 统一审批侧栏：归属与时限 ----
  /** 归属根会话（= parent_session_id ?? 自身 id），侧栏过滤的唯一依据 */
  ownerSessionId?: string;
  /** 归属会话标题（侧栏展示「来自哪个子任务」） */
  ownerSessionTitle?: string;
  /** 触发方角色（子会话有值，主会话为 null） */
  ownerSessionRole?: string | null;
  /** 服务端权威截止时刻（epoch 毫秒）；0 / undefined = 无倒计时 */
  deadlineMs?: number;
  /** true = 已自动通过（如步数超时），条目常驻等待用户确认 */
  settled?: boolean;
  /** settled 时的附加说明（如「已自动追加 50 步」） */
  settledNote?: string | null;
}

/** 上下文自动压缩挂起请求（等待用户确认/补充） */
export interface CompactionReq {
  eventId: string;
  sessionId: string;
  startSeq: number;
  endSeq: number;
  startPreview: string;
  endPreview: string;
  messageCount: number;
  tokensBefore: number;
  summary: string;
  /** 超时阻塞等待秒数（默认 30s） */
  timeoutSeconds?: number;
  /** 请求创建本地时间戳（毫秒） */
  createdAt?: number;
  /** 是否已超时无操作并自动应用（此时保持展示卡片供查看，但不提供继续下一步按钮） */
  timedOut?: boolean;

  // ---- v1.0 统一审批侧栏：归属与时限 ----
  /** 归属根会话（= parent_session_id ?? 自身 id），侧栏过滤的唯一依据 */
  ownerSessionId?: string;
  /** 归属会话标题 */
  ownerSessionTitle?: string;
  /** 触发方角色（子会话有值，主会话为 null） */
  ownerSessionRole?: string | null;
  /** 服务端权威截止时刻（epoch 毫秒）；0 / undefined = 无倒计时 */
  deadlineMs?: number;
  /** true = 已自动应用，条目常驻等待用户「我知道了」 */
  settled?: boolean;
}

/** 侧栏待办条目（后端 SidebarPendingItem 的 serde tag 序列化形态）
 *  注意：approval 分支的请求字段被 #[serde(flatten)] 摊平，没有嵌套 req 对象。 */
export type SidebarPendingItem =
  | (ApprovalReq & {
      type: "approval";
      settled: boolean;
      settledNote: string | null;
    })
  | (CompactionReq & {
      type: "compaction";
      settled: boolean;
    });

/** 统一上下文视口状态（单一真实源） */
export interface ContextViewport {
  baselineTokens: number;
  limit: number;
  watermarkRatio: number;
  percentage: number;
  remainingTokens: number;
  compactionThreshold: number;
  tokensToCompaction: number;
  candidateMessagesCount: number;
  candidateTokens: number;
  canCompact: boolean;
  isCompactionRecommended: boolean;
  isEstimated: boolean;
  compactionCount: number;
}

/** 会话历史已压缩记录 */
export interface SessionCompaction {
  id: string;
  sessionId: string;
  startSeq: number;
  endSeq: number;
  summaryMarkdown: string;
  tokensBefore: number;
  createdAt: string;
}

/** 模型上下文预设规格 */
export interface ModelContextPreset {
  id: string;
  name: string;
  category: string;
  windowTokens: number;
  recommendedLimit: number;
  desc: string;
}

/** 上下文硬截断提醒（原子轮次丢弃通知） */
export interface TruncationNotice {
  id: string;
  sessionId: string;
  droppedTurns: number;
  droppedMessages: number;
  droppedTokens: number;
  tokenLimit: number;
  estTokensBefore: number;
  estTokensAfter: number;
  firstPreview: string;
  createdAt: string;
}

/** 程序数据目录状态（后端 get_data_status） */
export interface DataStatus {
  /** 数据目录不可写，等待用户在界面中选择 */
  pending: boolean;
  /** 当前生效的数据目录（pending 时为 null） */
  dataDir: string | null;
  /** 默认存放位置（程序同级 data\） */
  defaultDir: string;
  defaultWritable: boolean;
  /** 是否使用了自定义目录 */
  isCustom: boolean;
  /** pending 时不可写目录的提示信息 */
  unwritablePath?: string | null;
}

/** 数据库体积与物理空间统计 */
export interface DbStats {
  pageSize: number;
  pageCount: number;
  freelistCount: number;
  fileSizeBytes: number;
  walSizeBytes: number;
}

/** 数据库优化收缩结果 */
export interface OptimizeResult {
  beforeBytes: number;
  afterBytes: number;
  freedBytes: number;
}

export const DRAFT_ID = "draft";

/** 解析全局默认能力模型中的主对话模型；未配置或失效时返回 null（不默认选中第一个模型） */
export function resolveActiveModel(settings: Settings): { provider: Provider; model: string } | null {
  if (!settings?.activeProviderId) return null;
  const provider = settings.providers?.find((p) => p.id === settings.activeProviderId);
  if (!provider) return null;
  const active = settings.activeModelId ?? settings.activeModel;
  if (!active || !(provider.models ?? []).includes(active)) return null;
  return { provider, model: active };
}

/**
 * 解析会话或草稿中实际生效的对话主模型（会话/草稿专属模型优先，未配置时回落至全局配置）
 */
export function resolveSessionActiveModel(
  settings: Settings,
  session?: { providerId?: string | null; modelId?: string | null; provider_id?: string | null; model_id?: string | null } | null,
  draft?: { providerId?: string | null; modelId?: string | null } | null
): { provider: Provider; model: string } | null {
  const pid = session?.providerId || session?.provider_id || draft?.providerId;
  const mid = session?.modelId || session?.model_id || draft?.modelId;

  if (pid && mid) {
    const p = settings.providers.find((item) => item.id === pid && (item.models ?? []).includes(mid));
    if (p) {
      return { provider: p, model: mid };
    }
  }

  // 回落全局默认模型
  return resolveActiveModel(settings);
}

/** 顶栏下拉项的复合值：厂商 id 与模型名拼合（厂商 id 为 base36，不含冒号） */
export const modelKey = (providerId: string, model: string) => `${providerId}:${model}`;

export function parseModelKey(key: string): { providerId: string; model: string } | null {
  const i = key.indexOf(":");
  if (i <= 0) return null;
  return { providerId: key.slice(0, i), model: key.slice(i + 1) };
}

export interface ModelContextPreset {
  id: string;
  name: string;
  category: string;
  windowTokens: number;
  recommendedLimit: number;
  desc: string;
}

export const MODEL_CONTEXT_PRESETS: ModelContextPreset[] = [
  // ================= 海外阵营 =================
  {
    id: "gpt-5-5",
    name: "OpenAI GPT-5.5",
    category: "海外阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "claude-opus-5",
    name: "Claude Opus 5",
    category: "海外阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "gemini-3-8-flash",
    name: "Google Gemini 3.8 Flash",
    category: "海外阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "openai-o1",
    name: "OpenAI o1 / o3 / o3-mini",
    category: "海外阵营",
    windowTokens: 200_000,
    recommendedLimit: 180_000,
    desc: "窗口 200K · 推荐安全上限 180,000",
  },
  {
    id: "claude-3-5",
    name: "Claude 3.5 / 3.7 Sonnet",
    category: "海外阵营",
    windowTokens: 200_000,
    recommendedLimit: 180_000,
    desc: "窗口 200K · 推荐安全上限 180,000",
  },
  {
    id: "gpt-4o",
    name: "GPT-4o / GPT-4o-mini",
    category: "海外阵营",
    windowTokens: 128_000,
    recommendedLimit: 110_000,
    desc: "窗口 128K · 推荐安全上限 110,000",
  },

  // ================= 国产阵营 =================
  {
    id: "deepseek-v4-flash",
    name: "DeepSeek-v4-flash",
    category: "国产阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "qwen-3-8-flash",
    name: "Qwen3.8-flash",
    category: "国产阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "glm-5-3-flash",
    name: "GLM-5.3-flash",
    category: "国产阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "kimi-1m",
    name: "Kimi / Moonshot (1M)",
    category: "国产阵营",
    windowTokens: 1_000_000,
    recommendedLimit: 800_000,
    desc: "窗口 1M (100万) · 推荐安全上限 800,000",
  },
  {
    id: "deepseek-128k",
    name: "DeepSeek V3 / R1 (128K 标准)",
    category: "国产阵营",
    windowTokens: 128_000,
    recommendedLimit: 110_000,
    desc: "窗口 128K · 推荐安全上限 110,000",
  },
  {
    id: "qwen-2-5",
    name: "通义千问 Qwen 2.5 / Plus (128K)",
    category: "国产阵营",
    windowTokens: 128_000,
    recommendedLimit: 110_000,
    desc: "窗口 128K · 推荐安全上限 110,000",
  },
  {
    id: "glm-4",
    name: "智谱 GLM-4 / Plus (128K)",
    category: "国产阵营",
    windowTokens: 128_000,
    recommendedLimit: 110_000,
    desc: "窗口 128K · 推荐安全上限 110,000",
  },
  {
    id: "deepseek-64k",
    name: "DeepSeek (64K 经典)",
    category: "国产阵营",
    windowTokens: 64_000,
    recommendedLimit: 56_000,
    desc: "窗口 64K · 推荐安全上限 56,000",
  },

  // ================= 本地模型 =================
  {
    id: "ollama-32k",
    name: "本地 32K (Ollama / Mistral)",
    category: "本地模型",
    windowTokens: 32_000,
    recommendedLimit: 28_000,
    desc: "窗口 32K · 推荐安全上限 28,000",
  },
  {
    id: "ollama-16k",
    name: "本地 16K (Ollama)",
    category: "本地模型",
    windowTokens: 16_000,
    recommendedLimit: 14_000,
    desc: "窗口 16K · 推荐安全上限 14,000",
  },
  {
    id: "ollama-8k",
    name: "本地 8K (Llama 8B 默认)",
    category: "本地模型",
    windowTokens: 8_192,
    recommendedLimit: 7_000,
    desc: "窗口 8K · 推荐安全上限 7,000",
  },
];

/** 根据模型名称启发式推断预设上下文上限 */
export function inferModelContextLimit(model: string): number {
  const lower = model.toLowerCase();
  // 优先检查显式上下文规格标识（避免被厂商名提前拦截，例如 deepseek-64k 或 deepseek-1m）
  if (lower.includes("2m") || lower.includes("2000k") || lower.includes("200w")) return 1_600_000;
  if (lower.includes("1m") || lower.includes("1000k") || lower.includes("100w")) return 800_000;
  if (lower.includes("500k")) return 400_000;
  if (lower.includes("200k")) return 180_000;
  if (lower.includes("128k")) return 110_000;
  if (lower.includes("64k")) return 56_000;
  if (lower.includes("32k")) return 28_000;
  if (lower.includes("16k")) return 14_000;
  if (lower.includes("8k")) return 7_000;

  // 海外阵营旗舰 1M 窗口
  if (lower.includes("gpt-5") || lower.includes("gpt5")) return 800_000;
  if (lower.includes("opus-5") || lower.includes("claude-5") || lower.includes("claude-opus-5")) return 800_000;
  if (lower.includes("gemini")) return 800_000;

  // 国产阵营旗舰 1M 窗口
  if (lower.includes("deepseek")) return 800_000;
  if (lower.includes("qwen-3") || lower.includes("qwen3")) return 800_000;
  if (lower.includes("glm-5") || lower.includes("glm5")) return 800_000;

  // 经典 / 前代主流模型
  if (lower.includes("claude")) return 180_000;
  if (lower.includes("o1") || lower.includes("o3")) return 180_000;
  if (lower.includes("gpt-4o") || lower.includes("gpt-4.5")) return 110_000;
  if (lower.includes("qwen") || lower.includes("千问")) {
    return lower.includes("long") ? 800_000 : 110_000;
  }
  if (lower.includes("glm")) {
    return lower.includes("long") ? 800_000 : 110_000;
  }
  if (lower.includes("kimi") || lower.includes("moonshot")) {
    return lower.includes("long") ? 800_000 : 180_000;
  }
  if (
    lower.includes("llama-3.1") ||
    lower.includes("llama-3.2") ||
    lower.includes("llama-3.3") ||
    lower.includes("mistral-large") ||
    lower.includes("codestral")
  ) {
    return 110_000;
  }
  return 64_000;
}

/**
 * 解析具体模型的生效上下文上限：
 * 1. 优先根据 `providerId:model` 查找精准配置
 * 2. 其次根据 `model` 查找全局模型配置
 * 3. 再次根据模型名关键字推断预设规格
 * 4. 最后回落至全局保底值 settings.contextTokenLimit
 */
export function resolveModelContextLimit(
  settings: Settings,
  providerId?: string | null,
  model?: string | null
): number {
  return resolveModelContextLimitExplained(settings, providerId, model).value;
}

/** 上下文上限来源层级（与后端 models::ContextLimitSource 严格一一对应） */
export type ContextLimitSource =
  | "provider_model"
  | "model"
  | "inferred"
  | "global_default";

export interface ContextLimitResolution {
  value: number;
  source: ContextLimitSource;
}

const CONTEXT_LIMIT_SOURCE_LABEL: Record<ContextLimitSource, string> = {
  provider_model: "厂商+模型精确配置",
  model: "模型配置表",
  inferred: "模型名启发式推断",
  global_default: "全局默认值",
};

/**
 * 与 resolveModelContextLimit 同源，但同时返回「值来自哪一层回落」。
 *
 * 动机：全局 contextTokenLimit（默认 28000）与模型表（如 800000）差距悬殊，
 * 只展示数字会让排障者误判「上下文被截断」。展示来源层级可直接消除误导。
 */
export function resolveModelContextLimitExplained(
  settings: Settings,
  providerId?: string | null,
  model?: string | null
): ContextLimitResolution {
  if (!model) {
    return { value: settings.contextTokenLimit || 64_000, source: "global_default" };
  }
  const limits = settings.modelContextLimits || {};
  if (providerId && limits[`${providerId}:${model}`] != null) {
    return { value: limits[`${providerId}:${model}`], source: "provider_model" };
  }
  if (limits[model] != null) {
    return { value: limits[model], source: "model" };
  }
  const inferred = inferModelContextLimit(model);
  if (inferred !== 64_000) {
    return { value: inferred, source: "inferred" };
  }
  return { value: settings.contextTokenLimit || 64_000, source: "global_default" };
}

/** 来源层级的中文说明（单一来源，避免各处硬编码文案漂移） */
export function contextLimitSourceLabel(source: ContextLimitSource): string {
  return CONTEXT_LIMIT_SOURCE_LABEL[source] ?? "未知来源";
}

/** 根据模型名称启发式推断默认能力（chat 对话、image_gen 生图、vision 视觉） */
export function inferDefaultModelCapabilities(model: string): string[] {
  const lower = model.toLowerCase();
  if (lower.includes("embedding") || lower.includes("rerank")) {
    return [];
  }
  const isImg =
    lower.includes("seedream") ||
    lower.includes("seedance") ||
    lower.includes("seed-edit") ||
    lower.includes("cogview") ||
    lower.includes("dall-e") ||
    lower.includes("dalle") ||
    lower.includes("flux") ||
    lower.includes("sdxl") ||
    lower.includes("stable-diffusion") ||
    lower.includes("wanx") ||
    lower.includes("kolors") ||
    lower.includes("t2i") ||
    lower.includes("imagen") ||
    lower.includes("image-gen") ||
    lower.includes("image_gen");
  if (isImg) {
    return ["image_gen"];
  }
  const isVis =
    lower.includes("vl") ||
    lower.includes("vision") ||
    lower.includes("4v") ||
    lower.includes("omni") ||
    lower.includes("gpt-4o") ||
    lower.includes("claude-3") ||
    lower.includes("gemini");
  if (isVis) {
    return ["chat", "vision"];
  }
  const isDec =
    lower.includes("decision") ||
    lower.includes("judge") ||
    lower.includes("systemone") ||
    lower.includes("noul") ||
    lower.includes("jev");
  if (isDec) {
    return ["decision"];
  }
  return ["chat"];
}

/**
 * 获取指定模型的能力列表：
 * 1. 优先根据 `providerId:model` 查找用户显式配置
 * 2. 其次根据 `model` 查找全局模型配置
 * 3. 缺省时通过模型名进行平滑推断
 */
export function resolveModelCapabilities(
  settings: Settings,
  providerId?: string | null,
  model?: string | null
): string[] {
  if (!model) return ["chat"];
  const caps = settings.modelCapabilities || {};
  if (providerId && caps[`${providerId}:${model}`] != null) {
    return caps[`${providerId}:${model}`];
  }
  if (caps[model] != null) {
    return caps[model];
  }
  return inferDefaultModelCapabilities(model);
}

/** 检查指定模型是否具备某项特定能力 */
export function hasModelCapability(
  settings: Settings,
  providerId: string | null | undefined,
  model: string | null | undefined,
  cap: string
): boolean {
  const list = resolveModelCapabilities(settings, providerId, model);
  return list.includes(cap);
}

export type ModelCapability = "chat" | "image_gen" | "vision" | "decision";

export interface ModelCapabilityMeta {
  id: ModelCapability;
  label: string;
  icon?: string;
  Icon: LucideIcon;
  description: string;
  badgeClass: string;
}

export const MODEL_CAPABILITY_METAS: Record<ModelCapability, ModelCapabilityMeta> = {
  chat: {
    id: "chat",
    label: "对话思考",
    Icon: MessageSquare,
    description: "驱动日常对话、任务规划、代码编写与执行逻辑推演",
    badgeClass: "bg-blue-500/15 text-blue-400 border-blue-500/30",
  },
  image_gen: {
    id: "image_gen",
    label: "图像生成",
    Icon: Palette,
    description: "驱动生图工具 (generate_image)，支持海报/图标/概念图生成",
    badgeClass: "bg-pink-500/15 text-pink-400 border-pink-500/30",
  },
  vision: {
    id: "vision",
    label: "视觉感知",
    Icon: Eye,
    description: "驱动图片多模态理解与视觉识别，支持分析用户截图与设计稿",
    badgeClass: "bg-purple-500/15 text-purple-400 border-purple-500/30",
  },
  decision: {
    id: "decision",
    label: "决策判断",
    Icon: Scale,
    description: "驱动逻辑二元判断、多选决断、量化评分与对话意图对齐门控",
    badgeClass: "bg-emerald-500/15 text-emerald-400 border-emerald-500/30",
  },
};

/** 解析当前全局生效的生图厂商 + 模型 */
export function resolveActiveImageModel(settings: Settings): { provider: Provider; model: string } | null {
  if (settings.activeImageProviderId && settings.activeImageModelId) {
    const p = settings.providers.find((item) => item.id === settings.activeImageProviderId);
    if (p && p.models.includes(settings.activeImageModelId)) {
      return { provider: p, model: settings.activeImageModelId };
    }
  }
  for (const p of settings.providers) {
    for (const m of p.models) {
      if (hasModelCapability(settings, p.id, m, "image_gen")) {
        return { provider: p, model: m };
      }
    }
  }
  return null;
}

/** 解析当前全局生效的视觉厂商 + 模型 */
export function resolveActiveVisionModel(settings: Settings): { provider: Provider; model: string } | null {
  if (settings.activeVisionProviderId && settings.activeVisionModelId) {
    const p = settings.providers.find((item) => item.id === settings.activeVisionProviderId);
    if (p && p.models.includes(settings.activeVisionModelId)) {
      return { provider: p, model: settings.activeVisionModelId };
    }
  }
  for (const p of settings.providers) {
    for (const m of p.models) {
      if (hasModelCapability(settings, p.id, m, "vision")) {
        return { provider: p, model: m };
      }
    }
  }
  return resolveActiveModel(settings);
}

/** 解析当前全局生效的决策厂商 + 模型 */
export function resolveActiveDecisionModel(settings: Settings): { provider: Provider; model: string } | null {
  if (settings.activeDecisionProviderId && settings.activeDecisionModelId) {
    const p = settings.providers.find((item) => item.id === settings.activeDecisionProviderId);
    if (p && p.models.includes(settings.activeDecisionModelId)) {
      return { provider: p, model: settings.activeDecisionModelId };
    }
  }
  // 未单独配置决策模型时，严格回落至当前主对话模型
  return resolveActiveModel(settings);
}

/** 预设角色的默认调度触发规则（主进程 System Prompt 注入使用） */
export function defaultDispatchRuleForRole(role: string): string {
  switch (role) {
    case "image_gen":
      return "当用户提出画图、生成图片、插图、海报、Logo、图标、配图制作等视觉生成需求时，必须优先委派本协作者。";
    case "frontend":
      return "当涉及 UI 界面设计、页面实现、组件重构、Vue/React 模板与 CSS 交互开发时，必须优先委派本协作者。";
    case "backend":
      return "当涉及服务端业务逻辑、API 接口、数据库 CRUD、后台架构开发时，必须优先委派本协作者。";
    case "pm":
      return "当涉及需求分析梳理、PRD 方案编写、功能边界与业务流程设计时，必须优先委派本协作者。";
    case "pmo":
      return "当涉及任务拆解(WBS)、里程碑节点排期、进度与风险追踪时，必须优先委派本协作者。";
    case "vision":
      return "当用户发送图片、截图、设计稿并要求视觉识别分析时，必须优先委派本协作者。";
    case "testing":
      return "当需要编写自动化测试用例、单元测试、执行回归测试与缺陷验证时，必须优先委派本协作者。";
    case "review":
      return "当需要对代码实现进行质量审查、重构优化与架构防劣化时，必须优先委派本协作者。";
    case "fullstack":
      return "当涉及端到端打通前后端完整功能链路开发时，必须优先委派本协作者。";
    default:
      return "当用户任务属于本协作者专业领域范围时，必须优先委派本协作者处理。";
  }
}


/** 将 token 数量格式化为易读的文本（如 56k, 180k, 1.2m） */
export function formatTokens(tokens: number): string {
  if (tokens >= 1_000_000) {
    const m = tokens / 1_000_000;
    return m % 1 === 0 ? `${m}M` : `${m.toFixed(1)}M`;
  }
  if (tokens >= 1_000) {
    const k = tokens / 1_000;
    return k % 1 === 0 ? `${k}k` : `${k.toFixed(1)}k`;
  }
  return String(tokens);
}

const IS_WIN = typeof navigator !== "undefined" && /win/i.test(navigator.platform);

/** 路径比较键：去掉尾部分隔符；Windows 下统一分隔符并忽略大小写（与后端 path_key 一致） */
function pathKey(p: string): string {
  const t = p.replace(/[\\/]+$/, "");
  return IS_WIN ? t.replace(/\\/g, "/").toLowerCase() : t;
}

/** 判断两个目录路径是否指向同一目录 */
export function samePath(a?: string | null, b?: string | null): boolean {
  if (!a || !b) return false;
  return pathKey(a) === pathKey(b);
}

/** 取路径最后一段非空目录名（后端自动建项目时的命名规则） */
export function dirName(p: string): string {
  const t = p.replace(/[\\/]+$/, "");
  const i = Math.max(t.lastIndexOf("/"), t.lastIndexOf("\\"));
  return (i >= 0 ? t.slice(i + 1) : t) || t;
}

/** 运行中的会话（全局查询结果项）：界面刷新后恢复运行状态用 */
export interface RunningSession {
  sessionId: string;
  runId: string;
}

export interface GrowthItem {
  id: string;
  projectId?: string | null;
  sessionId?: string | null;
  sessionTitle?: string | null;
  messageId?: string | null;
  runId?: string | null;
  triggerType: "user_rejection" | "self_healed" | "user_taught" | "manual" | string;
  triggerContext: string;
  reflectionThought: string;
  category: "command_rule" | "code_style" | "build_test" | "pitfall" | "workflow" | string;
  title: string;
  ruleContent: string;
  status: "proposed" | "accepted" | "rejected" | "disabled" | string;
  appliedCount: number;
  createdAt: string;
  updatedAt: string;
}

export interface SkillItem {
  name: string;
  description: string;
  scriptType: "bat" | "ps1" | "sh" | "py" | "js" | string;
  path: string;
  content: string;
  updatedAt: string;
}

export interface ProjectSopInfo {
  projectId: string;
  projectName: string;
  sopVerifyCmd: string;
  sopEnabled: boolean;
  detectedStack: string;
  detectedDefaultCmd: string;
}

export interface SopStatusEvent {
  sessionId: string;
  status: "checking" | "passed" | "failed" | "error";
  command: string;
  output?: string;
}

export interface ToolRetryGuidanceEvent {
  sessionId: string;
  toolName: string;
  attempt?: number;
  maxRetries?: number;
  status?: "retrying" | "success" | "failed";
  error?: string;
  message?: string;
}

export interface ToolRetryStatus {
  toolName: string;
  attempt: number;
  maxRetries: number;
  status: "retrying" | "success" | "failed" | "cancelled";
  error?: string;
  message?: string;
  dismissed?: boolean;
}

// ---------- Token 消耗统计 ----------

export interface TokenStatsSummary {
  totalPromptTokens: number;
  totalCompletionTokens: number;
  totalTokens: number;
  totalCachedTokens?: number;
  overallCacheHitRate?: number;
  todayPromptTokens: number;
  todayCompletionTokens: number;
  todayTokens: number;
  todayCachedTokens?: number;
  todayCacheHitRate?: number;
  totalSessions: number;
  totalMessages: number;
}

export interface ProjectTokenStats {
  projectId?: string | null;
  projectName: string;
  projectPath?: string | null;
  promptTokens: number;
  completionTokens: number;
  totalTokens: number;
  cachedTokens?: number;
  cacheHitRate?: number;
  sessionCount: number;
  messageCount: number;
  lastUsedAt?: string | null;
}

export interface DailyTokenStats {
  date: string; // YYYY-MM-DD
  promptTokens: number;
  completionTokens: number;
  totalTokens: number;
  cachedTokens?: number;
  cacheHitRate?: number;
  messageCount: number;
}

export interface SessionTokenStats {
  sessionId: string;
  title: string;
  projectId?: string | null;
  projectName?: string | null;
  promptTokens: number;
  completionTokens: number;
  totalTokens: number;
  cachedTokens?: number;
  cacheHitRate?: number;
  messageCount: number;
  lastMessageAt?: string | null;
}

export interface TokenStatsReport {
  summary: TokenStatsSummary;
  byProject: ProjectTokenStats[];
  byTime: DailyTokenStats[];
  bySession: SessionTokenStats[];
}

export type StepPhase =
  | { type: "idle" }
  | { type: "connecting" }
  | { type: "thinking"; reasoning: string }
  | { type: "tool_preparing"; callId?: string; call_id?: string; toolName?: string; tool_name?: string; partialArgs?: string; partial_args?: string; bytesReceived?: number; bytes_received?: number }
  | { type: "tool_executing"; callId?: string; call_id?: string; toolName?: string; tool_name?: string; eventId?: string; event_id?: string }
  | { type: "delivering"; content: string };

export interface ActiveStepState {
  sessionId: string;
  runId: string;
  stepIndex: number;
  messageId: string;
  seq?: number;
  phase: StepPhase;
  updatedAtMs: number;
}

export interface SessionActiveState {
  sessionId: string;
  isRunning: boolean;
  activeRunId: string | null;
  currentMessageId: string | null;
  streamingContent: string;
  streamingReasoning: string;
  activeToolEvents: ToolEvent[];
  pendingApproval: ApprovalReq | null;
  pendingCompaction: CompactionReq | null;
  activeStep?: ActiveStepState | null;
}

// ---------- 文件与变更查看器类型 ----------

export interface FileTextContent {
  path: string;
  name: string;
  content: string;
  sizeBytes: number;
  linesCount: number;
  isBinary: boolean;
  isTruncated: boolean;
  language: string;
}

export type ViewerTabType = "file" | "plan" | "diff" | "image";

export interface BaseViewerTab {
  id: string;
  type: ViewerTabType;
  title: string;
  subtitle?: string;
  workspacePath?: string;
  pinned?: boolean;
  reloadNonce?: number;
}

export interface FileViewerTab extends BaseViewerTab {
  type: "file";
  path: string;
  highlightLine?: number;
  highlightRange?: { start: number; end?: number };
  sessionId?: string;
}

export interface ImageViewerTab extends BaseViewerTab {
  type: "image";
  path: string;
}

export interface PlanViewerTab extends BaseViewerTab {
  type: "plan";
  planId?: string;
  sessionId?: string;
  filename?: string;
}

export interface DiffViewerTab extends BaseViewerTab {
  type: "diff";
  diffSource: "temp" | "git" | "custom";
  path: string;
  projectKey?: string;
  sessionId?: string;
  oldContent?: string;
  newContent?: string;
  defaultMode?: "unified" | "split";
}

export type ViewerTabItem = FileViewerTab | PlanViewerTab | DiffViewerTab | ImageViewerTab;

export interface FileOutlineItem {
  line: number;
  symbol: string;
  kind: string;
}

// ==================== 长任务（Long-Running Task）类型定义 ====================

export type LongTaskStatus =
  | "planning"
  | "running"
  | "waiting_subagents"
  | "paused"
  | "interrupted"
  | "waiting_approval"
  | "completed"
  | "failed"
  | "cancelled"
  | string;

export interface SubagentsWaitHeartbeat {
  parentSessionId: string;
  total: number;
  running: number;
  completed: number;
  elapsedSecs: number;
  timeoutSecs: number;
}

export interface TaskSubItem {
  id: string;
  index: number;
  title: string;
  description?: string | null;
  status: "pending" | "in_progress" | "verifying" | "completed" | "failed" | "skipped" | string;
  summary?: string | null;
  error?: string | null;
  verifyCommand?: string | null;
  verifyOutput?: string | null;
  wave?: number;
  scopePath?: string | null;
}

/** 会话运行取证结论（后端 diag::Finding 的前端映射） */
export interface DiagnosisFinding {
  title: string;
  detail: string;
  /** 可信度：直接证据 / 综合推断 */
  confidence: string;
  /** 关联证据记录 id，可回查原始 detail */
  evidenceIds: number[];
  suggestion: string;
}

/** 一条原始诊断事件 */
export interface DiagnosisEvent {
  id: number;
  kind: string;
  severity: string;
  runId: string | null;
  createdAt: string;
  detail: unknown;
}

/** diagnose_session 返回体 */
export interface SessionDiagnosis {
  sessionId: string;
  eventCount: number;
  findings: DiagnosisFinding[];
  /** 可整段复制的完整 markdown 报告 */
  markdown: string;
  events: DiagnosisEvent[];
}

export interface LongTask {
  id: string;
  sessionId: string;
  workspacePath: string;
  goal: string;
  status: LongTaskStatus;
  currentSubtaskIndex: number;
  subtasks: TaskSubItem[];
  maxBudgetTokens?: number | null;
  totalTokensUsed: number;
  cachedTokensUsed?: number;
  cacheHitRate?: number;
  promptTokensUsed?: number;
  completionTokensUsed?: number;
  currentStep: number;
  maxSteps: number;
  createdAt: string;
  updatedAt: string;
}

export interface TaskCheckpoint {
  id: string;
  taskId: string;
  stepNumber: number;
  subtaskId?: string | null;
  status: string;
  summary: string;
  workingMemory: string;
  gitCommitHash?: string | null;
  createdAt: string;
}

export interface PathInspectResult {
  exists: boolean;
  isDir: boolean;
  isFile: boolean;
  absPath: string;
  fileName: string;
}

export interface InteractiveElement {
  ref_id: string;
  tag: string;
  type?: string;
  name?: string;
  placeholder?: string;
  text?: string;
  value?: string;
  href?: string;
}

/**
 * 点击网页快照后回传的焦点元素信息（2026-12-02 聚焦语义重构）。
 *
 * 面板视窗是静态截图，用户在截图上点中网页输入框后，
 * 前端依据 `editable` + `source` 决定是否把键盘焦点自动切到面板的文本输入框。
 *
 * `source` 是本次重构的关键：区分「浏览器原生聚焦」与「脚本精确兜底聚焦」，
 * 让前端能判断该事实是否可信。旧实现只返回 editable，导致
 * 「兜底脚本误聚焦第一个输入框」被当作「用户点了输入框」。
 *
 * - `native`：浏览器原生聚焦（点击真实输入框，HTML 规范行为）—— 可信
 * - `fallback`：精确兜底聚焦（pointer-events:none 场景）—— 可信
 * - `none`：无可用输入焦点 —— 前端应释放面板输入框焦点
 *
 * 已知限制：跨 iframe 场景下只能拿到 IFRAME 元素本身，`editable` 会是 false。
 */
export interface FocusedElementInfo {
  editable: boolean;
  source?: "native" | "fallback" | "none" | null;
  tag?: string | null;
  type?: string | null;
  placeholder?: string | null;
  value?: string | null;
  readOnly?: boolean | null;
  name?: string | null;
  /** elementFromPoint 直接命中的元素本身是否可输入（排障用） */
  hitEditable?: boolean | null;
}

/** `browser_user_interact` 命令的结构化返回 */
export interface BrowserInteractResult {
  clicked?: boolean;
  typed?: boolean;
  focus?: FocusedElementInfo | null;
  /** 按键穿透：本次成功派发进网页的按键名（2026-12-02） */
  keySent?: string | null;
  /** 一次性清空网页聚焦输入框是否成功（2026-12-02） */
  cleared?: boolean | null;
}

// ==================== 浏览器调试日志（Browser Journal） ====================

/** 事件种类：Agent 工具调用入参 / Agent 实际拿到的原文 / 浏览器侧快照 / 人工接管 / CDP 层 */
export type JournalKind =
  | "agent_tool_call"
  | "agent_tool_result"
  | "snapshot"
  | "user_action"
  | "cdp";

/** 列表级摘要：仅元数据 + 首行标题，不含详细内容 */
export interface JournalSummary {
  id: number;
  seq: number;
  ts: string;
  turn?: string | null;
  kind: string;
  actor: string;
  tool: string;
  ok: boolean;
  dur_ms: number;
  orig_chars: number;
  truncated: boolean;
  title: string;
}

/** 单条事件完整内容（点击详情时才加载） */
export interface JournalEvent extends JournalSummary {
  event?: string | null;
  kept_chars: number;
  text_file?: string | null;
  text: string;
  payload?: unknown;
  artifact?: string | null;
}

/** 分页查询入参 */
export interface JournalQuery {
  cursor?: string | null;
  limit?: number;
  dir?: "back" | "fwd";
  keyword?: string | null;
  kinds?: string[] | null;
  after_id?: number | null;
}

/** 分页查询结果 */
export interface JournalPage {
  items: JournalSummary[];
  next_cursor: string | null;
  prev_cursor: string | null;
  total: number;
  active_file: string;
  rotated: boolean;
  note?: string | null;
}

/** 调试日志运行状态与统计 */
export interface JournalStats {
  enabled: boolean;
  total: number;
  by_kind: Record<string, number>;
  bytes: number;
  active_file: string;
  rotated_files: string[];
  dir: string;
}

export type PageHealthState =
  | { type: "Ready" }
  | { type: "Unauthenticated"; payload: { current_url: string; reason: string } }
  | { type: "ActionBlocked"; payload: { title: string; description: string } }
  | { type: "Error"; payload: { code?: number; message: string } };

export interface ViewportInfo {
  scroll_x: number;
  scroll_y: number;
  viewport_width: number;
  viewport_height: number;
  total_width: number;
  total_height: number;
  current_page: number;
  total_pages: number;
  has_more_down: boolean;
  has_more_up: boolean;
}

export interface BrowserDebugState {
  url: string;
  title: string;
  viewport?: ViewportInfo;
  hidden_elements_count?: number;
  elements: InteractiveElement[];
  console_errors: string[];
  network_errors: string[];
  tables?: string[];
  notices?: string[];
  page_state?: PageHealthState;
  /**
   * 【2026-12-14 新增】被自动取消的 JS 原生弹窗（alert / confirm / prompt / beforeunload）。
   *
   * 后端「取后即清」，所以这里出现即代表「刚刚发生过一次」。面板据此提示用户
   * 「页面弹了确认框但被自动按取消处理」—— 否则用户会看到操作没生效却不知为何。
   */
  js_dialogs?: string[];
}

/**
 * 浏览器调试面板「非激活会话」的冻结快照。
 *
 * 设计背景（2026-12-03 多会话 tab 改造）：
 * 面板采用「单活刷新」策略 —— 只有当前激活 tab 会跑 2.5s 轮询，
 * 非激活 tab 一律不发起任何 IPC。为了让切回时无需白屏等待，
 * 在被切走的那一刻把当时的视图状态冻结进本结构，切回先渲染旧快照再静默拉新。
 *
 * 注意：本结构**不持久化**（screenshotUrl 是 base64 大字符串，写 localStorage 会撑爆配额）。
 */
export interface BrowserPanelSnapshot {
  debugState: BrowserDebugState | null;
  screenshotUrl: string | null;
  /** Ctrl+拖动平移截图的滚动位置，切回时恢复 */
  scrollPos: { x: number; y: number };
  /** 地址栏里未提交的 URL 草稿 */
  manualUrl: string;
  /** 冻结时刻，用于展示「快照时间」提示 */
  capturedAt: number;
}

export interface McpServerConfig {
  id: string;
  name: string;
  command: string;
  args: string[];
  env: Record<string, string>;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface McpToolDefinition {
  name: string;
  description?: string;
  inputSchema: any;
}






