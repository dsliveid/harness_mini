import { useState, useMemo, useEffect, useRef, memo } from "react";
import { ipc } from "../ipc";
import { useStore } from "../store";
import type { ToolEvent, Settings, Session } from "../types";
import { resolveActiveModel, resolveActiveImageModel, resolveActiveVisionModel, resolveActiveDecisionModel, hasModelCapability } from "../types";
import { Markdown } from "./Markdown";
import { SubprocessBranchTree } from "./SubprocessBranchTree";
import { SafeImage } from "./SafeImage";
import { AuthCard } from "./AuthCard";
import {
  FileText,
  FileEdit,
  Terminal,
  Folder,
  Search,
  CheckSquare,
  GitCompare,
  GitMerge,
  Wrench,
  CheckCircle2,
  Loader2,
  Circle,
  ChevronRight,
  ShieldAlert,
  Zap,
  Copy,
  Check,
  Cpu,
  Users,
  Image,
  ZoomIn,
  Link2,
  Sparkles,
  BookOpen,
  Lightbulb,
  Server,
  Eye,
  Clock,
} from "./Icons";
import { formatClock, formatDuration, useElapsedMs } from "../utils/duration";

function statusBadge(status: string, revertedAt?: string | null, elapsedMs?: number | null) {
  if (revertedAt) {
    return <span className="text-[11px] px-2 py-0.5 rounded-full bg-amber-500/15 text-amber-400 border border-amber-500/30 font-medium">已撤回</span>;
  }
  switch (status) {
    case "pending_approval":
      return <span className="text-[11px] px-2 py-0.5 rounded-full bg-amber-500/15 text-amber-400 border border-amber-500/30 font-medium">待审批</span>;
    case "running":
      // 实时耗时直接内联到状态徽标里：即便卡片收起，也能看到命令已跑了多久
      return (
        <span className="text-[11px] px-2 py-0.5 rounded-full bg-blue-500/15 text-blue-400 border border-blue-500/30 animate-pulse font-medium inline-flex items-center gap-1">
          <span>执行中</span>
          {elapsedMs != null && elapsedMs > 0 && (
            <span className="font-mono tabular-nums">{formatClock(elapsedMs)}</span>
          )}
        </span>
      );
    case "success":
      return (
        <span className="text-[11px] px-2 py-0.5 rounded-full bg-green-500/15 text-green-400 border border-green-500/30">
          {elapsedMs != null && elapsedMs > 0 ? `完成 · ${formatDuration(elapsedMs)}` : "完成"}
        </span>
      );
    case "failed":
      return <span className="text-[11px] px-2 py-0.5 rounded-full bg-red-500/15 text-red-400 border border-red-500/30">失败</span>;
    case "denied":
      return <span className="text-[11px] px-2 py-0.5 rounded-full bg-zinc-500/20 text-zinc-400 border border-zinc-500/30">已拒绝</span>;
    case "timeout":
      return <span className="text-[11px] px-2 py-0.5 rounded-full bg-red-500/15 text-red-400 border border-red-500/30">超时</span>;
    default:
      return <span className="text-[11px] px-2 py-0.5 rounded-full bg-panel3 text-inkdim">{status}</span>;
  }
}

function toolCategoryBadge(name: string) {
  if (name.startsWith("temp_")) {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-amber-500/10 text-amber-400 border border-amber-500/20 shrink-0">
        临时空间
      </span>
    );
  }
  if (name === "generate_image") {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-pink-500/10 text-pink-400 border border-pink-500/20 shrink-0">
        多模态生图
      </span>
    );
  }
  if (name === "recognize_image") {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-cyan-500/10 text-cyan-400 border border-cyan-500/20 shrink-0">
        多模态视觉
      </span>
    );
  }
  if (["list_skills", "save_skill", "run_skill"].includes(name)) {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-purple-500/10 text-purple-400 border border-purple-500/20 shrink-0">
        自演化
      </span>
    );
  }
  if (["create_plan", "update_plan", "switch_plan", "read_plan", "list_plans"].includes(name)) {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-emerald-500/10 text-emerald-400 border border-emerald-500/20 shrink-0">
        任务计划
      </span>
    );
  }
  if (["record_memory", "read_memory"].includes(name)) {
    return (
      <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-teal-500/10 text-teal-300 border border-teal-500/20 shrink-0">
        长期记忆
      </span>
    );
  }
  return (
    <span className="text-[10px] px-1.5 py-[0.5px] rounded bg-blue-500/10 text-blue-400 border border-blue-500/20 shrink-0">
      内置
    </span>
  );
}

function ToolIcon({ name }: { name: string }) {
  switch (name) {
    case "read_file":
      return <FileText size={14} className="text-blue-400 shrink-0" />;
    case "write_file":
    case "edit_file":
      return <FileEdit size={14} className="text-amber-400 shrink-0" />;
    case "run_command":
      return <Terminal size={14} className="text-emerald-400 shrink-0" />;
    case "list_dir":
    case "glob":
      return <Folder size={14} className="text-cyan-400 shrink-0" />;
    case "grep":
      return <Search size={14} className="text-indigo-400 shrink-0" />;
    case "todo":
      return <CheckSquare size={14} className="text-purple-400 shrink-0" />;
    case "create_plan":
    case "update_plan":
    case "switch_plan":
    case "read_plan":
    case "list_plans":
      return <CheckSquare size={14} className="text-emerald-400 shrink-0" />;
    case "record_memory":
    case "read_memory":
      return <BookOpen size={14} className="text-teal-400 shrink-0" />;
    case "generate_image":
      return <Image size={14} className="text-pink-400 shrink-0" />;
    case "recognize_image":
      return <Eye size={14} className="text-cyan-400 shrink-0" />;
    case "list_skills":
    case "save_skill":
    case "run_skill":
      return <Zap size={14} className="text-purple-400 shrink-0" />;
    case "temp_status":
    case "temp_changes":
    case "temp_diff":
      return <GitCompare size={14} className="text-amber-400 shrink-0" />;
    case "temp_merge":
      return <GitMerge size={14} className="text-green-400 shrink-0" />;
    case "spawn_subprocess":
    case "spawn_subagent":
    case "stop_subprocess":
    case "stop_subagent":
      return <Cpu size={14} className="text-indigo-400 shrink-0" />;
    case "dispatch_collaborator":
    case "wait_collaborators":
    case "get_collaborators":
      return <Users size={14} className="text-accent shrink-0" />;
    case "judge_decision":
    case "choice_decision":
    case "score_decision":
      return <Zap size={14} className="text-amber-400 shrink-0" />;
    default:
      return <Wrench size={14} className="text-inkdim shrink-0" />;
  }
}

function paramTitle(ev: ToolEvent): string {
  const p = ev.params ?? {};
  switch (ev.toolName) {
    case "judge_decision":
      return `【判断】${p.statement ?? p.state ?? p.instruction ?? ""}`;
    case "choice_decision":
      return `【选择】${p.question ?? p.instruction ?? p.state ?? ""}`;
    case "score_decision":
      return `【意图质检】${p.understanding ?? p.target ?? p.state ?? p.instruction ?? ""}`;
    case "run_command":
      return String(p.command ?? "");
    case "glob":
    case "grep":
      return `${p.pattern ?? ""}${p.path ? `（${p.path}）` : ""}`;
    case "todo":
      return "任务清单";
    case "generate_image":
      return String(p.prompt ?? "");
    case "recognize_image":
      return `${p.path ?? ""}${p.prompt ? `（${p.prompt}）` : ""}`;
    case "run_skill":
    case "save_skill":
      return String(p.name ?? "");
    case "list_skills":
      return "技能工具库";
    case "create_plan":
      return String(p.title ?? "创建任务方案");
    case "update_plan":
      return `${p.status === "completed" ? "【已结案】" : ""}${p.reason ?? "更新任务计划"}`;
    case "switch_plan":
      return `激活计划 [${p.plan_id ?? ""}]`;
    case "read_plan":
      return String(p.plan_id ?? "当前活动计划");
    case "list_plans":
      return "项目计划清单";
    case "record_memory":
      return `${p.category ? `[${p.category}] ` : ""}${p.title ?? "沉淀记忆"}`;
    case "read_memory":
      return p.topic ? `主题: ${p.topic}` : "记忆总览清单";
    case "spawn_subprocess":
    case "spawn_subagent":
      return `${p.role ? `[${p.role}] ` : ""}${p.title ?? p.task ?? "派生子进程"}`;
    case "wait_subprocesses":
    case "wait_subagents":
      return "等待子进程完成汇聚";
    case "dispatch_collaborator":
      return `${p.collaborator_id ? `[${p.collaborator_id}] ` : ""}${p.task ?? ""}`;
    case "wait_collaborators":
      return "等待目标协作者汇报产出";
    case "get_collaborators":
      return "查询项目可用协作者名录";
    default:
      return String(p.path ?? "");
  }
}

const TOOL_LABELS: Record<string, string> = {
  judge_decision: "判断决策",
  choice_decision: "选择决策",
  score_decision: "意图质检",
  read_file: "读取文件",
  list_dir: "列出目录",
  glob: "查找文件",
  grep: "搜索内容",
  write_file: "写入文件",
  edit_file: "编辑文件",
  run_command: "执行命令",
  todo: "任务清单",
  create_plan: "创建计划",
  update_plan: "更新计划",
  switch_plan: "切换计划",
  read_plan: "查阅计划",
  list_plans: "计划清单",
  record_memory: "沉淀记忆",
  read_memory: "查阅记忆",
  generate_image: "生成图片",
  recognize_image: "识别图片",
  list_skills: "查询技能库",
  save_skill: "固化项目技能",
  run_skill: "执行项目技能",
  temp_status: "临时空间状态",
  temp_changes: "临时空间变更",
  temp_diff: "临时空间 diff",
  temp_snapshot: "保存备份快照",
  temp_restore: "临时空间恢复",
  temp_merge: "合并到原目录",
  spawn_subprocess: "派生子进程",
  spawn_subagent: "派生子进程",
  wait_subprocesses: "等待子进程汇聚",
  wait_subagents: "等待子进程",
  stop_subprocess: "停止子进程",
  stop_subagent: "停止子进程",
  dispatch_collaborator: "委派协作者任务",
  wait_collaborators: "等待协作者汇报",
  get_collaborators: "查询项目协作者",
};

/**
 * 从生图/识图工具执行文本中解析实际执行的厂商与模型
 * 支持：
 * - 成功产物：`- 厂商/模型: `OpenAI/dall-e-3`` 或 `- 厂商/模型: `SiliconFlow/black-forest-labs/FLUX.1-schnell``
 * - 错误前缀：`[厂商: OpenAI / 模型: dall-e-3]` 或 `[厂商: SiliconFlow / 模型: black-forest-labs/FLUX.1-schnell]`
 * - 独立标记：`- 厂商: xxx` 与 `- 使用模型: yyy`
 */
export function parseProviderAndModelFromText(text?: string | null): { provider?: string; model?: string } | null {
  if (!text) return null;

  // 1. 匹配 `- 厂商/模型: `provider/model`` (贪婪匹配到闭合反引号或行尾，且兼容模型名中包含 / 的情况)
  const combinedMatch = text.match(/厂商\/模型:\s*`?([^`\r\n]+)`?/);
  if (combinedMatch) {
    const raw = combinedMatch[1].trim();
    const slashIdx = raw.indexOf("/");
    if (slashIdx !== -1) {
      const provider = raw.slice(0, slashIdx).trim();
      const model = raw.slice(slashIdx + 1).trim();
      if (provider || model) {
        return { provider: provider || undefined, model: model || undefined };
      }
    }
  }

  // 2. 匹配 `[厂商: xxx / 模型: yyy]` (模型名可包含 / 直到 ])
  const errMatch = text.match(/\[厂商:\s*([^/\]]+?)\s*\/\s*模型:\s*([^\]]+?)\s*\]/);
  if (errMatch) {
    const provider = errMatch[1].trim();
    const model = errMatch[2].trim();
    if (provider || model) {
      return { provider: provider || undefined, model: model || undefined };
    }
  }

  // 3. 独立字段回退匹配
  const providerMatch = text.match(/厂商:\s*`?([^`\r\n]+)`?/);
  const modelMatch = text.match(/使用模型:\s*`?([^`\r\n]+)`?/);
  const provider = providerMatch ? providerMatch[1].trim() : undefined;
  const model = modelMatch ? modelMatch[1].trim() : undefined;
  if (provider || model) {
    return { provider, model };
  }

  return null;
}

/**
 * 提取生图、识图与决策工具实际调用的模型与厂商信息
 * 1. 优先从工具执行结果 (resultText / JSON) 中提取实际调用厂商与模型
 * 2. 失败时从后端注入的错误前缀 [厂商: xxx / 模型: yyy] 提取
 * 3. 正在执行中或未产生产物时，回退到当前会话专属配置或全局生效配置进行精准推算
 */
export function extractToolModelInfo(
  ev: ToolEvent,
  settings?: Settings,
  session?: Session | null
): { provider?: string; model?: string } | null {
  const isImageTool = ev.toolName === "generate_image";
  const isVisionTool = ev.toolName === "recognize_image";
  const isDecisionTool = ["judge_decision", "choice_decision", "score_decision"].includes(ev.toolName);
  if (!isImageTool && !isVisionTool && !isDecisionTool) return null;

  // 1. 优先尝试从 ev.resultText 中提取实际执行返回的厂商与模型（最准确）
  if (ev.resultText) {
    if (isImageTool || isVisionTool) {
      const parsed = parseProviderAndModelFromText(ev.resultText);
      if (parsed) {
        return parsed;
      }
    } else if (isDecisionTool) {
      try {
        const parsed = JSON.parse(ev.resultText);
        if (parsed && typeof parsed === "object") {
          const provider = typeof parsed.provider === "string" ? parsed.provider.trim() : undefined;
          const model = typeof parsed.model === "string" ? parsed.model.trim() : undefined;
          if (provider || model) {
            return { provider, model };
          }
        }
      } catch {
        // 非有效 JSON，检查是否有注入的错误前缀
      }
      const errMatch = ev.resultText.match(/\[厂商:\s*([^/\]]+?)\s*\/\s*模型:\s*([^/\]]+?)\s*\]/);
      if (errMatch) {
        return { provider: errMatch[1].trim(), model: errMatch[2].trim() };
      }
    }
  }

  // 2. 如果未从 resultText 提取到（如 running、pending_approval 等状态），根据配置推算
  if (!settings) return null;

  if (isImageTool) {
    if (ev.params?.model) {
      const reqM = String(ev.params.model).trim();
      const p = settings.providers?.find((item) => item.models?.includes(reqM));
      return { provider: p?.name || p?.id, model: reqM };
    }
    const sessPid = session?.imageProviderId || session?.image_provider_id;
    const sessMid = session?.imageModelId || session?.image_model_id;
    if (sessPid && sessMid) {
      const p = settings.providers?.find((item) => item.id === sessPid);
      return { provider: p?.name || sessPid, model: sessMid };
    }
    const activeImg = resolveActiveImageModel(settings);
    if (activeImg) {
      return { provider: activeImg.provider.name || activeImg.provider.id, model: activeImg.model };
    }
    const mainPid = session?.providerId || session?.provider_id;
    const mainMid = session?.modelId || session?.model_id;
    if (mainPid && mainMid && hasModelCapability(settings, mainPid, mainMid, "image_gen")) {
      const p = settings.providers?.find((item) => item.id === mainPid);
      return { provider: p?.name || mainPid, model: mainMid };
    }
  } else if (isVisionTool) {
    if (ev.params?.model) {
      const reqM = String(ev.params.model).trim();
      const p = settings.providers?.find((item) => item.models?.includes(reqM));
      return { provider: p?.name || p?.id, model: reqM };
    }
    const sessPid = session?.visionProviderId || session?.vision_provider_id;
    const sessMid = session?.visionModelId || session?.vision_model_id;
    if (sessPid && sessMid) {
      const p = settings.providers?.find((item) => item.id === sessPid);
      return { provider: p?.name || sessPid, model: sessMid };
    }
    const activeVis = resolveActiveVisionModel(settings);
    if (activeVis) {
      return { provider: activeVis.provider.name || activeVis.provider.id, model: activeVis.model };
    }
    const mainPid = session?.providerId || session?.provider_id;
    const mainMid = session?.modelId || session?.model_id;
    if (mainPid && mainMid && hasModelCapability(settings, mainPid, mainMid, "vision")) {
      const p = settings.providers?.find((item) => item.id === mainPid);
      return { provider: p?.name || mainPid, model: mainMid };
    }
    const activeMain = resolveActiveModel(settings);
    if (activeMain && hasModelCapability(settings, activeMain.provider.id, activeMain.model, "vision")) {
      return { provider: activeMain.provider.name || activeMain.provider.id, model: activeMain.model };
    }
  } else if (isDecisionTool) {
    if (ev.params?.model) {
      const reqM = String(ev.params.model).trim();
      const p = settings.providers?.find((item) => item.models?.includes(reqM));
      return { provider: p?.name || p?.id, model: reqM };
    }
    const sessPid = session?.decisionProviderId || session?.decision_provider_id;
    const sessMid = session?.decisionModelId || session?.decision_model_id;
    if (sessPid && sessMid) {
      const p = settings.providers?.find((item) => item.id === sessPid);
      return { provider: p?.name || sessPid, model: sessMid };
    }
    const activeDec = resolveActiveDecisionModel(settings);
    if (activeDec) {
      return { provider: activeDec.provider.name || activeDec.provider.id, model: activeDec.model };
    }
    const mainPid = session?.providerId || session?.provider_id;
    const mainMid = session?.modelId || session?.model_id;
    if (mainPid && mainMid && hasModelCapability(settings, mainPid, mainMid, "decision")) {
      const p = settings.providers?.find((item) => item.id === mainPid);
      return { provider: p?.name || mainPid, model: mainMid };
    }
  }

  return null;
}

function PlanCardView({
  ev,
  onOpenPlan,
  planFilePath,
}: {
  ev: ToolEvent;
  onOpenPlan?: (e: React.MouseEvent) => void;
  planFilePath?: string | null;
}) {
  const p = ev.params || {};
  const isCreate = ev.toolName === "create_plan";
  const isUpdate = ev.toolName === "update_plan";
  const isSwitch = ev.toolName === "switch_plan";

  if (ev.status === "failed" || ev.status === "denied" || ev.status === "timeout") {
    return (
      <div className="mt-2 text-[12px] bg-red-500/10 border border-red-500/30 rounded-lg p-2.5 text-red-300 space-y-1">
        <div className="font-medium flex items-center gap-1.5 text-red-400">
          <ShieldAlert size={14} />
          <span>计划操作未完成 ({ev.status})</span>
        </div>
        <div className="text-[11.5px] font-mono whitespace-pre-wrap text-red-300/90 max-h-32 overflow-y-auto">
          {ev.resultText || "执行失败"}
        </div>
      </div>
    );
  }

  return (
    <div className="mt-2 text-[12px] bg-panel3/30 border border-edge/60 rounded-lg p-2.5 space-y-1.5">
      {isCreate && (
        <>
          <div className="flex items-center gap-2">
            <span className="font-semibold text-emerald-400">{p.title || "任务计划"}</span>
            <span className="text-[10px] px-1.5 py-0.5 rounded bg-emerald-500/10 text-emerald-300 border border-emerald-500/20 font-mono">
              v1 (执行中)
            </span>
          </div>
          {p.goals && (
            <div className="text-ink text-[11.5px] leading-relaxed">
              <span className="text-inkdim font-medium">目标：</span>{p.goals}
            </div>
          )}
          {p.architecture && (
            <div className="text-ink text-[11.5px] leading-relaxed">
              <span className="text-inkdim font-medium">方案：</span>{p.architecture}
            </div>
          )}
          {Array.isArray(p.steps) && p.steps.length > 0 && (
            <div className="mt-1 pt-1.5 border-t border-edge/40 space-y-1">
              <div className="text-[11px] font-medium text-inkdim">分步实施清单 ({p.steps.length} 步)：</div>
              <div className="space-y-0.5">
                {p.steps.map((s: string, idx: number) => (
                  <div key={idx} className="flex items-start gap-1.5 text-ink text-[11.5px]">
                    <Circle size={12} className="text-inkdim/60 shrink-0 mt-0.5" />
                    <span>{s}</span>
                  </div>
                ))}
              </div>
            </div>
          )}

          {/* 方案文档落盘状态与快捷操作条 */}
          <div className="mt-2 pt-2 border-t border-edge/40 flex items-center justify-between gap-2 flex-wrap text-[11.5px]">
            <div className="flex items-center gap-1.5 text-inkdim font-mono text-[11px] truncate max-w-[260px]">
              {planFilePath ? (
                <span title={planFilePath} className="truncate text-emerald-400/90 font-mono inline-flex items-center gap-1">
                  <FileText size={12} className="shrink-0" />
                  <span className="truncate">{planFilePath}</span>
                </span>
              ) : ev.status === "running" ? (
                <span className="text-amber-400/90 animate-pulse font-sans inline-flex items-center gap-1">
                  <Loader2 size={12} className="animate-spin shrink-0" />
                  <span>方案文档生成中...</span>
                </span>
              ) : (
                <span className="font-sans text-emerald-400/90 inline-flex items-center gap-1">
                  <FileText size={12} className="shrink-0" />
                  <span>方案已物理落盘</span>
                </span>
              )}
            </div>

            <div className="flex items-center gap-2 ml-auto">
              <button
                type="button"
                className={`inline-flex items-center gap-1 px-2.5 py-1 rounded-md transition-colors text-[11px] cursor-pointer ${
                  ev.status === "running"
                    ? "bg-panel3 text-inkdim/50 cursor-not-allowed border border-edge/40"
                    : "bg-emerald-500/15 hover:bg-emerald-500/25 text-emerald-300 border border-emerald-500/30"
                }`}
                onClick={onOpenPlan}
                disabled={ev.status === "running"}
                title={ev.status === "running" ? "方案生成中，落盘后即可打开" : "以 Markdown 文件打开并可手动编辑调整"}
              >
                <CheckSquare size={12} />
                <span>{ev.status === "running" ? "生成中..." : "查看/编辑方案 (MD)"}</span>
              </button>
            </div>
          </div>
          <div className="text-[11px] text-inkdim/80 bg-panel/40 px-2 py-1 rounded border border-edge/30 flex items-center gap-1.5">
            <Lightbulb size={12} className="text-amber-400 shrink-0" />
            <span>提示：方案已物理落盘（可点击上方按钮查看/修改）。您可直接在下方对话框中告知 Agent 确认开始执行或提出调整建议。</span>
          </div>
        </>
      )}
      {isUpdate && (
        <>
          <div className="flex items-center gap-2">
            <span className="font-medium text-amber-400">计划动态更新</span>
            {p.status === "completed" && (
              <span className="text-[10px] px-1.5 py-0.5 rounded bg-green-500/10 text-green-400 border border-green-500/20">
                已结案完成
              </span>
            )}
            {p.status === "in_progress" && (
              <span className="text-[10px] px-1.5 py-0.5 rounded bg-blue-500/10 text-blue-400 border border-blue-500/20">
                推进中
              </span>
            )}
          </div>
          <div className="text-ink text-[11.5px]"><span className="text-inkdim font-medium">调整原因：</span>{p.reason}</div>
          {p.revision_note && (
            <div className="text-ink text-[11.5px]"><span className="text-inkdim font-medium">变更记录：</span>{p.revision_note}</div>
          )}
        </>
      )}
      {isSwitch && (
        <div className="text-ink text-[11.5px]">
          已将当前活动计划切换为：<span className="font-mono text-emerald-400">[{p.plan_id}]</span>
        </div>
      )}
    </div>
  );
}

function MemoryCardView({
  ev,
  onOpenMemory,
  memoryFilePath,
}: {
  ev: ToolEvent;
  onOpenMemory?: (e: React.MouseEvent) => void;
  memoryFilePath?: string | null;
}) {
  const p = ev.params || {};
  const isRecord = ev.toolName === "record_memory";
  const isRead = ev.toolName === "read_memory";

  const categoryName = useMemo(() => {
    const c = String(p.category || "").toLowerCase();
    if (c === "profile" || c === "tech_stack") return "技术大盘 profile";
    if (c === "convention" || c === "notes") return "工程规范 convention";
    return "主题碎记 digest";
  }, [p.category]);

  if (ev.status === "failed" || ev.status === "denied" || ev.status === "timeout") {
    return (
      <div className="mt-2 text-[12px] bg-red-500/10 border border-red-500/30 rounded-lg p-2.5 text-red-300 space-y-1">
        <div className="font-medium flex items-center gap-1.5 text-red-400">
          <ShieldAlert size={14} />
          <span>记忆操作未完成 ({ev.status})</span>
        </div>
        <div className="text-[11.5px] font-mono whitespace-pre-wrap text-red-300/90 max-h-32 overflow-y-auto">
          {ev.resultText || "执行失败"}
        </div>
      </div>
    );
  }

  return (
    <div className="mt-2 text-[12px] bg-teal-950/25 border border-teal-500/30 rounded-lg p-2.5 space-y-1.5 shadow-xs">
      <div className="flex items-center gap-2 flex-wrap">
        <BookOpen size={13} className="text-teal-400 shrink-0" />
        <span className="font-semibold text-teal-300">
          {isRecord ? (p.title || "知识资产沉淀") : (p.topic ? `查阅主题: ${p.topic}` : "查阅记忆档案总览")}
        </span>
        {isRecord && (
          <span className="text-[10px] px-1.5 py-0.5 rounded bg-teal-500/15 text-teal-200 border border-teal-500/30 font-mono">
            {categoryName}
          </span>
        )}
      </div>

      {isRecord && p.content && (
        <div className="text-ink/90 text-[11.5px] max-h-36 overflow-y-auto bg-panel/60 p-2.5 rounded border border-edge/30 font-mono whitespace-pre-wrap select-text leading-relaxed">
          {String(p.content)}
        </div>
      )}

      {isRead && ev.resultText && (
        <div className="text-ink/90 text-[11.5px] max-h-48 overflow-y-auto bg-panel/60 p-2.5 rounded border border-edge/30 font-mono whitespace-pre-wrap select-text leading-relaxed">
          {ev.resultText}
        </div>
      )}

      {/* 记忆物理文件落盘/读取状态与快捷查看条 */}
      <div className="mt-2 pt-2 border-t border-teal-500/20 flex items-center justify-between gap-2 flex-wrap text-[11.5px]">
        <div className="flex items-center gap-1.5 text-inkdim font-mono text-[11px] truncate max-w-[320px]">
          {memoryFilePath ? (
            <span title={memoryFilePath} className="truncate text-teal-300 font-mono inline-flex items-center gap-1">
              <FileText size={12} className="shrink-0" />
              <span className="truncate">{memoryFilePath}</span>
            </span>
          ) : ev.status === "running" ? (
            <span className="text-amber-400 animate-pulse font-sans inline-flex items-center gap-1">
              <Loader2 size={12} className="animate-spin shrink-0" />
              <span>记忆文件处理中...</span>
            </span>
          ) : (
            <span className="font-sans text-teal-300 inline-flex items-center gap-1">
              <FileText size={12} className="shrink-0" />
              <span>记忆档案已落盘</span>
            </span>
          )}
        </div>

        <div className="flex items-center gap-2 ml-auto">
          {memoryFilePath && (
            <button
              type="button"
              className={`inline-flex items-center gap-1 px-2.5 py-1 rounded-md transition-colors text-[11px] cursor-pointer ${
                ev.status === "running"
                  ? "bg-panel3 text-inkdim/50 cursor-not-allowed border border-edge/40"
                  : "bg-teal-500/15 hover:bg-teal-500/25 text-teal-200 border border-teal-500/30"
              }`}
              onClick={onOpenMemory}
              disabled={ev.status === "running"}
              title="在内置文件查看器中打开该记忆 Markdown 文档（支持直接查看与编辑修改）"
            >
              <BookOpen size={12} />
              <span>{isRecord ? "查看/编辑记忆 (MD)" : "查看记忆 (MD)"}</span>
            </button>
          )}
        </div>
      </div>
      <div className="text-[11px] text-inkdim/80 bg-panel/40 px-2 py-1 rounded border border-edge/30 flex items-center gap-1.5">
        <Lightbulb size={12} className="text-amber-400 shrink-0" />
        <span>提示：{isRecord ? "记忆已物理落盘至工作区长期认知库（可点击上方按钮查看/修改）。新会话及后续推理将自动秒级召回。" : "已从工作区认知记忆库召回该档案（可点击上方按钮查看全文）。"}</span>
      </div>
    </div>
  );
}

function DecisionCardView({
  ev,
  modelInfo,
}: {
  ev: ToolEvent;
  modelInfo?: { provider?: string; model?: string } | null;
}) {
  const p = ev.params || {};
  const isJudge = ev.toolName === "judge_decision";
  const isChoice = ev.toolName === "choice_decision";
  const isScore = ev.toolName === "score_decision";

  const parsedResult = useMemo(() => {
    if (!ev.resultText) return null;
    try {
      return JSON.parse(ev.resultText);
    } catch {
      const text = ev.resultText.trim();
      const firstBrace = text.indexOf("{");
      const lastBrace = text.lastIndexOf("}");
      if (firstBrace !== -1 && lastBrace > firstBrace) {
        try {
          return JSON.parse(text.substring(firstBrace, lastBrace + 1));
        } catch {
          return null;
        }
      }
      return null;
    }
  }, [ev.resultText]);

  const effectiveModelInfo = useMemo(() => {
    const prov = (typeof parsedResult?.provider === "string" ? parsedResult.provider : undefined) || modelInfo?.provider;
    const mod = (typeof parsedResult?.model === "string" ? parsedResult.model : undefined) || modelInfo?.model;
    if (prov || mod) return { provider: prov, model: mod };
    return null;
  }, [parsedResult, modelInfo]);

  if (ev.status === "failed" || ev.status === "denied" || ev.status === "timeout") {
    return (
      <div className="mt-2 text-[12px] bg-red-500/10 border border-red-500/30 rounded-xl p-3 text-red-300 space-y-2">
        <div className="font-medium flex items-center justify-between gap-1.5 text-red-400 flex-wrap">
          <div className="flex items-center gap-1.5">
            <ShieldAlert size={15} />
            <span>决策执行未完成 ({ev.status})</span>
          </div>
          {effectiveModelInfo && (effectiveModelInfo.provider || effectiveModelInfo.model) && (
            <span className="inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded bg-red-950/50 border border-red-500/30 text-red-300">
              <Server size={11} />
              {effectiveModelInfo.provider && <span>{effectiveModelInfo.provider}</span>}
              {effectiveModelInfo.provider && effectiveModelInfo.model && <span>/</span>}
              {effectiveModelInfo.model && <span>{effectiveModelInfo.model}</span>}
            </span>
          )}
        </div>
        <div className="text-[11.5px] font-mono whitespace-pre-wrap text-red-300/90 max-h-36 overflow-y-auto selection:bg-red-500/30">
          {ev.resultText || "决策执行异常，未获取到结构化裁决结果"}
        </div>
      </div>
    );
  }

  return (
    <div className="mt-2 text-[12px] bg-amber-500/5 border border-amber-500/25 rounded-xl p-3 space-y-2.5">
      <div className="flex items-center justify-between gap-2 flex-wrap">
        <div className="flex items-center gap-2 flex-wrap">
          <div className="flex items-center gap-1.5 font-semibold text-amber-300">
            <Zap size={14} className="text-amber-400" />
            <span>
              {isJudge ? "二元判断决策" : isChoice ? "多选裁决决策" : "指标评分决策"}
            </span>
          </div>
          {effectiveModelInfo && (effectiveModelInfo.provider || effectiveModelInfo.model) && (
            <span
              className="inline-flex items-center gap-1 text-[10.5px] font-mono px-2 py-0.5 rounded-md bg-amber-500/10 text-amber-300 border border-amber-500/25 max-w-[280px] sm:max-w-[380px]"
              title={`决策实际调用: ${[effectiveModelInfo.provider, effectiveModelInfo.model].filter(Boolean).join(" / ")}`}
            >
              <Server size={11} className="text-amber-400 shrink-0" />
              {effectiveModelInfo.provider && <span className="font-medium shrink-0">{effectiveModelInfo.provider}</span>}
              {effectiveModelInfo.provider && effectiveModelInfo.model && <span className="opacity-40 shrink-0">/</span>}
              {effectiveModelInfo.model && <span className="truncate">{effectiveModelInfo.model}</span>}
            </span>
          )}
        </div>
        <div className="flex items-center gap-2">
          {ev.status === "running" && (
            <span className="inline-flex items-center gap-1 text-[11px] text-amber-400 animate-pulse font-sans">
              <Loader2 size={12} className="animate-spin" />
              <span>决策研判中...</span>
            </span>
          )}
          {parsedResult?.confidence != null && (
            <span className="text-[10px] font-mono px-2 py-0.5 rounded-full bg-amber-500/10 text-amber-300 border border-amber-500/20">
              置信度: {(Number(parsedResult.confidence) * 100).toFixed(0)}%
            </span>
          )}
        </div>
      </div>

      {isJudge && (
        <div className="space-y-1.5">
          <div className="text-[12px] text-inkdim">待评估命题：</div>
          <div className="font-mono text-ink bg-panel2/60 px-2.5 py-1.5 rounded-lg border border-edge/40">
            {String(p.state ?? p.statement ?? "")}
          </div>
          {(parsedResult?.verdict != null || parsedResult?.decision) && (
            <div className="flex items-center gap-2 mt-2">
              <span className="text-inkdim text-[12px]">裁定结论:</span>
              <span
                className={`text-[12px] font-bold px-2.5 py-1 rounded-lg border ${
                  parsedResult.verdict === true || parsedResult.decision === "ALLOW"
                    ? "bg-emerald-500/15 text-emerald-400 border-emerald-500/30"
                    : "bg-red-500/15 text-red-400 border-red-500/30"
                }`}
              >
                {parsedResult.verdict === true || parsedResult.decision === "ALLOW"
                  ? "✓ 符合 / 放行 (ALLOW)"
                  : "✗ 不符合 / 拦截 (DENY)"}
              </span>
            </div>
          )}
        </div>
      )}

      {isChoice && (
        <div className="space-y-1.5">
          <div className="text-[12px] text-inkdim">待决问题与准则：</div>
          <div className="font-mono text-ink bg-panel2/60 px-2.5 py-1.5 rounded-lg border border-edge/40">
            {String(p.instruction ?? p.state ?? p.question ?? "")}
          </div>
          {Array.isArray(p.options || parsedResult?.options) && (
            <div className="flex flex-col gap-1.5 mt-2">
              <div className="text-inkdim text-[11px]">备选分支列表:</div>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-1.5">
                {(p.options || parsedResult?.options || []).map((opt: string, idx: number) => {
                  const chosen = parsedResult?.choice || parsedResult?.decision;
                  const isSelected = chosen === opt;
                  return (
                    <div
                      key={idx}
                      className={`px-2.5 py-1.5 rounded-lg border text-[11.5px] font-mono flex items-center justify-between gap-2 ${
                        isSelected
                          ? "bg-cyan-500/15 border-cyan-500/40 text-cyan-300 font-semibold"
                          : "bg-panel2/40 border-edge/30 text-inkdim"
                      }`}
                    >
                      <span className="truncate">{opt}</span>
                      {isSelected && <span className="text-cyan-400 text-[10px] shrink-0 font-bold">✓ 已选定</span>}
                    </div>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      )}

      {isScore && (
        <div className="space-y-2">
          {(p.understanding || parsedResult?.understanding) && (
            <div>
              <div className="text-[11.5px] text-amber-300 font-medium mb-1">💡 意图剖析与约束边界：</div>
              <div className="font-mono text-ink bg-panel2/60 px-2.5 py-1.5 rounded-lg border border-edge/40 text-[11.5px] whitespace-pre-wrap">
                {String(p.understanding || parsedResult?.understanding || "")}
              </div>
            </div>
          )}
          {(p.plan || parsedResult?.plan) && (
            <div>
              <div className="text-[11.5px] text-cyan-300 font-medium mb-1">📋 拟定分步行动计划：</div>
              <div className="font-mono text-ink bg-panel2/60 px-2.5 py-1.5 rounded-lg border border-edge/40 text-[11.5px] whitespace-pre-wrap">
                {String(p.plan || parsedResult?.plan || "")}
              </div>
            </div>
          )}
          {!p.understanding && !parsedResult?.understanding && (p.state || p.target) && (
            <div>
              <div className="text-[11.5px] text-inkdim mb-1">评估对象：</div>
              <div className="font-mono text-ink bg-panel2/60 px-2.5 py-1.5 rounded-lg border border-edge/40 text-[11.5px] whitespace-pre-wrap">
                {String(p.state || p.target || "")}
              </div>
            </div>
          )}
          {(parsedResult?.scorePercent != null || parsedResult?.score != null) && (
            <div className="flex items-center gap-3 mt-2">
              <span className="text-inkdim text-[12px]">质检评分:</span>
              <div className="flex items-center gap-2">
                {(() => {
                  const scoreVal =
                    parsedResult.scorePercent ??
                    (parsedResult.score > 1 ? parsedResult.score : Math.round(parsedResult.score * 100));
                  return (
                    <>
                      <span
                        className={`text-[15px] font-bold font-mono px-2.5 py-0.5 rounded-lg border ${
                          scoreVal >= 90
                            ? "bg-emerald-500/15 text-emerald-400 border-emerald-500/30"
                            : scoreVal >= 70
                            ? "bg-blue-500/15 text-blue-400 border-blue-500/30"
                            : "bg-amber-500/15 text-amber-400 border-amber-500/30"
                        }`}
                      >
                        {scoreVal} 分
                      </span>
                      <span className="text-[11px] text-inkdim">
                        {scoreVal >= 90 ? "及格准入 (≥90%)" : "未达及格线 (<90%)"}
                      </span>
                    </>
                  );
                })()}
              </div>
            </div>
          )}
        </div>
      )}

      {parsedResult?.reason && (
        <div className="text-[11.5px] text-inkdim bg-panel border border-edge/40 rounded-lg p-2.5 mt-2 leading-relaxed">
          <div className="font-medium text-amber-300/90 text-[11px] mb-0.5">决策归因 (Reasoning)：</div>
          <div className="text-ink select-text whitespace-pre-wrap">{parsedResult.reason}</div>
        </div>
      )}

      {p.context && (
        <div className="text-[11px] text-inkdim border-t border-edge/20 pt-1.5">
          <div className="mb-0.5">背景上下文：</div>
          <div className="font-mono text-[10.5px] bg-panel/30 p-1.5 rounded border border-edge/20 max-h-24 overflow-y-auto select-text whitespace-pre-wrap">
            {String(p.context)}
          </div>
        </div>
      )}
    </div>
  );
}

function TodoList({
  todos,
  isRunning,
  lastRunOutcome,
  isCurrentTurn,
}: {
  todos: any[];
  isRunning: boolean;
  lastRunOutcome?: string;
  isCurrentTurn?: boolean;
}) {
  const isAbnormalStop =
    lastRunOutcome === "cancelled" ||
    lastRunOutcome === "interrupted" ||
    lastRunOutcome === "failed" ||
    lastRunOutcome === "error";

  return (
    <div className="flex flex-col gap-1.5 py-1.5 pl-5">
      {todos.map((t, i) => {
        // 历史轮次忠实信任数据库持久化状态，避免被后续新轮次的全局状态误覆写
        const isDone =
          t.status === "done" ||
          (isCurrentTurn !== false &&
            !isRunning &&
            !isAbnormalStop &&
            (t.status === "in_progress" || t.status === "pending" || i === todos.length - 1));
        const inProgress = t.status === "in_progress" && isRunning;
        return (
          <div key={i} className="flex items-center gap-2 text-[13px]">
            {isDone ? (
              <CheckCircle2 size={14} className="text-green-400 shrink-0" />
            ) : inProgress ? (
              <Loader2 size={14} className="text-blue-400 animate-spin shrink-0" />
            ) : (
              <Circle size={14} className="text-inkdim/60 shrink-0" />
            )}
            <span className={isDone ? "text-inkdim line-through" : "text-ink"}>{t.content}</span>
          </div>
        );
      })}
    </div>
  );
}

function ApprovalSection({ ev }: { ev: ToolEvent }) {
  const req = useStore((s) => s.approvals[ev.id]);
  const approvalDone = useStore((s) => s.approvalDone);
  const pushToast = useStore((s) => s.pushToast);
  const [denyOpen, setDenyOpen] = useState(false);
  const [reason, setReason] = useState("");
  const [copied, setCopied] = useState(false);

  if (!req) return null;

  const isIntentDecision =
    req.risk === "intent_decision" ||
    ["score_decision", "judge_decision", "choice_decision"].includes(ev.toolName) ||
    ["score_decision", "judge_decision", "choice_decision"].includes(req.toolName);

  const riskLabel =
    isIntentDecision
      ? "方案质检存疑"
      : req.toolName === "temp_merge"
      ? "把临时空间变更合并写回你的原始目录"
      : req.toolName === "temp_restore"
        ? "恢复临时空间（丢弃之后的修改）"
        : req.risk === "execute"
          ? "执行命令"
          : req.risk === "path"
            ? "访问工作区之外的路径"
            : "写入文件";

  const respond = async (decision: string, r?: string) => {
    approvalDone(ev.id);
    try {
      await ipc.respondApproval(ev.id, decision, r);
    } catch (e) {
      pushToast(String(e));
    }
  };

  const handleCopy = () => {
    const textToCopy = ev.params?.command ? String(ev.params.command) : req.preview.replace(/^\$\s*/, "");
    navigator.clipboard.writeText(textToCopy).then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
        pushToast("已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  return (
    <div className={`mt-2.5 border ${isIntentDecision ? "border-purple-500/40 bg-purple-500/5" : "border-amber-500/40 bg-amber-500/5"} rounded-xl p-3 shadow-sm animate-in fade-in duration-150`}>
      <div className={`text-[13px] font-medium ${isIntentDecision ? "text-purple-400" : "text-amber-400"} mb-1.5 flex items-center justify-between gap-1.5 flex-wrap`}>
        <div className="flex items-center gap-1.5 flex-wrap">
          <ShieldAlert size={16} className={`shrink-0 ${isIntentDecision ? "text-purple-400" : "text-amber-400"}`} />
          <span>需要你的确认：{riskLabel}</span>
          {req.riskSource === "jev" && (
            <span className="text-[11px] px-1.5 py-0.5 rounded bg-purple-500/20 text-purple-300 border border-purple-500/30 inline-flex items-center gap-1 font-mono">
              <Zap size={10} className="fill-purple-400 text-purple-400" />
              <span>⚡ {isIntentDecision ? "决策质检" : "Jev 语义风控"}</span>
            </span>
          )}
        </div>
        <button
          type="button"
          className={`inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded ${isIntentDecision ? "bg-purple-500/10 hover:bg-purple-500/20 text-purple-300" : "bg-amber-500/10 hover:bg-amber-500/20 text-amber-300"} transition-colors`}
          onClick={handleCopy}
          title={isIntentDecision ? "复制方案内容" : "复制命令内容"}
        >
          {copied ? <Check size={12} className="text-green-400" /> : <Copy size={12} />}
          <span>{copied ? "已复制" : "复制"}</span>
        </button>
      </div>
      {req.jevReason && (
        <div className="text-[12px] text-purple-200/90 bg-purple-950/40 border border-purple-500/30 rounded-lg px-2.5 py-1.5 mb-2 leading-relaxed">
          <span className="font-semibold text-purple-300">{isIntentDecision ? "质检评估意见：" : "拦截理由："}</span>
          {req.jevReason}
        </div>
      )}
      <pre className="text-[12px] font-mono whitespace-pre-wrap break-all bg-panel border border-edge/60 rounded-lg p-2.5 max-h-48 overflow-y-auto text-ink select-text">
        {req.preview}
      </pre>
      {isIntentDecision ? (
        <div className="text-[11px] text-purple-300/80 mt-1">
          该方案经决策模型质检评分未达标或判定存疑。若方案符合你的预期，可直接点击「采纳方案，继续执行」；若需调整，请点击「补充指导」提供具体意见。
        </div>
      ) : req.forceOnce ? (
        <div className="text-[11px] text-amber-500/80 mt-1">
          {req.riskSource === "jev"
            ? "Jev 研判该命令具有不可逆或破坏性风险，已强制开启逐次人工确认，不可记忆放行。"
            : "检测到高危命令，仅允许逐次确认，不可记忆放行。"}
        </div>
      ) : null}
      <div className="flex items-center gap-2 mt-2 flex-wrap">
        <button
          className="px-3 py-1.5 rounded-lg bg-green-600/90 hover:bg-green-500 text-white text-[13px] transition-colors shadow-sm font-medium"
          onClick={() => respond("allow_once")}
        >
          {isIntentDecision ? "采纳方案，继续执行" : "允许一次"}
        </button>
        {!req.forceOnce && !isIntentDecision && (
          <button
            className="px-3 py-1.5 rounded-lg bg-panel3 hover:bg-edge text-ink text-[13px] transition-colors"
            title="记住该规则：仅对当前对话生效，重启后仍保留；可在会话设置中删除"
            onClick={() => respond("allow_session")}
          >
            本会话允许
          </button>
        )}
        <button
          className={`px-3 py-1.5 rounded-lg bg-panel3 hover:bg-edge ${isIntentDecision ? "text-purple-300" : "text-red-400"} text-[13px] transition-colors`}
          onClick={() => setDenyOpen(!denyOpen)}
        >
          {isIntentDecision ? (denyOpen ? "收起补充" : "补充指导 / 调整方案") : "拒绝"}
        </button>
      </div>
      {denyOpen && (
        <div className="flex gap-2 mt-2">
          <input
            className="flex-1 bg-panel border border-edge rounded-lg px-2.5 py-1.5 text-[13px] outline-none focus:border-accent"
            placeholder={isIntentDecision ? "补充指导意见（例如具体的文字、风格或修正意见，回车提交）" : "拒绝原因（可选，将告知 Agent 以便调整方案）"}
            value={reason}
            onChange={(e) => setReason(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") respond("deny", reason || undefined);
            }}
          />
          <button
            className={`px-3 py-1.5 rounded-lg ${isIntentDecision ? "bg-purple-600/80 hover:bg-purple-500" : "bg-red-600/80 hover:bg-red-500"} text-white text-[13px] transition-colors shadow-sm`}
            onClick={() => respond("deny", reason || undefined)}
          >
            {isIntentDecision ? "发送指导" : "确认拒绝"}
          </button>
        </div>
      )}
    </div>
  );
}

function CollapsibleResult({ text }: { text: string }) {
  const lines = text.split("\n").length;
  const [expanded, setExpanded] = useState(lines <= 20);
  return (
    <div className="mt-1">
      <div className={`overflow-hidden ${expanded ? "" : "max-h-[240px]"}`}>
        <div className={expanded ? "" : "relative"}>
          <Markdown content={text} />
          {!expanded && <div className="absolute bottom-0 left-0 right-0 h-16 bg-gradient-to-t from-panel to-transparent" />}
        </div>
      </div>
      {lines > 20 && (
        <button className="text-[12px] text-accent mt-1 hover:underline" onClick={() => setExpanded(!expanded)}>
          {expanded ? "收起" : "展开全部"}
        </button>
      )}
    </div>
  );
}

function ImageToolView({
  ev,
  imagePath,
  prompt,
  metadata,
  modelInfo,
}: {
  ev: ToolEvent;
  imagePath: string | null;
  prompt: string;
  metadata: {
    imagePath?: string | null;
    provider?: string | null;
    model?: string | null;
    resolution?: string | null;
    fileSize?: string | null;
  } | null;
  modelInfo?: { provider?: string; model?: string } | null;
}) {
  const setLightboxImage = useStore((s) => s.setLightboxImage);
  const pushToast = useStore((s) => s.pushToast);
  const [copiedPrompt, setCopiedPrompt] = useState(false);
  const [copiedPath, setCopiedPath] = useState(false);
  const [expandedPrompt, setExpandedPrompt] = useState(false);

  const handleCopyPrompt = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!prompt) return;
    navigator.clipboard.writeText(prompt).then(
      () => {
        setCopiedPrompt(true);
        setTimeout(() => setCopiedPrompt(false), 1500);
        pushToast("提示词已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  const handleCopyPath = (e: React.MouseEvent) => {
    e.stopPropagation();
    const p = metadata?.imagePath || imagePath;
    if (!p) return;
    navigator.clipboard.writeText(p).then(
      () => {
        setCopiedPath(true);
        setTimeout(() => setCopiedPath(false), 1500);
        pushToast("图片路径已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  // 1. 执行中状态：骨架加载与提示词引导
  if (ev.status === "running") {
    return (
      <div className="mt-2.5 rounded-xl border border-pink-500/20 bg-pink-500/5 p-6 flex flex-col items-center justify-center gap-2.5 text-inkdim select-none">
        <div className="relative flex items-center justify-center">
          <Loader2 size={26} className="animate-spin text-pink-400" />
          <Sparkles size={12} className="absolute text-pink-300 animate-pulse" />
        </div>
        <div className="text-[13px] font-medium text-ink">正在绘制图像，请稍候…</div>
        {modelInfo && (modelInfo.provider || modelInfo.model) && (
          <div
            className="inline-flex items-center gap-1.5 text-[11px] font-mono px-2.5 py-0.5 rounded-md bg-pink-500/10 text-pink-300 border border-pink-500/20 max-w-[320px] sm:max-w-[420px]"
            title={`生图模型: ${[modelInfo.provider, modelInfo.model].filter(Boolean).join(" / ")}`}
          >
            <Server size={11} className="text-pink-400 shrink-0" />
            {modelInfo.provider && <span className="font-medium shrink-0">{modelInfo.provider}</span>}
            {modelInfo.provider && modelInfo.model && <span className="opacity-40 shrink-0">/</span>}
            {modelInfo.model && <span className="truncate">{modelInfo.model}</span>}
          </div>
        )}
        {prompt && (
          <div className="text-[11.5px] text-inkdim/80 text-center max-w-md line-clamp-2 italic px-2">
            “{prompt}”
          </div>
        )}
      </div>
    );
  }

  // 2. 失败/拒绝/超时状态：展示具体报错
  if (ev.status === "failed" || ev.status === "denied" || ev.status === "timeout") {
    return (
      <div className="mt-2.5 rounded-xl border border-red-500/30 bg-red-500/10 p-3.5 text-red-300">
        <div className="font-medium text-[12.5px] flex items-center justify-between gap-1.5 mb-1.5 text-red-400 flex-wrap">
          <div className="flex items-center gap-1.5">
            <ShieldAlert size={15} />
            <span>图片生成失败</span>
          </div>
          {modelInfo && (modelInfo.provider || modelInfo.model) && (
            <span
              className="inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded bg-red-950/50 border border-red-500/30 text-red-300 max-w-[320px] sm:max-w-[420px]"
              title={`生图模型: ${[modelInfo.provider, modelInfo.model].filter(Boolean).join(" / ")}`}
            >
              <Server size={11} className="shrink-0" />
              {modelInfo.provider && <span className="shrink-0">{modelInfo.provider}</span>}
              {modelInfo.provider && modelInfo.model && <span className="shrink-0">/</span>}
              {modelInfo.model && <span className="truncate">{modelInfo.model}</span>}
            </span>
          )}
        </div>
        <div className="text-[12px] font-mono whitespace-pre-wrap text-red-300/90 max-h-40 overflow-y-auto selection:bg-red-500/30">
          {ev.resultText || "未知错误"}
        </div>
      </div>
    );
  }

  // 3. 成功状态但未获取到图片路径：兜底展示返回文本
  if (!imagePath) {
    return (
      <div className="mt-2.5 rounded-xl border border-edge/80 bg-panel3/30 p-3 text-[12.5px] text-ink/90">
        {ev.resultText || "图片已生成，但未获取到展示路径"}
      </div>
    );
  }

  const isLongPrompt = prompt.length > 120;

  return (
    <div className="mt-2.5 rounded-xl overflow-hidden border border-edge/80 bg-panel3/25 shadow-sm">
      {/* 图片展示画布 */}
      <div
        className="relative group cursor-zoom-in flex items-center justify-center bg-black/40 py-2.5 px-3 overflow-hidden min-h-[180px]"
        onClick={() =>
          setLightboxImage({
            src: imagePath,
            title: prompt || "生成图片",
          })
        }
      >
        <SafeImage
          src={imagePath}
          alt={prompt || "生成图片"}
          className="max-h-[380px] w-auto max-w-full rounded-lg object-contain shadow-lg group-hover:scale-[1.01] transition-transform duration-200"
        />

        {/* 悬停快捷操作栏 */}
        <div
          className="absolute top-2.5 right-2.5 opacity-0 group-hover:opacity-100 transition-opacity flex items-center gap-1.5 bg-black/75 backdrop-blur-md rounded-lg p-1 shadow-md border border-white/10"
          onClick={(e) => e.stopPropagation()}
        >
          <button
            type="button"
            className="p-1 rounded hover:bg-white/20 text-white/80 hover:text-white transition-colors cursor-pointer"
            title="放大预览"
            onClick={() =>
              setLightboxImage({
                src: imagePath,
                title: prompt || "生成图片",
              })
            }
          >
            <ZoomIn size={14} />
          </button>
          <button
            type="button"
            className="p-1 rounded hover:bg-white/20 text-white/80 hover:text-white transition-colors cursor-pointer"
            title="复制本地路径"
            onClick={handleCopyPath}
          >
            {copiedPath ? <Check size={14} className="text-emerald-400" /> : <Link2 size={14} />}
          </button>
          <button
            type="button"
            className="p-1 rounded hover:bg-white/20 text-white/80 hover:text-white transition-colors cursor-pointer"
            title="复制提示词"
            onClick={handleCopyPrompt}
          >
            {copiedPrompt ? <Check size={14} className="text-emerald-400" /> : <Copy size={14} />}
          </button>
        </div>

        {/* 悬停指引 */}
        <div className="absolute bottom-2 inset-x-0 flex justify-center pointer-events-none opacity-0 group-hover:opacity-100 transition-opacity duration-200">
          <span className="px-2.5 py-1 rounded-full bg-black/75 backdrop-blur-md text-[11px] text-white/90 shadow-md flex items-center gap-1.5 border border-white/10">
            <ZoomIn size={12} />
            <span>点击查看大图</span>
          </span>
        </div>
      </div>

      {/* 提示词与元数据信息区 */}
      <div className="p-3 border-t border-edge/60 space-y-2.5 bg-panel2/50">
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-1.5 flex-wrap">
            <span className="inline-flex items-center gap-1 text-[11px] font-medium text-pink-400 bg-pink-500/10 border border-pink-500/20 px-2 py-0.5 rounded-md">
              <Sparkles size={11} />
              <span>提示词</span>
            </span>
            {((metadata?.provider || modelInfo?.provider) || (metadata?.model || modelInfo?.model)) && (() => {
              const p = metadata?.provider || modelInfo?.provider;
              const m = metadata?.model || modelInfo?.model;
              const fullTitle = `生图模型: ${[p, m].filter(Boolean).join(" / ")}`;
              return (
                <span
                  className="inline-flex items-center gap-1 text-[10.5px] font-mono text-pink-300 bg-pink-500/10 border border-pink-500/20 px-1.5 py-0.5 rounded-md max-w-[280px] sm:max-w-[380px]"
                  title={fullTitle}
                >
                  <Server size={11} className="text-pink-400 shrink-0" />
                  {p && <span className="font-medium shrink-0">{p}</span>}
                  {p && m && <span className="opacity-40 shrink-0">/</span>}
                  {m && <span className="truncate">{m}</span>}
                </span>
              );
            })()}
            {metadata?.resolution && (
              <span className="text-[10.5px] font-mono text-inkdim bg-panel3/80 border border-edge/60 px-1.5 py-0.5 rounded-md" title="图片分辨率">
                {metadata.resolution}
              </span>
            )}
            {metadata?.fileSize && (
              <span className="text-[10.5px] font-mono text-inkdim bg-panel3/80 border border-edge/60 px-1.5 py-0.5 rounded-md" title="文件体积">
                {metadata.fileSize}
              </span>
            )}
          </div>

          <div className="flex items-center gap-1.5 shrink-0 ml-auto">
            {metadata?.imagePath && (
              <button
                type="button"
                className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-panel3 hover:bg-edge text-inkdim hover:text-ink transition-colors text-[11px] cursor-pointer"
                onClick={handleCopyPath}
                title="复制图片存储路径"
              >
                {copiedPath ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
                <span>{copiedPath ? "已复制路径" : "复制路径"}</span>
              </button>
            )}
            {prompt && (
              <button
                type="button"
                className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-panel3 hover:bg-edge text-inkdim hover:text-ink transition-colors text-[11px] cursor-pointer"
                onClick={handleCopyPrompt}
                title="复制完整提示词"
              >
                {copiedPrompt ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
                <span>{copiedPrompt ? "已复制提示词" : "复制提示词"}</span>
              </button>
            )}
          </div>
        </div>

        {/* 提示词正文 */}
        {prompt && (
          <div className="relative rounded-lg bg-panel3/40 border border-edge/40 p-2.5 text-[12.5px] text-ink/90 leading-relaxed font-sans select-text break-words">
            <div className={!expandedPrompt && isLongPrompt ? "line-clamp-3" : ""}>
              {prompt}
            </div>
            {isLongPrompt && (
              <div className="mt-1 flex justify-end">
                <button
                  type="button"
                  onClick={() => setExpandedPrompt(!expandedPrompt)}
                  className="text-[11px] text-accent hover:underline cursor-pointer select-none"
                >
                  {expandedPrompt ? "收起提示词" : "展开完整提示词"}
                </button>
              </div>
            )}
          </div>
        )}

        {/* 本地路径单行展示 */}
        {metadata?.imagePath && (
          <div className="flex items-center justify-between text-[11px] text-inkdim/70 font-mono px-0.5 pt-0.5">
            <span className="truncate flex-1 min-w-0" title={metadata.imagePath}>
              保存至: {metadata.imagePath}
            </span>
          </div>
        )}
      </div>
    </div>
  );
}

function VisionRecognizeView({
  ev,
  modelInfo,
}: {
  ev: ToolEvent;
  modelInfo?: { provider?: string; model?: string } | null;
}) {
  const p = ev.params || {};
  const setLightboxImage = useStore((s) => s.setLightboxImage);
  const pushToast = useStore((s) => s.pushToast);
  const [copiedResult, setCopiedResult] = useState(false);

  const rawPath = String(p.path || "");
  const prompt = String(p.prompt || "请详细描述并分析这张图片的内容");

  // 从结果中解析出实际目标物理路径与分析正文
  const pathMatch = ev.resultText?.match(/(?:\u76ee\u6807\u56fe\u7247|\u76ee\u6807\u6587\u4ef6|\u76ee\u6807):\s*`?([^`\n]+)`?/);
  const displayImagePath = pathMatch ? pathMatch[1].trim() : rawPath;

  const thumbnailPath = useMemo(() => {
    if (!displayImagePath) return "";
    if (/[\\/]artifacts[\\/]blobs[\\/]/.test(displayImagePath)) {
      return displayImagePath.replace(/([\\/])artifacts([\\/])blobs([\\/])/, "$1artifacts$2thumbs$3");
    }
    return "";
  }, [displayImagePath]);

  const contentText = useMemo(() => {
    if (!ev.resultText) return "";
    const prefix = "### 识别与分析结果：";
    const idx = ev.resultText.indexOf(prefix);
    if (idx !== -1) {
      return ev.resultText.substring(idx + prefix.length).trim();
    }
    return ev.resultText;
  }, [ev.resultText]);

  const handleCopyResult = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!contentText) return;
    navigator.clipboard.writeText(contentText).then(
      () => {
        setCopiedResult(true);
        setTimeout(() => setCopiedResult(false), 1500);
        pushToast("分析结果已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  // 1. 执行中状态：骨架加载与动画
  if (ev.status === "running") {
    return (
      <div className="mt-2.5 rounded-xl border border-cyan-500/20 bg-cyan-500/5 p-6 flex flex-col items-center justify-center gap-2.5 text-inkdim select-none">
        <div className="relative flex items-center justify-center">
          <Loader2 size={26} className="animate-spin text-cyan-400" />
          <Eye size={13} className="absolute text-cyan-300 animate-pulse" />
        </div>
        <div className="text-[13px] font-medium text-ink">视觉模型正在理解分析图像，请稍候…</div>
        {modelInfo && (modelInfo.provider || modelInfo.model) && (
          <div
            className="inline-flex items-center gap-1.5 text-[11px] font-mono px-2.5 py-0.5 rounded-md bg-cyan-500/10 text-cyan-300 border border-cyan-500/20 max-w-[320px] sm:max-w-[420px]"
            title={`视觉模型: ${[modelInfo.provider, modelInfo.model].filter(Boolean).join(" / ")}`}
          >
            <Server size={11} className="text-cyan-400 shrink-0" />
            {modelInfo.provider && <span className="font-medium shrink-0">{modelInfo.provider}</span>}
            {modelInfo.provider && modelInfo.model && <span className="opacity-40 shrink-0">/</span>}
            {modelInfo.model && <span className="truncate">{modelInfo.model}</span>}
          </div>
        )}
        {displayImagePath && (
          <div className="text-[11.5px] font-mono text-inkdim/80 text-center max-w-md truncate px-2">
            目标图片: {displayImagePath}
          </div>
        )}
      </div>
    );
  }

  // 2. 失败状态
  if (ev.status === "failed" || ev.status === "denied" || ev.status === "timeout") {
    return (
      <div className="mt-2.5 rounded-xl border border-red-500/30 bg-red-500/10 p-3.5 text-red-300 space-y-2">
        <div className="font-medium text-[12.5px] flex items-center justify-between gap-1.5 text-red-400 flex-wrap">
          <div className="flex items-center gap-1.5">
            <ShieldAlert size={15} />
            <span>图像识别未完成 ({ev.status})</span>
          </div>
          {modelInfo && (modelInfo.provider || modelInfo.model) && (
            <span
              className="inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded bg-red-950/50 border border-red-500/30 text-red-300 max-w-[320px] sm:max-w-[420px]"
              title={`视觉模型: ${[modelInfo.provider, modelInfo.model].filter(Boolean).join(" / ")}`}
            >
              <Server size={11} className="shrink-0" />
              {modelInfo.provider && <span className="shrink-0">{modelInfo.provider}</span>}
              {modelInfo.provider && modelInfo.model && <span className="shrink-0">/</span>}
              {modelInfo.model && <span className="truncate">{modelInfo.model}</span>}
            </span>
          )}
        </div>
        <div className="text-[12px] font-mono whitespace-pre-wrap text-red-300/90 max-h-40 overflow-y-auto selection:bg-red-500/30">
          {ev.resultText || "未能获取到视觉分析结果"}
        </div>
      </div>
    );
  }

  return (
    <div className="mt-2.5 rounded-xl overflow-hidden border border-cyan-500/30 bg-panel2/70 shadow-sm space-y-0">
      {/* 顶部标题与元数据栏 */}
      <div className="p-3 border-b border-edge/60 bg-panel3/30 flex items-center justify-between gap-2 flex-wrap">
        <div className="flex items-center gap-2 flex-wrap">
          <span className="inline-flex items-center gap-1 text-[11px] font-medium text-cyan-400 bg-cyan-500/10 border border-cyan-500/20 px-2 py-0.5 rounded-md">
            <Eye size={12} />
            <span>视觉感知解析</span>
          </span>
          {modelInfo && (modelInfo.provider || modelInfo.model) && (() => {
            const p = modelInfo.provider;
            const m = modelInfo.model;
            const fullTitle = `视觉模型: ${[p, m].filter(Boolean).join(" / ")}`;
            return (
              <span
                className="inline-flex items-center gap-1 text-[10.5px] font-mono text-cyan-300 bg-cyan-500/10 border border-cyan-500/20 px-1.5 py-0.5 rounded-md max-w-[280px] sm:max-w-[380px]"
                title={fullTitle}
              >
                <Server size={11} className="text-cyan-400 shrink-0" />
                {p && <span className="font-medium shrink-0">{p}</span>}
                {p && m && <span className="opacity-40 shrink-0">/</span>}
                {m && <span className="truncate">{m}</span>}
              </span>
            );
          })()}
        </div>

        {contentText && (
          <button
            type="button"
            className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-panel3 hover:bg-edge text-inkdim hover:text-ink transition-colors text-[11px] cursor-pointer"
            onClick={handleCopyResult}
            title="复制识别分析全文"
          >
            {copiedResult ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
            <span>{copiedResult ? "已复制" : "复制分析"}</span>
          </button>
        )}
      </div>

      <div className="p-3 space-y-3">
        {/* 图片缩略图预览（若存在可用路径） */}
        {displayImagePath && (
          <div className="flex items-start gap-3 p-2.5 rounded-lg bg-black/30 border border-edge/40">
            <div
              className="relative group cursor-zoom-in shrink-0 w-24 h-24 rounded-md overflow-hidden bg-black/50 border border-edge/60 flex items-center justify-center"
              onClick={() =>
                setLightboxImage({
                  src: displayImagePath,
                  title: prompt || "目标图片",
                })
              }
              title="点击查看大图"
            >
              <SafeImage
                src={thumbnailPath || displayImagePath}
                alt="????"
                loading="lazy"
                decoding="async"
                className="w-full h-full object-cover group-hover:scale-105 transition-transform duration-200"
              />
              <div className="absolute inset-0 bg-black/40 opacity-0 group-hover:opacity-100 transition-opacity flex items-center justify-center">
                <ZoomIn size={16} className="text-white" />
              </div>
            </div>
            <div className="flex-1 min-w-0 space-y-1 text-[11.5px]">
              <div className="text-inkdim font-mono truncate" title={displayImagePath}>
                <span className="text-inkdim/60">路径:</span> {displayImagePath}
              </div>
              {p.prompt && (
                <div className="text-ink/90 italic line-clamp-2">
                  <span className="text-inkdim/60 not-italic">分析重点:</span> “{p.prompt}”
                </div>
              )}
            </div>
          </div>
        )}

        {/* 识别分析正文内容 */}
        {contentText && (
          <div className="text-[12.5px] leading-relaxed text-ink select-text bg-panel3/30 rounded-lg p-3 border border-edge/40">
            <Markdown content={contentText} />
          </div>
        )}
      </div>
    </div>
  );
}

export interface EffectiveToolInfo {
  name: string;
  params: Record<string, any>;
  subprocessId?: string;
  isExtended: boolean;
}

export function resolveEffectiveTool(ev: ToolEvent): EffectiveToolInfo {
  if (ev.toolName === "call_extended_tool" && ev.params?.tool_name) {
    const rawArgs = ev.params.tool_params ?? ev.params.arguments;
    let parsedArgs: Record<string, any> = {};
    if (typeof rawArgs === "string") {
      try {
        parsedArgs = JSON.parse(rawArgs);
      } catch {
        parsedArgs = {};
      }
    } else if (rawArgs && typeof rawArgs === "object") {
      parsedArgs = rawArgs as Record<string, any>;
    }
    const innerSubId = ev.subprocessId || ev.params.subprocess_id || parsedArgs.subprocess_id;
    return {
      name: String(ev.params.tool_name),
      params: parsedArgs,
      subprocessId: innerSubId ? String(innerSubId) : undefined,
      isExtended: true,
    };
  }
  return {
    name: ev.toolName,
    params: (ev.params || {}) as Record<string, any>,
    subprocessId: ev.subprocessId || ev.params?.subprocess_id ? String(ev.subprocessId || ev.params?.subprocess_id) : undefined,
    isExtended: false,
  };
}

export const ToolCard = memo(function ToolCard({
  ev,
  isTurnRunning,
  isCurrentTurn,
}: {
  ev: ToolEvent;
  isTurnRunning?: boolean;
  isCurrentTurn?: boolean;
}) {
  const effective = resolveEffectiveTool(ev);
  const normalizedEv: ToolEvent = effective.isExtended
    ? {
        ...ev,
        toolName: effective.name,
        subprocessId: effective.subprocessId,
        params: { ...effective.params, subprocess_id: effective.subprocessId },
      }
    : ev;

  if (effective.name === "spawn_subprocess" || effective.name === "spawn_subagent") {
    return <SubprocessBranchTree event={normalizedEv} />;
  }

  const output = useStore((s) => s.toolOutputs[ev.id]);
  // 渲染期只保留尾部 200 行：长命令输出可达 KB~MB 级，split/join 全串开销明显。
  // 原先直接写在 JSX 里导致每次渲染（含父级计时 tick 引发的重渲染）都要重算一遍，
  // 现改为 useMemo，仅在 output 真正变化时计算。
  const outputTail = useMemo(() => {
    if (!output) return "";
    return output.split("\n").slice(-200).join("\n");
  }, [output]);
  const killCommand = useStore((s) => s.killCommand);
  const pushToast = useStore((s) => s.pushToast);
  const setLightboxImage = useStore((s) => s.setLightboxImage);
  const storeIsRunning = useStore((s) => (s.currentId ? s.runStatus[s.currentId] === "running" : false));
  const isRunning = isTurnRunning !== undefined ? isTurnRunning : storeIsRunning;
  const lastRunOutcome = useStore((s) => (s.currentId ? s.lastRunOutcome[s.currentId] : undefined));
  const [terminating, setTerminating] = useState(false);
  const [copied, setCopied] = useState(false);
  const title = paramTitle(normalizedEv);
  const label = TOOL_LABELS[effective.name] ?? (effective.isExtended ? `扩展: ${effective.name}` : ev.toolName);
  const isCommandTool = effective.name === "run_command";
  const commandText = isCommandTool ? String(effective.params?.command ?? "") : "";
  const isImageTool = effective.name === "generate_image";
  const imagePrompt = isImageTool ? String(effective.params?.prompt ?? "") : "";
  const isPlanTool = ["create_plan", "update_plan", "switch_plan"].includes(effective.name);
  const isVisionTool = effective.name === "recognize_image";
  const isDecisionTool = ["judge_decision", "choice_decision", "score_decision"].includes(effective.name);
  const isCollabTool = ["dispatch_collaborator", "wait_collaborators", "wait_subprocesses", "wait_subagents"].includes(effective.name);
  const needsModelInfo = isImageTool || isVisionTool || isDecisionTool;

  // 关键解耦：只有生图/识图/决策工具才解析模型信息，常规工具不提取；使用等值判定切断无关配置变更导致的重渲染风暴
  const toolModelInfo = useStore(
    (s) => {
      if (!needsModelInfo) return null;
      const sess = s.currentId ? s.sessions.find((x) => x.id === s.currentId) : null;
      return extractToolModelInfo(ev, s.settings, sess);
    },
    (prev, next) => {
      if (prev === next) return true;
      if (!prev || !next) return false;
      return prev.provider === next.provider && prev.model === next.model;
    }
  );

  // 计划工具、生图工具、识图工具、决策工具与协作者工件卡片执行中/成功默认展开，失败默认收起；其他工具默认收起
  const [expanded, setExpanded] = useState(() => {
    if (isImageTool || isVisionTool || isPlanTool || isDecisionTool || isCollabTool) {
      return ev.status !== "failed" && ev.status !== "timeout" && ev.status !== "denied";
    }
    return false;
  });

  // 当生图/识图/决策/协同工件状态在执行或流转中变为失败时，自动收起卡片；成功展开；计划操作若流转失败也自动收起
  useEffect(() => {
    if (isImageTool || isVisionTool || isDecisionTool || isCollabTool) {
      if (ev.status === "failed" || ev.status === "timeout" || ev.status === "denied") {
        setExpanded(false);
      } else if (ev.status === "success") {
        setExpanded(true);
      }
    } else if (isPlanTool) {
      if (ev.status === "failed" || ev.status === "timeout" || ev.status === "denied") {
        setExpanded(false);
      }
    }
  }, [isImageTool, isVisionTool, isPlanTool, isDecisionTool, isCollabTool, ev.status]);

  /* ==========================================================================
   * 工具实时耗时（2026-12-25）
   *
   * 计时基准取工具事件自身 createdAt（后端落库时间戳，非前端渲染时刻），因此：
   * - 切换会话 / 关闭浮窗再打开，计时不会归零；
   * - 卡片收起时徽标里的时间照常跳动，无需展开也能看到命令跑了多久。
   *
   * 结束态耗时只记录「本会话内亲眼观测到的 运行→结束 跃迁」（observedMs）。
   * 绝不拿历史消息的 createdAt 与当前时间相减 —— 那会把三天前的旧命令算成「跑了三天」。
   * ======================================================================== */
  const toolStartTs = useMemo(() => {
    const t = new Date(ev.createdAt).getTime();
    return isNaN(t) ? null : t;
  }, [ev.createdAt]);

  const isToolLive = ev.status === "running" || ev.status === "pending_approval";
  const liveToolMs = useElapsedMs(toolStartTs, isToolLive);

  const [observedToolMs, setObservedToolMs] = useState<number | null>(null);
  const prevToolStatusRef = useRef(ev.status);
  useEffect(() => {
    const prev = prevToolStatusRef.current;
    prevToolStatusRef.current = ev.status;
    const prevLive = prev === "running" || prev === "pending_approval";
    if (isToolLive) {
      setObservedToolMs(null);
      return;
    }
    if (prevLive && toolStartTs != null) {
      setObservedToolMs(Math.max(0, Date.now() - toolStartTs));
    }
  }, [ev.status, isToolLive, toolStartTs]);

  const toolElapsedMs = isToolLive ? liveToolMs : observedToolMs;

  const generatedImagePath = useMemo(() => {
    if (effective.name !== "generate_image" || !ev.resultText) return null;
    const match = ev.resultText.match(/!\[.*?\]\((.*?)\)/);
    if (match) return match[1];
    const pathMatch = ev.resultText.match(/保存路径:\s*`?([^`\n]+)`?/);
    return pathMatch ? pathMatch[1].trim() : null;
  }, [effective.name, ev.resultText]);

  const imageMetadata = useMemo(() => {
    if (!isImageTool || !ev.resultText) return null;
    const text = ev.resultText;

    const parsedModel = parseProviderAndModelFromText(text);
    const pathMatch = text.match(/保存路径:\s*`?([^`\n]+)`?/);
    const sizeMatch = text.match(/分辨率:\s*([^\n]+)/);
    const kbMatch = text.match(/大小:\s*([^\n]+)/);

    return {
      imagePath: generatedImagePath || (pathMatch ? pathMatch[1].trim() : null),
      provider: parsedModel?.provider || toolModelInfo?.provider || null,
      model: parsedModel?.model || toolModelInfo?.model || null,
      resolution: sizeMatch ? sizeMatch[1].trim() : (ev.params?.size ? String(ev.params.size) : null),
      fileSize: kbMatch ? kbMatch[1].trim() : null,
    };
  }, [isImageTool, ev.resultText, generatedImagePath, ev.params, toolModelInfo]);

  const handleCopyCommand = (e: React.MouseEvent) => {
    e.stopPropagation();
    const textToCopy = commandText || title;
    if (!textToCopy) return;
    navigator.clipboard.writeText(textToCopy).then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
        pushToast("命令行已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  const handleCopyPrompt = (e: React.MouseEvent) => {
    e.stopPropagation();
    const textToCopy = imagePrompt || title;
    if (!textToCopy) return;
    navigator.clipboard.writeText(textToCopy).then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
        pushToast("提示词已复制到剪贴板");
      },
      () => pushToast("复制失败")
    );
  };

  const handleKill = async (e: React.MouseEvent) => {
    e.stopPropagation();
    if (terminating) return;
    setTerminating(true);
    try {
      await killCommand(ev.id);
    } catch {
      setTerminating(false);
    }
  };


  const currentWorkspace = useStore(
    (s) =>
      s.sessions.find((x) => x.id === s.currentId)?.workspacePath ||
      s.draft?.workspacePath ||
      s.settings.lastWorkspacePath ||
      ""
  );
  const filePath = ev.params?.path ? String(ev.params.path) : "";

  const handleOpenFileViewer = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!filePath) return;
    const cleanRel = filePath.replace(/\\/g, "/");
    const fileName = cleanRel.split("/").pop() || "文件";
    const absPath =
      /^[a-zA-Z]:\//.test(cleanRel) || cleanRel.startsWith("/")
        ? cleanRel
        : currentWorkspace
        ? `${currentWorkspace.replace(/\\/g, "/")}/${cleanRel.replace(/^\.\//, "")}`
        : cleanRel;

    ipc.openFileViewer({
      id: `file:${absPath}`,
      type: "file",
      title: fileName,
      subtitle: cleanRel,
      path: absPath,
      workspacePath: currentWorkspace,
    });
  };

  const handleOpenDiffViewer = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!filePath) return;
    const cleanRel = filePath.replace(/\\/g, "/");
    const fileName = cleanRel.split("/").pop() || "文件";
    const absPath =
      /^[a-zA-Z]:\//.test(cleanRel) || cleanRel.startsWith("/")
        ? cleanRel
        : currentWorkspace
        ? `${currentWorkspace.replace(/\\/g, "/")}/${cleanRel.replace(/^\.\//, "")}`
        : cleanRel;

    ipc.openFileViewer({
      id: `diff:${absPath}`,
      type: "diff",
      title: `Diff: ${fileName}`,
      subtitle: cleanRel,
      path: absPath,
      diffSource: "git",
      oldContent: ev.params?.old_string ? String(ev.params.old_string) : undefined,
      newContent: ev.params?.new_string ? String(ev.params.new_string) : undefined,
      workspacePath: currentWorkspace,
    });
  };

  // 提取方案文件的物理路径（.harness/plans/*.md）
  const resolvedPlanFilePath = useMemo(() => {
    if (!["create_plan", "update_plan", "switch_plan", "read_plan"].includes(effective.name)) {
      return null;
    }
    // 1. 显式参数传递（如 params 中注入 plan_file_path / planFilePath / path）
    if (effective.params?.plan_file_path) return String(effective.params.plan_file_path);
    if (effective.params?.planFilePath) return String(effective.params.planFilePath);
    if (typeof effective.params?.path === "string" && (ev.params.path.includes(".harness/plans/") || ev.params.path.includes(".harness\\plans\\"))) {
      return ev.params.path.replace(/\\/g, "/");
    }
    // 2. 从 resultText 中提取，支持 Windows 反斜杠、全路径、相对路径
    if (ev.resultText) {
      const normalized = ev.resultText.replace(/\\/g, "/");
      const match = normalized.match(/(?:\.harness\/plans\/|plans\/)([^`\s\n"'<>]+\.md)/i);
      if (match) return `.harness/plans/${match[1]}`;
    }
    return null;
  }, [effective.name, ev.resultText, effective.params]);

  const currentSessionId = useStore((s) => s.currentId);

  const handleOpenPlanFile = async (e: React.MouseEvent) => {
    e.stopPropagation();
    if (ev.status === "running") {
      pushToast("方案文档生成中，落盘后即可打开查看");
      return;
    }
    let targetRel = resolvedPlanFilePath;
    // 3. 兜底策略：若未能静态解析出路径，异步查询当前会话的活动计划文件
    if (!targetRel && currentSessionId) {
      try {
        const active = await ipc.getActivePlan(currentSessionId);
        if (active?.filename) {
          targetRel = `.harness/plans/${active.filename}`;
        }
      } catch {
        // ignore
      }
    }
    if (!targetRel) {
      pushToast("未找到生成的方案文件路径，请确认计划是否已成功创建");
      return;
    }
    const cleanRel = targetRel.replace(/\\/g, "/");
    const absPath =
      /^[a-zA-Z]:\//.test(cleanRel) || cleanRel.startsWith("/")
        ? cleanRel
        : currentWorkspace
          ? `${currentWorkspace.replace(/\\/g, "/").replace(/\/$/, "")}/${cleanRel.replace(/^\//, "")}`
          : cleanRel;
    const fileName = cleanRel.split("/").pop() || "任务方案.md";

    ipc.openFileViewer({
      id: `file:${absPath}`,
      type: "file",
      title: String(ev.params?.title ? `${ev.params.title}.md` : fileName),
      path: absPath,
      workspacePath: currentWorkspace,
      sessionId: currentSessionId || undefined,
    });
  };

  const handleFocusFloating = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (effective.name === "todo") {
      useStore.getState().setFocusFloatingTaskId({
        eventId: ev.id,
      });
      return;
    }

    const filename = resolvedPlanFilePath ? resolvedPlanFilePath.replace(/\\/g, "/").split("/").pop() : undefined;
    let planId = effective.params?.plan_id ? String(effective.params.plan_id) : undefined;
    let title = effective.params?.title ? String(effective.params.title) : undefined;

    if (!planId && ev.resultText) {
      const idMatch = ev.resultText.match(/(?:活动计划ID|计划ID|plan_id)[:：\s`]+([a-zA-Z0-9_\-]+)/i);
      if (idMatch) planId = idMatch[1];
    }
    if (!title && ev.resultText) {
      const titleMatch = ev.resultText.match(/【([^】]+)】/);
      if (titleMatch) title = titleMatch[1];
    }

    useStore.getState().setFocusFloatingTaskId({
      eventId: ev.id,
      planId,
      filename,
      title,
    });
  };

  // 提取子任务/协作者交付报告工件的物理路径列表（.harness/subtasks/*_report.md），支持单任务与多任务并行返回
  const resolvedSubtaskReports = useMemo(() => {
    if (!["wait_subprocesses", "wait_subagents", "wait_collaborators"].includes(effective.name)) {
      return [];
    }
    if (!ev.resultText) return [];

    const text = ev.resultText.replace(/\\/g, "/");
    const items: { title: string; role?: string; relPath: string; absPath: string; fileName: string }[] = [];

    // 1. 尝试按多任务 section 分割匹配
    const sections = text.split(/(?=###\s+(?:协同子\s*Agent|协作者|子进程):)/i);

    for (const sec of sections) {
      const headerMatch = sec.match(/###\s+(?:协同子\s*Agent|协作者|子进程):\s*([^(]+?)(?:\s*\(([^)]+)\))?(?:\n|$)/i);
      const pathMatch = sec.match(/(?:\.harness\/subtasks\/)([^`\s\n"'<>]*_report\.md)/i);
      if (pathMatch) {
        const relPath = `.harness/subtasks/${pathMatch[1]}`;
        const fileName = pathMatch[1].split("/").pop() || "子任务交付报告.md";
        const absPath =
          /^[a-zA-Z]:\//.test(relPath) || relPath.startsWith("/")
            ? relPath
            : currentWorkspace
              ? `${currentWorkspace.replace(/\\/g, "/").replace(/\/$/, "")}/${relPath.replace(/^\//, "")}`
              : relPath;

        items.push({
          title: headerMatch ? headerMatch[1].trim() : fileName.replace(/_report\.md$/, ""),
          role: headerMatch && headerMatch[2] ? headerMatch[2].trim() : undefined,
          relPath,
          absPath,
          fileName,
        });
      }
    }

    // 2. 兜底回退：如果没分出 section，但有 _report.md 匹配，进行全局捕获
    if (items.length === 0) {
      const globalRegex = /(?:\.harness\/subtasks\/)([^`\s\n"'<>]*_report\.md)/gi;
      let m;
      while ((m = globalRegex.exec(text)) !== null) {
        const relPath = `.harness/subtasks/${m[1]}`;
        const fileName = m[1].split("/").pop() || "子任务交付报告.md";
        const absPath =
          /^[a-zA-Z]:\//.test(relPath) || relPath.startsWith("/")
            ? relPath
            : currentWorkspace
              ? `${currentWorkspace.replace(/\\/g, "/").replace(/\/$/, "")}/${relPath.replace(/^\//, "")}`
              : relPath;

        if (!items.some((it) => it.relPath === relPath)) {
          items.push({
            title: fileName.replace(/_report\.md$/, ""),
            relPath,
            absPath,
            fileName,
          });
        }
      }
    }

    return items;
  }, [effective.name, ev.resultText, currentWorkspace]);

  // 提取子任务/协作者任务知识交接书工件的物理路径（.harness/subtasks/*_knowledge.md）
  const resolvedSubtaskKnowledgePath = useMemo(() => {
    if (!["spawn_subprocess", "spawn_subagent", "dispatch_collaborator"].includes(effective.name)) {
      return null;
    }
    if (ev.resultText) {
      const normalized = ev.resultText.replace(/\\/g, "/");
      const match = normalized.match(/(?:\.harness\/subtasks\/)([^`\s\n"'<>]*_knowledge\.md)/i);
      if (match) return `.harness/subtasks/${match[1]}`;
    }
    return null;
  }, [effective.name, ev.resultText]);

  const handleOpenSubtaskKnowledge = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!resolvedSubtaskKnowledgePath) return;
    const cleanRel = resolvedSubtaskKnowledgePath.replace(/\\/g, "/");
    const absPath =
      /^[a-zA-Z]:\//.test(cleanRel) || cleanRel.startsWith("/")
        ? cleanRel
        : currentWorkspace
          ? `${currentWorkspace.replace(/\\/g, "/").replace(/\/$/, "")}/${cleanRel.replace(/^\//, "")}`
          : cleanRel;
    const fileName = cleanRel.split("/").pop() || "任务知识交接书.md";

    ipc.openFileViewer({
      id: `file:${absPath}`,
      type: "file",
      title: `任务交接书: ${fileName}`,
      path: absPath,
      workspacePath: currentWorkspace,
      sessionId: currentSessionId || undefined,
    });
  };

  // 提取长期认知记忆文档（.harness/memory/...）的物理文件路径
  const resolvedMemoryFilePath = useMemo(() => {
    if (!["record_memory", "read_memory"].includes(effective.name)) {
      return null;
    }
    // 1. 显式参数传递（如 params 中注入 memory_file_path / memoryFilePath / path）
    if (effective.params?.memory_file_path) return String(effective.params.memory_file_path);
    if (effective.params?.memoryFilePath) return String(effective.params.memoryFilePath);
    if (typeof effective.params?.path === "string" && (ev.params.path.includes(".harness/memory/") || ev.params.path.includes(".harness\\memory\\"))) {
      return ev.params.path.replace(/\\/g, "/");
    }
    // 2. 从 resultText 中提取
    if (ev.resultText) {
      const normalized = ev.resultText.replace(/\\/g, "/");
      const match = normalized.match(/(?:\.harness\/memory\/|memory\/)([^`\s\n"'<>。]+\.md)/i);
      if (match) return `.harness/memory/${match[1]}`;
    }
    // 3. 根据工具参数反推路径
    if (effective.name === "record_memory") {
      const cat = effective.params?.category ? String(effective.params.category).trim() : "";
      if (cat === "profile" || cat === "tech_stack") {
        return ".harness/memory/profile.md";
      }
      if (cat === "convention" || cat === "notes") {
        return ".harness/memory/conventions.md";
      }
      const title = effective.params?.title ? String(effective.params.title).trim() : "";
      if (title) {
        const slug = title
          .split("")
          .map((c) => (/[\p{L}\p{N}\-_]/u.test(c) ? c : "-"))
          .join("")
          .replace(/-+/g, "-")
          .replace(/^-|-$/g, "");
        const finalSlug = slug || "memory-item";
        return `.harness/memory/digests/${finalSlug}.md`;
      }
    } else if (effective.name === "read_memory") {
      const topic = effective.params?.topic ? String(effective.params.topic).trim() : "";
      if (topic === "profile" || topic === "tech_stack") {
        return ".harness/memory/profile.md";
      }
      if (topic === "conventions" || topic === "convention") {
        return ".harness/memory/conventions.md";
      }
      if (topic) {
        const slug = topic
          .split("")
          .map((c) => (/[\p{L}\p{N}\-_]/u.test(c) ? c : "-"))
          .join("")
          .replace(/-+/g, "-")
          .replace(/^-|-$/g, "");
        const finalSlug = slug || "memory-item";
        return `.harness/memory/digests/${finalSlug}.md`;
      }
    }
    return null;
  }, [effective.name, ev.resultText, effective.params]);

  const handleOpenMemoryFile = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (ev.status === "running") {
      pushToast("记忆处理中，完成后即可打开查看");
      return;
    }
    if (!resolvedMemoryFilePath) {
      pushToast("未找到对应的记忆文件路径");
      return;
    }
    const cleanRel = resolvedMemoryFilePath.replace(/\\/g, "/");
    const absPath =
      /^[a-zA-Z]:\//.test(cleanRel) || cleanRel.startsWith("/")
        ? cleanRel
        : currentWorkspace
          ? `${currentWorkspace.replace(/\\/g, "/").replace(/\/$/, "")}/${cleanRel.replace(/^\//, "")}`
          : cleanRel;
    const fileName = cleanRel.split("/").pop() || "记忆档案.md";

    ipc.openFileViewer({
      id: `file:${absPath}`,
      type: "file",
      title: String(ev.params?.title ? `${ev.params.title}.md` : fileName),
      subtitle: cleanRel,
      path: absPath,
      workspacePath: currentWorkspace,
      sessionId: currentSessionId || undefined,
    });
  };

  const showOutput = ev.status === "running" && output !== undefined;
  const showResult =
    !isImageTool &&
    !isVisionTool &&
    !["record_memory", "read_memory", "create_plan", "update_plan", "switch_plan"].includes(effective.name) &&
    !!ev.resultText &&
    (ev.status === "success" || ev.status === "failed" || ev.status === "timeout" || ev.status === "denied");

  return (
    <div
      id={`tool-${ev.id}`}
      data-tool-event-id={ev.id}
      className={`border rounded-xl bg-panel2/80 hover:bg-panel2 px-3 py-2.5 transition-all shadow-sm ${
        ev.status === "pending_approval" ? "border-amber-500/50 ring-1 ring-amber-500/20" : "border-edge/80"
      } ${ev.revertedAt ? "opacity-60" : ""}`}
    >
      <div
        role="button"
        tabIndex={0}
        className="w-full flex items-center gap-2 text-left select-none cursor-pointer"
        onClick={() => setExpanded(!expanded)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setExpanded(!expanded);
          }
        }}
        title={expanded ? "收起" : "展开"}
      >
        <ChevronRight
          size={13}
          className={`transition-transform duration-150 text-inkdim shrink-0 ${expanded ? "rotate-90" : ""}`}
        />
        <ToolIcon name={effective.name} />
        <div className="flex items-center gap-1.5 shrink-0">
          <span className="text-[12px] text-ink font-medium">{label}</span>
          {toolCategoryBadge(effective.name)}
        </div>

        {effective.name !== "todo" && (
          <span
            className="text-[12px] font-mono text-inkdim truncate flex-1 min-w-0"
            title={title}
          >
            {title}
          </span>
        )}
        <div className="ml-auto flex items-center gap-1.5 shrink-0">
          {isCommandTool && commandText && (
            <button
              type="button"
              className="p-1 rounded hover:bg-panel3 text-inkdim hover:text-ink transition-colors"
              title="复制命令行"
              onClick={handleCopyCommand}
            >
              {copied ? <Check size={12} className="text-green-400" /> : <Copy size={12} />}
            </button>
          )}
          {isImageTool && (imagePrompt || title) && (
            <button
              type="button"
              className="p-1 rounded hover:bg-panel3 text-inkdim hover:text-ink transition-colors"
              title="复制提示词"
              onClick={handleCopyPrompt}
            >
              {copied ? <Check size={12} className="text-green-400" /> : <Copy size={12} />}
            </button>
          )}
          {effective.name === "run_command" && ev.status === "running" && (
            <button
              type="button"
              className="text-[10px] px-2 py-0.5 rounded bg-red-600/80 hover:bg-red-500 text-white disabled:opacity-50 disabled:cursor-not-allowed transition-all"
              title={terminating ? "正在终止进程…" : "终止进程"}
              disabled={terminating}
              onClick={handleKill}
            >
              {terminating ? "终止中…" : "终止"}
            </button>
          )}
          {effective.name === "read_file" && filePath && (
            <button
              type="button"
              className="inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded bg-blue-500/10 hover:bg-blue-500/20 text-blue-300 transition-colors"
              title="在独立窗体中查看文件全文"
              onClick={handleOpenFileViewer}
            >
              <FileText size={11} />
              <span>查看</span>
            </button>
          )}
          {(effective.name === "write_file" || effective.name === "edit_file") && filePath && (
            <button
              type="button"
              className="inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded bg-amber-500/10 hover:bg-amber-500/20 text-amber-300 transition-colors cursor-pointer"
              title="在独立窗体中查看文件变更对比 (Diff)"
              onClick={handleOpenDiffViewer}
            >
              <GitCompare size={11} />
              <span>对比 Diff</span>
            </button>
          )}
          {["create_plan", "update_plan", "switch_plan", "read_plan"].includes(effective.name) && (
            <button
              type="button"
              className={`inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded transition-colors ${
                ev.status === "running"
                  ? "bg-panel3 text-inkdim/50 cursor-not-allowed"
                  : "bg-emerald-500/10 hover:bg-emerald-500/20 text-emerald-300 cursor-pointer"
              }`}
              title={
                ev.status === "running"
                  ? "方案文档生成中，落盘后即可打开"
                  : "以 Markdown 文件打开并可手动调整方案"
              }
              onClick={handleOpenPlanFile}
              disabled={ev.status === "running"}
            >
              <CheckSquare size={11} />
              <span>{ev.status === "running" ? "方案生成中..." : "方案文档 (MD)"}</span>
            </button>
          )}
          {(effective.name === "todo" || ["create_plan", "update_plan", "switch_plan"].includes(effective.name)) && (
            <button
              type="button"
              className="inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded bg-purple-500/10 hover:bg-purple-500/20 text-purple-300 transition-colors cursor-pointer border border-purple-500/30"
              title="在右侧浮窗中锁定查看并跟踪该任务"
              onClick={handleFocusFloating}
            >
              <CheckSquare size={11} />
              <span>浮窗查看</span>
            </button>
          )}
          {["record_memory", "read_memory"].includes(effective.name) && resolvedMemoryFilePath && (
            <button
              type="button"
              className={`inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded transition-colors ${
                ev.status === "running"
                  ? "bg-panel3 text-inkdim/50 cursor-not-allowed border border-edge/40"
                  : "bg-teal-500/10 hover:bg-teal-500/20 text-teal-300 cursor-pointer border border-teal-500/30"
              }`}
              title={
                ev.status === "running"
                  ? "记忆处理中，落盘后即可打开查看"
                  : "在独立窗体中查看记忆文档 (Markdown)"
              }
              onClick={handleOpenMemoryFile}
              disabled={ev.status === "running"}
            >
              <BookOpen size={11} />
              <span>{ev.status === "running" ? "保存中..." : "查看记忆"}</span>
            </button>
          )}
          {statusBadge(ev.status, ev.revertedAt, toolElapsedMs)}
          {ev.approvalScope && ev.approvalScope !== "none" && ev.status !== "pending_approval" && (
            <span className="text-[10px] text-inkdim shrink-0">
              ({ev.approvalScope === "mode" ? "完全访问" : ev.approvalScope === "once" ? "一次放行" : ev.approvalScope === "harness_whitelist" ? "系统白名单" : "会话规则"})
            </span>
          )}
        </div>
      </div>

      {effective.name === "todo" && Array.isArray(effective.params?.todos) && (
        <TodoList
          todos={effective.params.todos}
          isRunning={isRunning}
          lastRunOutcome={lastRunOutcome}
          isCurrentTurn={isCurrentTurn}
        />
      )}

      {/* 展开时：若是方案计划工具，展示专用计划卡片 */}
      {expanded && ["create_plan", "update_plan", "switch_plan"].includes(effective.name) && (
        <PlanCardView
          ev={normalizedEv}
          onOpenPlan={handleOpenPlanFile}
          planFilePath={resolvedPlanFilePath}
        />
      )}

      {/* 审批条是交互入口，保持常显 */}
      {ev.status === "pending_approval" && <ApprovalSection ev={ev} />}

      {/* 展开时：若是记忆工具，展示专用记忆卡片 */}
      {expanded && ["record_memory", "read_memory"].includes(effective.name) && (
        <MemoryCardView
          ev={normalizedEv}
          onOpenMemory={handleOpenMemoryFile}
          memoryFilePath={resolvedMemoryFilePath}
        />
      )}

      {/* 展开时：若是生图工具，展示专用生图成果与提示词卡片 */}
      {expanded && isImageTool && (
        <ImageToolView
          ev={ev}
          imagePath={generatedImagePath}
          prompt={imagePrompt || title}
          metadata={imageMetadata}
          modelInfo={toolModelInfo}
        />
      )}

      {/* 展开时：若是识图工具，展示专用视觉感知解析卡片 */}
      {expanded && isVisionTool && (
        <VisionRecognizeView ev={ev} modelInfo={toolModelInfo} />
      )}

      {/* 展开时：若是执行命令，先展示完整的命令行（带复制按钮与完整换行支持） */}
      {expanded && isCommandTool && commandText && (
        <div className="mt-2.5 rounded-lg border border-edge/60 bg-[#111114] overflow-hidden">
          <div className="flex items-center justify-between px-3 py-1.5 bg-panel3/40 border-b border-edge/40 text-[11px] text-inkdim select-none">
            <span className="flex items-center gap-1.5 font-medium text-inkdim">
              <Terminal size={12} className="text-emerald-400" />
              <span>完整命令行</span>
            </span>
            <button
              type="button"
              className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-panel3 hover:bg-edge hover:text-ink text-inkdim transition-colors text-[11px]"
              onClick={handleCopyCommand}
              title="复制命令行"
            >
              {copied ? <Check size={12} className="text-green-400" /> : <Copy size={12} />}
              <span>{copied ? "已复制" : "复制"}</span>
            </button>
          </div>
          <pre className="p-3 text-[12px] font-mono text-emerald-300/90 whitespace-pre-wrap break-all select-text max-h-48 overflow-y-auto selection:bg-emerald-500/30">
            {commandText}
          </pre>
        </div>
      )}

      {expanded && showOutput && (
        <div className="mt-2">
          {/* 实时输出头部：命令执行中时给出「已运行 mm:ss」，滚动查看流式输出时不丢时间感知 */}
          <div className="flex items-center justify-between px-2 py-1 rounded-t-md bg-[#111114] border border-b-0 border-edge/60 text-[11px] select-none">
            <span className="flex items-center gap-1.5 text-inkdim">
              <Terminal size={11} className="text-emerald-400/80" />
              <span>实时输出</span>
            </span>
            {isToolLive ? (
              <span className="inline-flex items-center gap-1 text-blue-400 font-mono tabular-nums">
                <Clock size={10} className="animate-spin" />
                <span>{formatClock(liveToolMs)}</span>
              </span>
            ) : toolElapsedMs != null && toolElapsedMs > 0 ? (
              <span className="inline-flex items-center gap-1 text-inkdim/70 font-mono tabular-nums">
                <Clock size={10} />
                <span>{formatDuration(toolElapsedMs)}</span>
              </span>
            ) : null}
          </div>
          <pre className="text-[12px] font-mono whitespace-pre-wrap bg-[#111114] rounded-b-md p-2 max-h-40 overflow-y-auto text-inkdim border border-edge/60">
            {outputTail}
          </pre>
        </div>
      )}

      {/* 展开时：若是决策工具，展示专用决策卡片 */}
      {expanded && ["judge_decision", "choice_decision", "score_decision"].includes(effective.name) && (
        <DecisionCardView ev={normalizedEv} modelInfo={toolModelInfo} />
      )}

      {/* 浏览器鉴权拦截 HITL 交互卡片 */}
      {effective.name.startsWith("browser_") && ev.resultText && (ev.resultText.includes("鉴权拦截提示") || ev.resultText.includes("未登录或鉴权已失效") || ev.resultText.includes("Unauthenticated")) && (
        <AuthCard
          sessionId={currentSessionId || ""}
          reason={
            ev.resultText.match(/原因:\s*`?([^`,\n]+)`?/)?.[1] ||
            "页面处于未登录或鉴权已失效状态"
          }
          targetUrl={
            ev.resultText.match(/当前URL:\s*`?([^`,\n]+)`?/)?.[1] ||
            ev.params?.url
          }
        />
      )}

      {/* 展开时：若是派发协作者或派生子任务，展示专用任务交接文档单行卡片 */}
      {expanded &&
        (effective.name === "dispatch_collaborator" || effective.name === "spawn_subagent" || effective.name === "spawn_subprocess") &&
        resolvedSubtaskKnowledgePath && (
          <div className="mt-2.5 rounded-lg border border-indigo-500/25 bg-panel3/30 overflow-hidden">
            <div className="flex items-center justify-between px-3 py-1.5 bg-panel3/40 border-b border-edge/40 text-[11px] text-inkdim select-none">
              <span className="flex items-center gap-1.5 font-medium text-blue-400">
                <FileText size={12} />
                <span>任务知识交接文档</span>
              </span>
              <span className="text-[10px] text-inkdim/70">只读查阅 · 点击在右侧抽屉打开</span>
            </div>
            <div className="flex items-center justify-between gap-2 px-3 py-1.5 hover:bg-panel3/70 transition-colors text-[11.5px]">
              <div className="flex items-center gap-2 min-w-0 flex-1">
                <span className="font-medium text-ink truncate max-w-[200px]" title={title}>
                  {title || "协作者交接文档"}
                </span>
                <span className="font-mono text-[10.5px] text-inkdim/60 truncate hidden sm:inline" title={resolvedSubtaskKnowledgePath}>
                  {resolvedSubtaskKnowledgePath}
                </span>
              </div>
              <button
                type="button"
                onClick={handleOpenSubtaskKnowledge}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-blue-500/15 hover:bg-blue-500/25 text-blue-400 border border-blue-500/30 text-[11px] font-medium transition-colors shrink-0 cursor-pointer shadow-xs"
                title="在右侧独立抽屉中查看任务知识交接文档"
              >
                <FileText size={10} />
                <span>查看交接书</span>
              </button>
            </div>
          </div>
        )}

      {/* 展开时：若是等待子任务/协作者汇聚且已产出报告，展示专用交付报告单行卡片（仅在完成后统一展示） */}
      {expanded &&
        ["wait_subprocesses", "wait_subagents", "wait_collaborators"].includes(effective.name) &&
        ev.status !== "running" &&
        ev.status !== "pending_approval" &&
        resolvedSubtaskReports.length > 0 && (
          <div className="mt-2.5 rounded-lg border border-emerald-500/25 bg-emerald-950/10 overflow-hidden">
            <div className="flex items-center justify-between px-3 py-1.5 bg-panel3/40 border-b border-edge/40 text-[11px] text-inkdim select-none">
              <span className="flex items-center gap-1.5 font-medium text-emerald-400">
                <FileText size={12} />
                <span>协同任务交付报告 {resolvedSubtaskReports.length > 1 ? `(${resolvedSubtaskReports.length})` : ""}</span>
              </span>
              <span className="text-[10px] text-inkdim/70">只读查阅 · 点击在右侧抽屉打开</span>
            </div>
            <div className="divide-y divide-edge/30">
              {resolvedSubtaskReports.map((rep, idx) => (
                <div
                  key={rep.relPath || idx}
                  className="flex items-center justify-between gap-2 px-3 py-1.5 hover:bg-panel3/70 transition-colors text-[11.5px]"
                >
                  <div className="flex items-center gap-2 min-w-0 flex-1">
                    {rep.role && (
                      <span className="px-1.5 py-0.5 rounded text-[10px] font-medium border text-indigo-400 bg-indigo-500/10 border-indigo-500/30 shrink-0">
                        {rep.role}
                      </span>
                    )}
                    <span className="font-medium text-ink truncate max-w-[160px] sm:max-w-[220px]" title={rep.title}>
                      {rep.title}
                    </span>
                    <span className="font-mono text-[10.5px] text-inkdim/60 truncate hidden sm:inline" title={rep.relPath}>
                      {rep.relPath}
                    </span>
                  </div>

                  <button
                    type="button"
                    onClick={(e) => {
                      e.stopPropagation();
                      ipc.openFileViewer({
                        id: `file:${rep.absPath}`,
                        type: "file",
                        title: `交付报告: ${rep.fileName}`,
                        path: rep.absPath,
                        workspacePath: currentWorkspace,
                        sessionId: currentSessionId || undefined,
                      });
                    }}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-emerald-500/15 hover:bg-emerald-500/25 text-emerald-400 border border-emerald-500/30 text-[11px] font-medium transition-colors shrink-0 cursor-pointer shadow-xs"
                    title={`在右侧独立抽屉中查看交付报告 (${rep.fileName})`}
                  >
                    <Search size={10} />
                    <span>查看报告</span>
                  </button>
                </div>
              ))}
            </div>
          </div>
        )}

      {expanded && showResult && !["judge_decision", "choice_decision", "score_decision"].includes(effective.name) && (
        <CollapsibleResult text={ev.resultText!} />
      )}
    </div>
  );
});
