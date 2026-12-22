import { useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { ipc } from "../ipc";
import { useStore } from "../store";
import { dirName, samePath, type Project, type ProjectLink, type PlanMode } from "../types";
import { askConfirm } from "./PromptModal";
import { Markdown } from "./Markdown";
import { ModalActions, ModalClose } from "./ModalActions";
import { FileCode, Link2, Plus, Edit3, Trash2, Folder, Sliders, ShieldCheck, Zap, List } from "./Icons";
import {
  LINKS_TEXT_TEMPLATE,
  linkChangeSummary,
  linkListsEqual,
  parseLinks,
  serializeLinks,
  type ParseIssue,
} from "../utils/projectLinks";

type Tab = "constraints" | "links" | "policy";

/** 关联项目视图：可视化（默认）/ 文本直编 */
type LinksView = "visual" | "text";

const inputCls = "bg-panel border border-edge rounded-lg px-2 py-1.5 text-[13px] outline-none focus:border-accent w-full";

/** 分段切换按钮样式（项目约束「编辑/预览」与关联项目「可视化/文本」共用） */
const toggleCls = (active: boolean) =>
  `px-3 py-1.5 rounded-lg text-[12px] ${active ? "bg-panel3 text-ink" : "text-inkdim hover:text-ink"}`;

/** 与后端 estimate_tokens 同口径的粗估：非 ASCII 按字计（×0.7）、ASCII 4 字符 1 token */
function estimateTokens(s: string): number {
  let cjk = 0;
  let other = 0;
  for (const ch of s) {
    if (ch.charCodeAt(0) <= 0x7f) other++;
    else cjk++;
  }
  return Math.floor(cjk * 0.7) + Math.floor(other / 4);
}

// ---------- 项目约束页（草稿由外壳统一保存） ----------

function ConstraintsPane({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  const [mode, setMode] = useState<"edit" | "preview">(value.trim() ? "preview" : "edit");

  return (
    <div className="h-full min-h-0 flex flex-col">
      <div className="flex items-center gap-2 mb-2 shrink-0">
        <div className="font-medium">项目约束</div>
        <span className="text-[11px] text-inkdim truncate">
          该项目下每个新对话自动阅读；对话进行中修改，下一条消息生效
        </span>
        <div className="ml-auto flex gap-1 shrink-0">
          <button className={toggleCls(mode === "edit")} onClick={() => setMode("edit")}>
            编辑
          </button>
          <button className={toggleCls(mode === "preview")} onClick={() => setMode("preview")}>
            预览
          </button>
        </div>
      </div>

      {mode === "edit" ? (
        <>
          <textarea
            className="flex-1 min-h-0 bg-panel border border-edge rounded-xl p-3 text-[13px] font-mono leading-relaxed outline-none focus:border-accent resize-none"
            value={value}
            placeholder="使用 Markdown 撰写本项目的规范、注意事项、编码约定等…"
            onChange={(e) => onChange(e.target.value)}
          />
          <div className="shrink-0 mt-1.5 text-[11px] text-inkdim text-right">
            约 {estimateTokens(value)} tokens · {value.length} 字符（约束随 system prompt 常驻上下文，建议精炼）
          </div>
        </>
      ) : value.trim() ? (
        <div className="flex-1 min-h-0 overflow-y-auto bg-panel border border-edge rounded-xl p-3">
          <Markdown content={value} />
        </div>
      ) : (
        <div className="flex-1 flex items-center justify-center text-inkdim text-[13px]">
          尚未设置项目约束，切换到「编辑」撰写本项目的规范与注意事项
        </div>
      )}
    </div>
  );
}

// ---------- 关联项目页（行操作仅改草稿，「应用 / 保存」时统一提交） ----------

function LinksPane({
  project,
  links,
  setLinks,
  origLinks,
  onOpenConstraints,
  view,
  setView,
  onParseError,
  onTextDirty,
}: {
  project: Project;
  links: ProjectLink[];
  setLinks: (links: ProjectLink[]) => void;
  origLinks: ProjectLink[];
  onOpenConstraints: () => void;
  view: LinksView;
  setView: (v: LinksView) => void;
  /** 上报文本模式解析错误数，外壳据此拦截「应用 / 保存」落库 */
  onParseError: (count: number) => void;
  /** 上报文本草稿是否存在未应用改动（含解析失败的情况），外壳据此点亮「应用」 */
  onTextDirty: (dirty: boolean) => void;
}) {
  const projects = useStore((s) => s.projects);
  const pushToast = useStore((s) => s.pushToast);
  // 行内表单：id 缺省 = 新增，否则为编辑该条
  const [form, setForm] = useState<{ id?: string; path: string; description: string } | null>(null);
  // 文本模式草稿。null = 尚未进入文本模式（首次切入时由 links 序列化生成），
  // 这样在文本模式里手改的内容不会因为可视化草稿变化而被静默覆盖。
  const [text, setText] = useState<string | null>(null);
  // 文本模式解析结果：null = 尚未解析（或未进入文本模式）
  const [parsed, setParsed] = useState<{ ok: boolean; issues: ParseIssue[] } | null>(null);

  /** 解析时的 id 匹配池：草稿优先于原始列表，保证「未落库的临时 id」在往返中不被重排 */
  const matchPool = () => [...links, ...origLinks];

  /**
   * 文本草稿是否存在「未应用」状态，用于点亮「应用」按钮。
   * 解析成功时不在这里猜：交回外壳的 linkListsEqual(links vs 已落库) 精确判定，
   * 否则会出现「敲一个字又删回去」仍显示待应用、或改回原样却仍标脏的抖动。
   * 解析失败时必须标脏 —— 此时 links 未被更新，但文本里确实有用户没落库的内容。
   */
  const syncTextDirty = (ok: boolean) => {
    onTextDirty(!ok);
  };

  /** 重新解析文本：成功才回写可视化草稿并清零错误计数；失败保留旧草稿但上报错误数 */
  const reparse = (value: string) => {
    const res = parseLinks(value, { projectId: project.id, selfPath: project.path, origLinks: matchPool() });
    setParsed({ ok: res.ok, issues: res.issues });
    if (res.ok) setLinks(res.links);
    onParseError(res.ok ? 0 : res.issues.length);
    syncTextDirty(res.ok);
    return res;
  };

  /** 可视化模式的行操作必须走它：同时让文本缓存失效，否则再切回文本会拿到过期内容 */
  const updateLinks = (next: ProjectLink[]) => {
    setLinks(next);
    setText(null);
    setParsed(null);
    onParseError(0);
    onTextDirty(false);
  };

  /** 落库刷新后（origLinks 引用变化）文本缓存失效，下次进文本模式用新数据重新播种 */
  useEffect(() => {
    setText(null);
    setParsed(null);
    onParseError(0);
    onTextDirty(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [origLinks]);

  /** 单一种子来源：处于文本模式且无缓存时，由当前可视化草稿无损序列化播种 */
  useEffect(() => {
    if (view !== "text" || text !== null) return;
    const seeded = serializeLinks(links);
    const res = parseLinks(seeded, { projectId: project.id, selfPath: project.path, origLinks: [...links, ...origLinks] });
    setText(seeded);
    setParsed({ ok: res.ok, issues: res.issues });
    if (res.ok) setLinks(res.links);
    onParseError(res.ok ? 0 : res.issues.length);
    onTextDirty(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [view, text, links]);

  /** 从文本切回可视化：必须先解析成功，否则会吞掉用户手写内容 */
  const backToVisual = () => {
    if (text !== null) {
      const res = reparse(text);
      if (!res.ok) return pushToast("文本存在格式问题，修正后才能切回可视化");
      setForm(null);
    }
    setView("visual");
  };

  /** 文本变更：实时解析给错误反馈 */
  const onTextChange = (v: string) => {
    setText(v);
    reparse(v);
  };

  const startAdd = async () => {
    const picked = await open({ directory: true, multiple: false, title: "添加关联项目：选择目录" });
    if (typeof picked !== "string") return;
    if (project.path && samePath(project.path, picked)) return pushToast("不能关联项目自身的目录");
    if (links.some((l) => samePath(l.path, picked))) return pushToast("该目录已关联");
    setForm({ path: picked, description: "" });
  };

  const repick = async () => {
    if (!form) return;
    const picked = await open({ directory: true, multiple: false, title: "选择关联目录" });
    if (typeof picked !== "string") return;
    setForm({ ...form, path: picked });
  };

  // 将行内表单提交进草稿（新行用临时 id 标记，落库由「应用 / 保存」完成）
  const commitForm = () => {
    if (!form) return;
    if (form.id) {
      updateLinks(links.map((l) => (l.id === form.id ? { ...l, path: form.path, description: form.description } : l)));
    } else {
      updateLinks([...links, { id: `new-${Date.now()}`, projectId: project.id, path: form.path, description: form.description, createdAt: "" }]);
    }
    setForm(null);
  };

  const remove = async (l: ProjectLink) => {
    if (!(await askConfirm(`移除对「${dirName(l.path)}」的关联？点击「应用」或「保存」后生效。`, "移除"))) return;
    updateLinks(links.filter((x) => x.id !== l.id));
  };

  // 关联目录若对应本工具中的项目且已设约束 → 注入时会带上其自身约束
  const linkedHasConstraints = (path: string) =>
    projects.some((p) => samePath(p.path, path) && (p.constraints ?? "").trim().length > 0);

  // 文本变化监控：始终拿「文本解析结果」与「已落库列表」比对，供底部状态栏实时展示
  const change = linkChangeSummary(links, origLinks);

  return (
    <div className="h-full min-h-0 flex flex-col">
      <div className="flex items-center gap-2 mb-2 shrink-0">
        <div className="font-medium">关联项目</div>
        <span className="text-[11px] text-inkdim truncate">
          新对话会一并注入关联说明；与本项目约束冲突时，以关联项目为准
        </span>
        <div className="ml-auto flex items-center gap-1 shrink-0">
          <button className={toggleCls(view === "visual")} onClick={() => view === "visual" || backToVisual()}>
            <span className="flex items-center gap-1.5">
              <List size={13} />
              <span>可视化</span>
            </span>
          </button>
          <button className={toggleCls(view === "text")} onClick={() => setView("text")}>
            <span className="flex items-center gap-1.5">
              <FileCode size={13} />
              <span>文本</span>
            </span>
          </button>
        </div>
      </div>

      {view === "text" ? (
        <div className="flex-1 min-h-0 flex flex-col">
          <textarea
            className="flex-1 min-h-0 bg-panel border border-edge rounded-xl p-3 text-[13px] font-mono leading-relaxed outline-none focus:border-accent resize-none"
            value={text ?? ""}
            spellCheck={false}
            placeholder={LINKS_TEXT_TEMPLATE}
            onChange={(e) => onTextChange(e.target.value)}
          />
          {/* 文本变化监控：格式错误逐条列行号；格式正确则展示与已保存数据的实时差异 */}
          {parsed && !parsed.ok ? (
            <div className="shrink-0 mt-2 border border-red-500/40 bg-red-500/10 rounded-lg px-3 py-2 text-[11px] text-red-300 flex flex-col gap-0.5 max-h-24 overflow-y-auto">
              <span className="font-medium">文本格式有问题，修正后才能切回可视化或应用：</span>
              {parsed.issues.map((it, i) => (
                <span key={i}>· {it.message}</span>
              ))}
            </div>
          ) : (
            <div className="shrink-0 mt-2 text-[11px] flex items-center gap-2 flex-wrap">
              <span className="text-emerald-400 shrink-0">格式正确</span>
              <span className="text-inkdim shrink-0">识别 {change.total} 个关联项目</span>
              <span className="text-inkdim/50 shrink-0">·</span>
              {change.changed ? (
                <span className="flex items-center gap-1.5 shrink-0">
                  <span className="px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-400">新增 {change.added}</span>
                  <span className="px-1.5 py-0.5 rounded bg-amber-500/15 text-amber-400">修改 {change.updated}</span>
                  <span className="px-1.5 py-0.5 rounded bg-red-500/15 text-red-400">删除 {change.removed}</span>
                  <span className="text-ink/80">相对已保存数据 · 待应用</span>
                </span>
              ) : (
                <span className="text-inkdim">与已保存数据一致</span>
              )}
              <span className="ml-auto text-inkdim/80">每块以「path: 目录」开头，其后所有行属于该块说明；「---」仅作视觉分隔</span>
            </div>
          )}
        </div>
      ) : (
        <div className="flex-1 min-h-0 flex flex-col">
          <div className="shrink-0 flex items-center justify-end mb-2">
            <button
              className="px-3 py-1.5 rounded-lg text-[12px] bg-accent/15 text-accent hover:bg-accent/25 flex items-center gap-1.5 transition-colors"
              onClick={() => void startAdd()}
            >
              <Plus size={13} />
              <span>添加关联项目</span>
            </button>
          </div>
          <div className="flex-1 min-h-0 overflow-y-auto flex flex-col gap-2 pr-1">
            {/* 添加 / 编辑表单 */}
        {form && (
          <div className="border border-accent/40 rounded-xl p-3 bg-panel flex flex-col gap-2 shrink-0">
            <div className="flex items-center gap-2 text-[12px]">
              <span className="text-inkdim shrink-0">关联目录</span>
              <span className="font-mono flex-1 truncate" title={form.path}>
                {form.path}
              </span>
              <button className="text-[11px] text-inkdim hover:text-ink shrink-0" onClick={() => void repick()}>
                重选目录
              </button>
            </div>
            <textarea
              className={`${inputCls} resize-none`}
              rows={4}
              placeholder="说明该关联项目：用途、依赖关系、目录约定、注意事项等（Markdown）…"
              value={form.description}
              onChange={(e) => setForm({ ...form, description: e.target.value })}
            />
            <div className="flex justify-end gap-2">
              <button className="px-3 py-1.5 rounded-lg text-[12px] text-inkdim hover:bg-panel3" onClick={() => setForm(null)}>
                取消
              </button>
              <button
                className="px-3 py-1.5 rounded-lg text-[12px] bg-accent hover:bg-blue-500 text-white"
                onClick={commitForm}
              >
                确定
              </button>
            </div>
          </div>
        )}

        {/* 当前项目：列表首行，只读 */}
        <div className="border border-edge rounded-xl p-3 bg-panel/60">
          <div className="flex items-center gap-2">
            <span className="text-[13px] font-medium truncate">{project.name}</span>
            <span className="text-[11px] text-inkdim font-mono truncate flex-1" title={project.path ?? undefined}>
              {project.path ?? "未绑定目录"}
            </span>
            <span className="text-[11px] text-inkdim shrink-0">当前项目 · 只读</span>
            {(project.constraints ?? "").trim() ? (
              <button
                className="text-[11px] text-accent hover:underline shrink-0"
                title="查看项目约束"
                onClick={onOpenConstraints}
              >
                已设约束
              </button>
            ) : null}
          </div>
        </div>

        {/* 关联项目条目（草稿） */}
        {links.map((l) => (
          <div key={l.id} className="border border-edge rounded-xl p-3 bg-panel">
            <div className="flex items-center gap-2">
              <Folder size={14} className="text-inkdim shrink-0" />
              <span className="text-[13px] font-medium shrink-0">{dirName(l.path)}</span>
              <span className="text-[11px] text-inkdim font-mono truncate flex-1" title={l.path}>
                {l.path}
              </span>
              {linkedHasConstraints(l.path) && (
                <span className="text-[11px] text-accent shrink-0" title="该目录对应的项目已设置约束，注入时一并带上">
                  已注入该项目约束
                </span>
              )}
              <button
                className="text-[12px] text-inkdim hover:text-ink shrink-0 flex items-center gap-1 transition-colors"
                onClick={() => setForm({ id: l.id, path: l.path, description: l.description })}
              >
                <Edit3 size={11} />
                <span>编辑</span>
              </button>
              <button className="text-[12px] text-red-400 hover:underline shrink-0 flex items-center gap-1 transition-colors" onClick={() => void remove(l)}>
                <Trash2 size={11} />
                <span>删除</span>
              </button>
            </div>
            {l.description.trim() && (
              <div className="text-[12px] text-inkdim mt-1.5 whitespace-pre-wrap break-words max-h-20 overflow-y-auto">
                {l.description}
              </div>
            )}
          </div>
        ))}

        {links.length === 0 && !form && (
          <div className="flex-1 flex items-center justify-center text-inkdim text-[13px]">
            暂无关联项目。点击「添加关联项目」选择目录并撰写说明，或切到「文本」直接编辑
          </div>
        )}
          </div>
        </div>
      )}
    </div>
  );
}

// ---------- 规划与执行策略页（草稿由外壳统一保存） ----------

function PolicyPane({ value, onChange }: { value: PlanMode; onChange: (v: PlanMode) => void }) {
  const options: {
    id: PlanMode;
    title: string;
    badge: string;
    desc: string;
    detail: string;
    icon: React.ReactNode;
  }[] = [
    {
      id: "standard",
      title: "标准模式 (Standard)",
      badge: "默认模式",
      desc: "灵活自决。面对复杂大改动由 Agent 根据通用准则自主决定，常规任务直接处理。",
      detail: "适合日常对话与普通编码任务。不作强制中断与前置门禁，维持轻量灵活体验。",
      icon: <Sliders size={17} className="text-inkdim" />,
    },
    {
      id: "always_plan",
      title: "强计划确认模式 (Always Plan)",
      badge: "严格安全风控",
      desc: "凡对项目进行较大改动（预计改动 3+ 文件、架构重构、新增功能），必须先生成计划，由您确认后才可实施。",
      detail: "阶段严格解耦：只读调研 ➔ 物理生成计划并落盘 ➔ 强制停步等待人工确认。未获确认前严格禁止调用任何写入或修改工具。",
      icon: <ShieldCheck size={17} className="text-emerald-400" />,
    },
    {
      id: "always_proceed",
      title: "自动推进模式 (Always Proceed)",
      badge: "敏捷连续交付",
      desc: "面对较大改动同样必须生成规范计划，但在生成计划后会自动连续编写代码，无需停步等待确认。",
      detail: "兼顾规范与速度：若您在指令中明确说明“先不改动代码 / 仅出方案”，则仅输出方案；否则出具计划后自动无缝实施修改。",
      icon: <Zap size={17} className="text-amber-400" />,
    },
  ];

  return (
    <div className="h-full min-h-0 flex flex-col">
      <div className="flex items-center gap-2 mb-3 shrink-0">
        <div className="font-medium">规划与执行策略</div>
        <span className="text-[11px] text-inkdim truncate">
          控制复杂工程任务中任务方案拟定与代码落地的交互方式
        </span>
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto flex flex-col gap-2.5 pr-1">
        {options.map((opt) => {
          const selected = value === opt.id;
          return (
            <div
              key={opt.id}
              onClick={() => onChange(opt.id)}
              className={`p-3.5 rounded-xl border cursor-pointer transition-all flex flex-col gap-1.5 ${
                selected
                  ? "border-accent bg-accent/10 ring-1 ring-accent/30"
                  : "border-edge bg-panel hover:bg-panel2 hover:border-edge/80"
              }`}
            >
              <div className="flex items-center gap-2.5">
                {opt.icon}
                <span className="text-[13px] font-medium text-ink">{opt.title}</span>
                <span
                  className={`text-[10px] px-2 py-0.5 rounded-full font-medium ${
                    selected ? "bg-accent/20 text-accent" : "bg-panel3 text-inkdim"
                  }`}
                >
                  {opt.badge}
                </span>
                <div className="ml-auto">
                  <div
                    className={`w-4 h-4 rounded-full border flex items-center justify-center transition-colors ${
                      selected ? "border-accent bg-accent" : "border-edge bg-panel"
                    }`}
                  >
                    {selected && <div className="w-1.5 h-1.5 rounded-full bg-white" />}
                  </div>
                </div>
              </div>
              <p className="text-[12px] text-ink/90 leading-relaxed pl-6">{opt.desc}</p>
              <p className="text-[11px] text-inkdim leading-relaxed pl-6">{opt.detail}</p>
            </div>
          );
        })}
      </div>
    </div>
  );
}

// ---------- 弹窗外壳：左侧菜单 + 右侧内容 + 统一操作条 ----------

export function ProjectSettingsModal() {
  const projectSettingsId = useStore((s) => s.projectSettingsId);
  const close = useStore((s) => s.setProjectSettings);
  const projects = useStore((s) => s.projects);
  const refreshProjects = useStore((s) => s.refreshProjects);
  const pushToast = useStore((s) => s.pushToast);
  const [tab, setTab] = useState<Tab>("constraints");
  // 草稿：约束文本 + 计划模式 + 关联项目列表；打开时装载，「应用 / 保存」时统一落库
  const [constraints, setConstraints] = useState("");
  const [planMode, setPlanMode] = useState<PlanMode>("standard");
  const [links, setLinks] = useState<ProjectLink[]>([]);
  const [origLinks, setOrigLinks] = useState<ProjectLink[]>([]);
  // 关联项目视图：可视化（默认）/ 文本直编；暂不持久化，每次打开重置为可视化
  const [linksView, setLinksView] = useState<LinksView>("visual");
  // 文本模式解析错误数：>0 时禁止「应用 / 保存」落库，防止手写内容被静默丢弃
  const [linksParseErrors, setLinksParseErrors] = useState(0);
  // 文本草稿是否有未应用改动（解析失败时也算，否则「应用」会一直禁用、用户点了毫无反应）
  const [linksTextDirty, setLinksTextDirty] = useState(false);
  const [saving, setSaving] = useState(false);

  const project = projects.find((p) => p.id === projectSettingsId);

  // 打开（或切换项目）时重置页面与草稿
  useEffect(() => {
    if (!projectSettingsId) return;
    setTab("constraints");
    setLinksView("visual");
    setLinksParseErrors(0);
    const currentProj = projects.find((x) => x.id === projectSettingsId);
    setConstraints(currentProj?.constraints ?? "");
    setPlanMode(currentProj?.planMode ?? "standard");
    let cancelled = false;
    ipc
      .listProjectLinks(projectSettingsId)
      .then((ls) => {
        if (cancelled) return;
        setLinks(ls);
        setOrigLinks(ls);
      })
      .catch((e) => pushToast(String(e)));
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projectSettingsId]);

  if (!projectSettingsId) return null;
  if (!project) return null; // 项目可能刚被移除

  const linksEqual = linkListsEqual(links, origLinks);
  const dirty =
    constraints !== (project.constraints ?? "") ||
    planMode !== (project.planMode ?? "standard") ||
    !linksEqual ||
    linksTextDirty;

  // 应用：把草稿统一写入后端（约束 + 计划模式 + 关联项目增/改/删），不关闭窗口
  const apply = async (): Promise<boolean> => {
    // 文本模式有未修复的格式错误 → 拦截落库，但要给明确反馈（否则用户以为按钮坏了）
    if (linksParseErrors > 0) {
      pushToast("关联项目文本存在格式问题，请先修正再应用");
      return false;
    }
    if (!dirty) {
      pushToast("暂无改动");
      return true;
    }
    setSaving(true);
    let ok = true;
    try {
      if (constraints !== (project.constraints ?? "")) {
        await ipc.setProjectConstraints(projectSettingsId, constraints);
      }
      if (planMode !== (project.planMode ?? "standard")) {
        await ipc.setProjectPlanMode(projectSettingsId, planMode);
      }
      for (const l of links) {
        const orig = origLinks.find((o) => o.id === l.id);
        if (!orig) await ipc.addProjectLink(projectSettingsId, l.path, l.description);
        else if (orig.path !== l.path || orig.description !== l.description)
          await ipc.updateProjectLink(l.id, l.path, l.description);
      }
      for (const o of origLinks) {
        if (!links.some((l) => l.id === o.id)) await ipc.deleteProjectLink(o.id);
      }
    } catch (e) {
      pushToast(String(e));
      ok = false;
    }
    // 无论成败都以落库结果为准刷新草稿（避免部分成功后重复提交）
    try {
      const fresh = await ipc.listProjectLinks(projectSettingsId);
      setLinks(fresh);
      setOrigLinks(fresh);
    } catch {
      /* 忽略刷新失败，下次打开会重新装载 */
    }
    await refreshProjects();
    setSaving(false);
    if (ok) pushToast("已应用");
    return ok;
  };

  // 保存：保存数据并关闭窗口；无改动时直接关闭
  const save = async () => {
    // 文本模式有未修复的格式错误时，即使 dirty 为 false（草稿未变）也不能直接关窗，
    // 否则用户刚手写但未通过解析的内容会随窗口一起静默消失。
    if (linksParseErrors > 0) {
      pushToast("关联项目文本存在格式问题，请先修正再保存");
      return;
    }
    if (dirty && !(await apply())) return;
    close(null);
  };

  const menuCls = (active: boolean) =>
    `w-full text-left px-3 py-2 rounded-lg text-[13px] ${
      active ? "bg-panel3 text-ink" : "text-inkdim hover:text-ink hover:bg-panel2"
    }`;

  return (
    <div className="fixed inset-0 z-[80] bg-black/50 flex items-center justify-center">
      <div className="bg-panel2 border border-edge rounded-2xl w-[860px] h-[560px] max-w-[92vw] max-h-[86vh] flex flex-col shadow-2xl">
        <div className="h-12 px-5 border-b border-edge/60 font-medium flex items-center gap-2 shrink-0">
          <span>项目设置</span>
          <span className="text-[13px] text-inkdim font-normal truncate">
            · {project.name}
            {project.path ? `（${project.path}）` : "（未绑定目录）"}
          </span>
          <ModalClose onClick={() => close(null)} />
        </div>
        <div className="flex-1 flex min-h-0">
          <aside className="w-[150px] shrink-0 border-r border-edge p-2 flex flex-col gap-1">
            <button className={menuCls(tab === "constraints")} onClick={() => setTab("constraints")}>
              <span className="flex items-center gap-2">
                <FileCode size={15} />
                <span>项目约束</span>
              </span>
            </button>
            <button className={menuCls(tab === "policy")} onClick={() => setTab("policy")}>
              <span className="flex items-center gap-2">
                <Sliders size={15} />
                <span>规划与执行</span>
              </span>
            </button>
            <button className={menuCls(tab === "links")} onClick={() => setTab("links")}>
              <span className="flex items-center gap-2">
                <Link2 size={15} />
                <span>关联项目</span>
              </span>
            </button>
          </aside>
          <main className="flex-1 min-w-0 min-h-0 p-4">
            {/* 三个面板常驻挂载（仅隐藏）：切 tab 不卸载，避免文本模式里尚未通过解析的手写内容被丢弃 */}
            <div className={tab === "constraints" ? "h-full min-h-0" : "hidden"}>
              <ConstraintsPane value={constraints} onChange={setConstraints} />
            </div>
            <div className={tab === "policy" ? "h-full min-h-0" : "hidden"}>
              <PolicyPane value={planMode} onChange={setPlanMode} />
            </div>
            <div className={tab === "links" ? "h-full min-h-0" : "hidden"}>
              <LinksPane
                project={project}
                links={links}
                setLinks={setLinks}
                origLinks={origLinks}
                onOpenConstraints={() => setTab("constraints")}
                view={linksView}
                setView={setLinksView}
                onParseError={setLinksParseErrors}
                onTextDirty={setLinksTextDirty}
              />
            </div>
          </main>
        </div>
        <ModalActions
          onCancel={() => close(null)}
          onApply={() => void apply()}
          onSave={() => void save()}
          canApply={dirty}
          busy={saving}
        />
      </div>
    </div>
  );
}
