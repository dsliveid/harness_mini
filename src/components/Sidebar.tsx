import { useState, memo, useCallback } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { ipc } from "../ipc";
import { currentSession, useStore } from "../store";
import { DRAFT_ID, dirName, type Session } from "../types";
import { askConfirm, askPrompt } from "./PromptModal";

import {
  ChevronRight,
  ChevronDown,
  ChevronUp,
  ChevronsDownUp,
  ChevronsUpDown,
  Plus,
  MoreHorizontal,
  Pin,
  Sprout,
  Archive,
  Settings,
  List,
  FolderTree,
  Wind,
  MessageSquare,
} from "./Icons";

function timeLabel(iso?: string | null) {
  if (!iso) return "";
  const d = new Date(iso);
  const now = Date.now();
  const diff = now - d.getTime();
  if (diff < 60_000) return "刚刚";
  if (diff < 3600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86400_000) return `${Math.floor(diff / 3600_000)} 小时前`;
  return d.toLocaleDateString("zh-CN");
}

function formatTokens(n?: number): string {
  if (n == null || isNaN(n)) return "0";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 10_000) return `${(n / 1_000).toFixed(1)}k`;
  return n.toLocaleString("zh-CN");
}

const EMPTY_MENU: any[] = [];

// 侧边栏折叠分批展开：初始展示条数，也是每次点“更多”的增量
const PAGE_SIZE = 5;

function ItemMenu({
  items,
  onClose,
}: {
  items: { label: string; danger?: boolean; title?: string; onClick: () => void }[];
  onClose: () => void;
}) {
  return (
    <>
      <div
        className="fixed inset-0 z-40"
        onMouseDown={(e) => {
          e.stopPropagation();
          onClose();
        }}
        onClick={(e) => e.stopPropagation()}
      />
      <div
        className="absolute right-1 top-7 z-50 bg-panel2 border border-edge rounded-lg shadow-xl py-1 min-w-[130px] animate-in fade-in zoom-in-95 duration-100"
        onClick={(e) => e.stopPropagation()}
      >
        {items.map((it) => (
          <button
            key={it.label}
            className={`w-full text-left px-3 py-1.5 text-[13px] hover:bg-panel3 transition-colors ${it.danger ? "text-red-400" : "text-ink"}`}
            title={it.title}
            onClick={(e) => {
              e.stopPropagation();
              onClose();
              it.onClick();
            }}
          >
            {it.label}
          </button>
        ))}
      </div>
    </>
  );
}

/** 展开收起箭头：平滑旋转 90° */
function Chevron({ collapsed }: { collapsed?: boolean }) {
  return (
    <ChevronRight
      size={13}
      className={`transition-transform duration-150 text-inkdim shrink-0 ${collapsed ? "" : "rotate-90"}`}
    />
  );
}

interface SessionRowProps {
  s: Session;
  indent: boolean;
  isSelected: boolean;
  isRunning: boolean;
  isMenuOpen: boolean;
  onSelect: (id: string) => void;
  onToggleMenu: (id: string) => void;
  onCloseMenu: () => void;
  menuItems: { label: string; danger?: boolean; title?: string; onClick: () => void }[];
}

const SessionRow = memo(function SessionRow({
  s,
  indent,
  isSelected,
  isRunning,
  isMenuOpen,
  onSelect,
  onToggleMenu,
  onCloseMenu,
  menuItems,
}: SessionRowProps) {
  return (
    <div
      className={`group relative flex items-center gap-1.5 rounded-lg px-2 py-1.5 cursor-pointer mr-2 transition-colors ${
        isSelected ? "bg-panel3 text-ink font-medium" : "hover:bg-panel2 text-ink/90"
      } ${indent ? "ml-4" : ""}`}
      onClick={() => onSelect(s.id)}
    >
      {isRunning && (
        <span className="w-2 h-2 rounded-full bg-green-400 animate-pulse shrink-0 shadow-[0_0_8px_rgba(74,222,128,0.6)]" title="Agent 运行中" />
      )}
      {/* 未读标记：运行中时不显示（正在跑就谈不上"未查看的完成"）。
          蓝点 = 正常完成待查看；黄点 = 中断待查看（中断更需关注，故黄点优先）。
          unreadKind 由后端持久化在 sessions.unread_kind，刷新页面/重启后仍在。 */}
      {!isRunning && s.unreadKind && (
        <span
          className={`w-2 h-2 rounded-full shrink-0 ${
            s.unreadKind === "aborted"
              ? "bg-amber-400 shadow-[0_0_8px_rgba(251,191,36,0.55)]"
              : "bg-sky-500 shadow-[0_0_8px_rgba(14,165,233,0.55)]"
          }`}
          title={s.unreadKind === "aborted" ? "对话已中断，待查看" : "对话已完成，待查看"}
        />
      )}
      <div className="flex-1 min-w-0">
        <div className="truncate text-[13px]" title={s.title}>
          {s.title}
        </div>
        <div className={`flex items-center gap-1.5 text-[11px] ${isRunning ? "text-green-400" : "text-inkdim"}`}>
          <span className="truncate">{isRunning ? "运行中…" : timeLabel(s.lastMessageAt ?? s.createdAt)}</span>
          {s.totalTokens != null && s.totalTokens > 0 && (
            <span
              className="shrink-0 font-mono text-[10px] text-inkdim/75"
              title={`会话累计消耗: ${(Number(s.totalTokens) || 0).toLocaleString()} tokens`}
            >
              · {formatTokens(s.totalTokens)} tokens
            </span>
          )}
          {s.isTemp && (
            <span className="shrink-0 inline-flex items-center gap-0.5 px-1.5 py-[1px] rounded text-[10px] leading-none bg-amber-500/15 text-amber-400 border border-amber-500/30">
              <Wind size={9} />
              <span>临时</span>
            </span>
          )}
        </div>
        {s.lastPreview && (
          <div className="truncate text-[10.5px] text-inkdim/60 leading-tight" title={s.lastPreview}>
            {s.lastPreview}
          </div>
        )}
      </div>
      <button
        className={`opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity ${
          isMenuOpen ? "opacity-100" : ""
        }`}
        onClick={(e) => {
          e.stopPropagation();
          onToggleMenu(s.id);
        }}
      >
        <MoreHorizontal size={14} />
      </button>
      {isMenuOpen && <ItemMenu items={menuItems} onClose={onCloseMenu} />}
    </div>
  );
});

export function Sidebar() {
  const sessions = useStore((s) => s.sessions);
  const projects = useStore((s) => s.projects);
  const currentId = useStore((s) => s.currentId);
  const view = useStore((s) => s.view);
  const runStatus = useStore((s) => s.runStatus);
  const setView = useStore((s) => s.setView);
  const enterProject = useStore((s) => s.enterProject);
  const newDraft = useStore((s) => s.newDraft);
  const newTempDraft = useStore((s) => s.newTempDraft);
  const selectSession = useStore((s) => s.selectSession);
  const draft = useStore((s) => s.draft);
  const setShowArchive = useStore((s) => s.setShowArchive);
  const setShowSettings = useStore((s) => s.setShowSettings);
  const setShowGrowthModal = useStore((s) => s.setShowGrowthModal);
  const setProjectSettings = useStore((s) => s.setProjectSettings);
  const setSessionSettings = useStore((s) => s.setSessionSettings);
  const toggleProjectPinned = useStore((s) => s.toggleProjectPinned);
  const pushToast = useStore((s) => s.pushToast);
  const [menuFor, setMenuFor] = useState<string | null>(null);
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  // 项目视图顶部大分类（项目 / 对话）的收起状态
  const [groupCollapsed, setGroupCollapsed] = useState<{ projects?: boolean; chats?: boolean }>({});
  // 每个项目（含 "__ungrouped__"）当前展示的对话条数，缺省 = PAGE_SIZE；点“更多”按批递增
  const [visibleCount, setVisibleCount] = useState<Record<string, number>>({});

  const createProjectByDialog = async () => {
    const picked = await open({ directory: true, multiple: false, title: "新建项目：选择目录" });
    if (typeof picked !== "string") return;
    await ipc.createProject(dirName(picked), picked);
    setGroupCollapsed((g) => ({ ...g, projects: false }));
  };

  // 全部收起：把项目列表内每个项目都置为收起状态（仅动项目，不影响“对话”分组）
  const collapseAllProjects = () => {
    const next: Record<string, boolean> = {};
    for (const p of projects) next[p.id] = true;
    setCollapsed(next);
  };

  // 全部展开：回到默认进入状态——所有项目展开，且每个项目默认展示 PAGE_SIZE 条对话
  const expandAllProjects = () => {
    setCollapsed({});
    setVisibleCount({});
    setGroupCollapsed((g) => ({ ...g, projects: false }));
  };

  const sorted = [...sessions].sort((a, b) =>
    (b.lastMessageAt ?? b.createdAt).localeCompare(a.lastMessageAt ?? a.createdAt)
  );
  const sortedProjects = [...projects].sort((a, b) => {
    const aPin = Boolean(a.pinned);
    const bPin = Boolean(b.pinned);
    if (aPin !== bPin) return aPin ? -1 : 1;
    const aTime = a.lastActivityAt || a.createdAt || "";
    const bTime = b.lastActivityAt || b.createdAt || "";
    return bTime.localeCompare(aTime);
  });
  // 未归入项目（纯对话）的会话
  const ungrouped = sorted.filter((s) => !s.projectId);

  // 复制文本到剪贴板：优先 Clipboard API，非安全上下文/权限受限时降级到 execCommand
  const copyText = async (text: string) => {
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
        return true;
      }
    } catch {
      /* 继续走降级分支 */
    }
    try {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.setAttribute("readonly", "");
      ta.style.position = "fixed";
      ta.style.top = "-1000px";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      return ok;
    } catch {
      return false;
    }
  };

  const handleCopySessionId = async (sessionId: string) => {
    const ok = await copyText(sessionId);
    pushToast(ok ? `已复制会话 ID：${sessionId}` : `复制失败，会话 ID：${sessionId}`, ok ? "success" : undefined);
  };

  const sessionMenu = (s: Session) => [
    { label: "复制会话 ID", title: s.id, onClick: () => void handleCopySessionId(s.id) },
    { label: "会话设置", onClick: () => setSessionSettings(s.id) },
    { label: "重命名", onClick: async () => {
        const t = await askPrompt({ title: "重命名会话", value: s.title });
        if (t && t.trim()) await ipc.renameSession(s.id, t.trim());
      } },
    { label: "归档", onClick: async () => {
        // 临时空间对话在其临时空间未清空时会被后端拒绝，需把原因提示出来
        try {
          await ipc.archiveSession(s.id);
        } catch (e) {
          pushToast(String(e));
        }
      } },
    { label: "删除", danger: true, onClick: async () => {
        if (!(await askConfirm(`确定删除会话「${s.title}」？`))) return;
        try {
          await ipc.deleteSession(s.id);
          if (currentId === s.id) newDraft(s.projectId ?? null); // 落回可发送的空对话（保持项目上下文）
        } catch (e) {
          pushToast(String(e));
        }
      } },
  ];

  const projectMenu = (pid: string, pinned: boolean, hasPath: string | null | undefined) => [
    ...(hasPath
      ? [{ label: "打开目录", onClick: () => ipc.openDir(hasPath).catch((e) => pushToast(String(e))) }]
      : []),
    { label: "项目设置", onClick: () => setProjectSettings(pid) },
    { label: "成长记录", onClick: () => setShowGrowthModal(true, pid) },
    { label: pinned ? "取消固定" : "固定到顶部", onClick: () => void toggleProjectPinned(pid) },
    { label: "移除项目", danger: true, onClick: async () => {
        if (await askConfirm("移除该项目？（项目下的对话将移回顶层，不会被删除）", "移除")) {
          await ipc.removeProject(pid);
        }
      } },
  ];

  const handleToggleMenu = useCallback((id: string) => {
    setMenuFor((cur) => (cur === id ? null : id));
  }, []);
  const handleCloseMenu = useCallback(() => {
    setMenuFor(null);
  }, []);

  return (
    <div className="w-[260px] shrink-0 h-full border-r border-edge bg-panel flex flex-col select-none">
      {/* 顶部：视图切换 + 新会话（对齐顶栏基线 h-12） */}
      <div className="h-12 border-b border-edge/60 px-3 flex items-center gap-2 shrink-0">
        <div className="flex bg-panel2 rounded-lg p-0.5 border border-edge">
          <button
            className={`flex items-center gap-1 px-2.5 py-1 rounded-md text-[12px] transition-colors ${
              view === "list" ? "bg-panel3 text-ink shadow-sm" : "text-inkdim hover:text-ink"
            }`}
            onClick={() => setView("list")}
          >
            <List size={13} />
            <span>列表</span>
          </button>
          <button
            className={`flex items-center gap-1 px-2.5 py-1 rounded-md text-[12px] transition-colors ${
              view === "project" ? "bg-panel3 text-ink shadow-sm" : "text-inkdim hover:text-ink"
            }`}
            onClick={() => setView("project")}
          >
            <FolderTree size={13} />
            <span>项目</span>
          </button>
        </div>
        <button
          className="ml-auto w-7 h-7 rounded-lg bg-accent/15 text-accent hover:bg-accent/25 flex items-center justify-center transition-colors"
          title="新建对话"
          onClick={() => {
            // 继承当前会话所属项目的工作区（含临时空间对话的项目上下文）
            const curSession = currentId && currentId !== DRAFT_ID ? sessions.find((s) => s.id === currentId) : null;
            const projectId = curSession?.projectId ?? draft?.projectId ?? null;
            newDraft(projectId);
          }}
        >
          <Plus size={16} strokeWidth={2.2} />
        </button>
      </div>

      {/* 会话树 */}
      <div className="flex-1 overflow-y-auto pl-2 pb-2">
        {view === "list" && (
          <>
            {sorted.map((s) => (
              <SessionRow
                key={s.id}
                s={s}
                indent={false}
                isSelected={currentId === s.id}
                isRunning={runStatus[s.id] === "running"}
                isMenuOpen={menuFor === s.id}
                onSelect={selectSession}
                onToggleMenu={handleToggleMenu}
                onCloseMenu={handleCloseMenu}
                menuItems={menuFor === s.id ? sessionMenu(s) : EMPTY_MENU}
              />
            ))}
            {sorted.length === 0 && <div className="text-inkdim text-[13px] px-2 py-4">暂无会话</div>}
          </>
        )}
        {view === "project" && (
          <>
            {/* 项目大分类：收起/展开项目列表；悬停在尾部显示“新建项目” */}
            <div className="mb-1">
              <div
                className="group relative flex items-center gap-1 rounded-lg px-2 py-1.5 cursor-pointer mr-2 hover:bg-panel2 transition-colors"
                onClick={() => setGroupCollapsed({ ...groupCollapsed, projects: !groupCollapsed.projects })}
              >
                <div className="flex-1 min-w-0 flex items-center gap-1">
                  <span className="text-[13px] font-medium text-inkdim">项目</span>
                  <button
                    className="opacity-0 group-hover:opacity-100 text-inkdim text-[11px] hover:text-ink shrink-0"
                    title={groupCollapsed.projects ? "展开" : "折叠"}
                    onClick={(e) => {
                      e.stopPropagation();
                      setGroupCollapsed({ ...groupCollapsed, projects: !groupCollapsed.projects });
                    }}
                  >
                    <Chevron collapsed={groupCollapsed.projects} />
                  </button>
                </div>
                {/* 批量操作：全部收起 / 全部展开（仅作用于项目，不含“对话”分组）；靠右紧邻“新建项目” */}
                <button
                  className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity"
                  title="全部收起（收起每个项目的对话）"
                  onClick={(e) => {
                    e.stopPropagation();
                    collapseAllProjects();
                  }}
                >
                  <ChevronsDownUp size={13} />
                </button>
                <button
                  className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity"
                  title={`全部展开（每个项目展开前 ${PAGE_SIZE} 条对话）`}
                  onClick={(e) => {
                    e.stopPropagation();
                    expandAllProjects();
                  }}
                >
                  <ChevronsUpDown size={13} />
                </button>
                <button
                  className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity"
                  title="新建项目（选择目录）"
                  onClick={(e) => {
                    e.stopPropagation();
                    void createProjectByDialog();
                  }}
                >
                  <Plus size={14} strokeWidth={2} />
                </button>
              </div>
              {!groupCollapsed.projects && (
                <>
                  {sortedProjects.map((p) => {
                    const children = sorted.filter((s) => s.projectId === p.id);
                    const isCollapsed = collapsed[p.id];
                    const isActive = currentId === DRAFT_ID && draft?.projectId === p.id;
                    const total = children.length;
                    const shown = Math.min(visibleCount[p.id] ?? PAGE_SIZE, total);
                    const displayChildren = children.slice(0, shown);
                    return (
                      <div key={p.id} className="mb-1">
                        <div
                          className={`group relative flex items-center gap-1 rounded-lg px-2 py-1.5 cursor-pointer mr-2 hover:bg-panel2 transition-colors ${
                            isActive ? "bg-panel3" : ""
                          }`}
                          onClick={() => {
                            // 进入项目：展开并显示该项目下的空对话（可发送，落库到该项目）
                            setCollapsed({ ...collapsed, [p.id]: false });
                            enterProject(p.id);
                          }}
                        >
                          <button
                            className="text-inkdim text-[11px] w-3.5 hover:text-ink flex items-center justify-center"
                            title={isCollapsed ? "展开" : "折叠"}
                            onClick={(e) => {
                              e.stopPropagation();
                              setCollapsed({ ...collapsed, [p.id]: !isCollapsed });
                            }}
                          >
                            <Chevron collapsed={isCollapsed} />
                          </button>
                          <div className="flex-1 min-w-0 flex items-center gap-1">
                            {p.pinned && <Pin size={12} className="text-accent fill-accent shrink-0" />}
                            <span className="truncate text-[13px] font-medium" title={p.path ?? p.name}>
                              {p.name}
                            </span>
                            {/* 项目未读数：琥珀色小胶囊，统计该项目下「未读顶层会话」数量。
                                数量由前端从 children 派生（后端已有 unreadKind），零额外查询。
                                收起项目时仍显示 —— 折叠状态下更需要这个提示。 */}
                            {(() => {
                              const unreadChildren = children.filter((c) => c.unreadKind);
                              if (unreadChildren.length === 0) return null;
                              const aborted = unreadChildren.filter((c) => c.unreadKind === "aborted").length;
                              const title = aborted > 0
                                ? `该项目下有 ${unreadChildren.length} 个对话待查看（其中 ${aborted} 个已中断）`
                                : `该项目下有 ${unreadChildren.length} 个对话待查看`;
                              return (
                                <span
                                  className="shrink-0 inline-flex items-center justify-center min-w-[16px] h-[15px] px-1 rounded-full text-[10px] leading-none font-semibold bg-amber-500/20 text-amber-400 border border-amber-500/40"
                                  title={title}
                                >
                                  {unreadChildren.length > 99 ? "99+" : unreadChildren.length}
                                </span>
                              );
                            })()}
                          </div>
                          {p.path && (
                            <button
                              className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-amber-400 hover:text-amber-300 transition-opacity"
                              title="临时空间（拷贝项目到临时目录开新对话，原目录不受影响）"
                              onClick={(e) => {
                                e.stopPropagation();
                                void newTempDraft(p.id);
                              }}
                            >
                              <Wind size={13} />
                            </button>
                          )}
                          <button
                            className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity"
                            title="新建对话（归入该项目）"
                            onClick={(e) => {
                              e.stopPropagation();
                              newDraft(p.id);
                            }}
                          >
                            <Plus size={14} strokeWidth={2} />
                          </button>
                          <button
                            className={`opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity ${
                              menuFor === p.id ? "opacity-100" : ""
                            }`}
                            onClick={(e) => {
                              e.stopPropagation();
                              setMenuFor(menuFor === p.id ? null : p.id);
                            }}
                          >
                            <MoreHorizontal size={14} />
                          </button>
                          {menuFor === p.id && <ItemMenu items={projectMenu(p.id, p.pinned, p.path)} onClose={() => setMenuFor(null)} />}
                        </div>
                        {!isCollapsed &&
                          displayChildren.map((s) => (
                            <SessionRow
                              key={s.id}
                              s={s}
                              indent={true}
                              isSelected={currentId === s.id}
                              isRunning={runStatus[s.id] === "running"}
                              isMenuOpen={menuFor === s.id}
                              onSelect={selectSession}
                              onToggleMenu={handleToggleMenu}
                              onCloseMenu={handleCloseMenu}
                              menuItems={menuFor === s.id ? sessionMenu(s) : EMPTY_MENU}
                            />
                          ))}
                        {!isCollapsed && shown < total && (
                          <div
                            className="flex items-center gap-1 rounded-lg px-2 py-1 text-[12px] text-inkdim hover:text-ink hover:bg-panel2 cursor-pointer mr-2 ml-4 select-none transition-colors"
                            title={`共 ${total} 条对话，点击再展开 ${Math.min(PAGE_SIZE, total - shown)} 条`}
                            onClick={() =>
                              setVisibleCount((prev) => ({ ...prev, [p.id]: (prev[p.id] ?? PAGE_SIZE) + PAGE_SIZE }))
                            }
                          >
                            <ChevronDown size={12} className="text-inkdim" />
                            <span>更多</span>
                            <span className="text-[11px] text-inkdim">(剩余 {total - shown})</span>
                          </div>
                        )}
                        {!isCollapsed && shown > PAGE_SIZE && (
                          <div
                            className="flex items-center gap-1 rounded-lg px-2 py-1 text-[12px] text-inkdim hover:text-ink hover:bg-panel2 cursor-pointer mr-2 ml-4 select-none transition-colors"
                            title="收起对话"
                            onClick={() => setVisibleCount((prev) => ({ ...prev, [p.id]: PAGE_SIZE }))}
                          >
                            <ChevronUp size={12} className="text-inkdim" />
                            <span>收起</span>
                          </div>
                        )}
                        {!isCollapsed && children.length === 0 && (
                          <div className="ml-4 text-[12px] text-inkdim py-1">暂无对话</div>
                        )}
                      </div>
                    );
                  })}
                  {sortedProjects.length === 0 && (
                    <div className="ml-4 text-[12px] text-inkdim py-1">暂无项目 · 悬停“项目”点 + 新建</div>
                  )}
                </>
              )}
            </div>

            {/* 对话分类：收纳未归入项目的纯对话；不存在时不显示 */}
            {ungrouped.length > 0 && (
              <div className="mb-1">
                <div
                  className="group relative flex items-center gap-1 rounded-lg px-2 py-1.5 cursor-pointer mr-2 hover:bg-panel2 transition-colors"
                  onClick={() => setGroupCollapsed({ ...groupCollapsed, chats: !groupCollapsed.chats })}
                >
                  <div className="flex-1 min-w-0 flex items-center gap-1">
                    <span className="text-[13px] font-medium text-inkdim">对话</span>
                    <button
                      className="opacity-0 group-hover:opacity-100 text-inkdim text-[11px] hover:text-ink shrink-0"
                      title={groupCollapsed.chats ? "展开" : "折叠"}
                      onClick={(e) => {
                        e.stopPropagation();
                        setGroupCollapsed({ ...groupCollapsed, chats: !groupCollapsed.chats });
                      }}
                    >
                      <Chevron collapsed={groupCollapsed.chats} />
                    </button>
                  </div>
                  <button
                    className="opacity-0 group-hover:opacity-100 w-6 h-6 rounded hover:bg-edge flex items-center justify-center text-inkdim hover:text-ink transition-opacity"
                    title="新建纯对话"
                    onClick={(e) => {
                      e.stopPropagation();
                      newDraft(null, false);
                    }}
                  >
                    <Plus size={14} strokeWidth={2} />
                  </button>
                </div>
                {!groupCollapsed.chats && (() => {
                  const totalUngrouped = ungrouped.length;
                  const shownUngrouped = Math.min(visibleCount["__ungrouped__"] ?? PAGE_SIZE, totalUngrouped);
                  const displayUngrouped = ungrouped.slice(0, shownUngrouped);
                  return (
                    <>
                      {displayUngrouped.map((s) => (
                        <SessionRow
                          key={s.id}
                          s={s}
                          indent={false}
                          isSelected={currentId === s.id}
                          isRunning={runStatus[s.id] === "running"}
                          isMenuOpen={menuFor === s.id}
                          onSelect={selectSession}
                          onToggleMenu={handleToggleMenu}
                          onCloseMenu={handleCloseMenu}
                          menuItems={menuFor === s.id ? sessionMenu(s) : EMPTY_MENU}
                        />
                      ))}
                      {shownUngrouped < totalUngrouped && (
                        <div
                          className="flex items-center gap-1 rounded-lg px-2 py-1 text-[12px] text-inkdim hover:text-ink hover:bg-panel2 cursor-pointer mr-2 ml-2 select-none transition-colors"
                          title={`共 ${totalUngrouped} 条对话，点击再展开 ${Math.min(PAGE_SIZE, totalUngrouped - shownUngrouped)} 条`}
                          onClick={() =>
                            setVisibleCount((prev) => ({
                              ...prev,
                              ["__ungrouped__"]: (prev["__ungrouped__"] ?? PAGE_SIZE) + PAGE_SIZE,
                            }))
                          }
                        >
                          <ChevronDown size={12} className="text-inkdim" />
                          <span>更多</span>
                          <span className="text-[11px] text-inkdim">(剩余 {totalUngrouped - shownUngrouped})</span>
                        </div>
                      )}
                      {shownUngrouped > PAGE_SIZE && (
                        <div
                          className="flex items-center gap-1 rounded-lg px-2 py-1 text-[12px] text-inkdim hover:text-ink hover:bg-panel2 cursor-pointer mr-2 ml-2 select-none transition-colors"
                          title="收起对话"
                          onClick={() => setVisibleCount((prev) => ({ ...prev, ["__ungrouped__"]: PAGE_SIZE }))}
                        >
                          <ChevronUp size={12} className="text-inkdim" />
                          <span>收起</span>
                        </div>
                      )}
                    </>
                  );
                })()}
              </div>
            )}
          </>
        )}
      </div>

      {/* 底部：成长 / 统计 / 归档 / 设置 */}
      <div className="border-t border-edge p-2 flex items-center gap-1 bg-panel/80">
        <button
          className="flex-1 text-left px-2 py-1.5 rounded-lg hover:bg-panel2 text-[12px] text-inkdim hover:text-ink flex items-center gap-1.5 transition-colors"
          onClick={() => setShowGrowthModal(true, null)}
          title="查看与管理 Agent 的经验与成长记录"
        >
          <Sprout size={15} className="text-emerald-400 shrink-0" />
          <span>成长</span>
        </button>
        <button
          className="flex-1 text-left px-2 py-1.5 rounded-lg hover:bg-panel2 text-[12px] text-inkdim hover:text-ink flex items-center gap-1.5 transition-colors"
          onClick={() => setShowArchive(true)}
          title="查看已归档的会话记录"
        >
          <Archive size={15} className="shrink-0" />
          <span>归档</span>
        </button>
        <button
          className="flex-1 text-left px-2 py-1.5 rounded-lg hover:bg-panel2 text-[12px] text-inkdim hover:text-ink flex items-center gap-1.5 transition-colors"
          onClick={() => setShowSettings(true)}
          title="打开程序与模型设置"
        >
          <Settings size={15} className="shrink-0" />
          <span>设置</span>
        </button>
      </div>
    </div>
  );
}

export { currentSession, DRAFT_ID };
