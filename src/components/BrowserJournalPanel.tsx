import { useCallback, useEffect, useRef, useState } from "react";
import { ipc } from "../ipc";
import type { JournalPage, JournalSummary, JournalEvent, JournalStats } from "../types";
import {
  RefreshCw,
  Trash2,
  Search,
  Loader2,
  ChevronLeft,
  ChevronRight,
  Copy,
  Terminal,
  FileText,
  AlertTriangle,
} from "./Icons";

/**
 * 浏览器调试日志面板（Browser Journal）
 *
 * 设计要点（2026-12-02 定稿）：
 * - **三级按需加载**：列表只取元数据 + 首行标题；点击某条才请求详情（保头保尾预览）；
 *   仅当详情被标记 `truncated` 且存在分片时，才再请求完整原文。
 * - **游标分页**：每页默认 20 条，可切 10/50；`next_cursor` 往更旧翻，`prev_cursor` 往更新翻。
 * - **不再预加载**：任何详细内容都不在列表阶段进入内存。
 */

const KIND_META: Record<string, { label: string; cls: string }> = {
  agent_tool_call: { label: "调用", cls: "bg-sky-500/20 text-sky-300 border-sky-500/40" },
  agent_tool_result: { label: "结果", cls: "bg-emerald-500/20 text-emerald-300 border-emerald-500/40" },
  snapshot: { label: "快照", cls: "bg-violet-500/20 text-violet-300 border-violet-500/40" },
  user_action: { label: "人工", cls: "bg-orange-500/20 text-orange-300 border-orange-500/40" },
  cdp: { label: "CDP", cls: "bg-slate-500/20 text-slate-300 border-slate-500/40" },
};

function kindMeta(kind: string) {
  return KIND_META[kind] ?? { label: kind, cls: "bg-panel3 text-inkdim border-edge" };
}

/** 时间戳只显示时分秒，避免列表行过宽 */
function shortTs(ts: string): string {
  const m = ts.match(/T(\d{2}:\d{2}:\d{2})/);
  return m ? m[1] : ts;
}

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

export function BrowserJournalPanel({ enabled }: { enabled: boolean }) {
  const [page, setPage] = useState<JournalPage | null>(null);
  const [detail, setDetail] = useState<JournalEvent | null>(null);
  const [fullText, setFullText] = useState<string | null>(null);
  const [stats, setStats] = useState<JournalStats | null>(null);
  const [loading, setLoading] = useState(false);
  const [detailLoading, setDetailLoading] = useState(false);
  const [keyword, setKeyword] = useState("");
  const [limit, setLimit] = useState(20);
  const [viewMode, setViewMode] = useState<"text" | "json">("text");
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // 当前列表是否停留在首页（无游标）。只有首页才接受自动增量刷新，
  // 否则用户正在阅读历史页时内容会被顶掉。
  const isFirstPageRef = useRef(true);

  const loadStats = useCallback(async () => {
    try {
      setStats(await ipc.journalStats());
    } catch {
      // 统计失败不影响主流程
    }
  }, []);

  const loadPage = useCallback(
    async (opts?: { cursor?: string | null; dir?: "back" | "fwd"; kw?: string; lim?: number }) => {
      setLoading(true);
      try {
        const res = await ipc.journalQuery({
          cursor: opts?.cursor ?? null,
          limit: opts?.lim ?? limit,
          dir: opts?.dir ?? "back",
          keyword: opts?.kw ?? (keyword.trim() || null),
        });
        setPage(res);
        isFirstPageRef.current = !opts?.cursor;
        if (res.rotated) {
          setNotice(res.note ?? "日志已轮转，已重置到最新一页");
          setDetail(null);
          setFullText(null);
          setSelectedId(null);
        } else {
          setNotice(res.note ?? null);
        }
      } catch (e: any) {
        setNotice(String(e?.message ?? e));
      } finally {
        setLoading(false);
      }
    },
    [keyword, limit],
  );

  // 首次进入 / 开关状态变化时刷新
  useEffect(() => {
    void loadStats();
    void loadPage({ cursor: null });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled]);

  // 自动增量：仅当停在首页且开关开启时，每 2.5s 静默刷新首页
  useEffect(() => {
    if (!enabled) return;
    const timer = setInterval(() => {
      if (!isFirstPageRef.current) return;
      void loadStats();
      void loadPage({ cursor: null });
    }, 2500);
    return () => clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled, keyword, limit]);

  const handleSelect = async (row: JournalSummary) => {
    if (selectedId === row.id) {
      setSelectedId(null);
      setDetail(null);
      setFullText(null);
      return;
    }
    setSelectedId(row.id);
    setDetail(null);
    setFullText(null);
    setDetailLoading(true);
    try {
      setDetail(await ipc.journalEvent(row.id));
    } catch (e: any) {
      setNotice(String(e?.message ?? e));
    } finally {
      setDetailLoading(false);
    }
  };

  const handleLoadFull = async () => {
    if (!detail) return;
    try {
      setFullText(await ipc.journalText(detail.id));
    } catch (e: any) {
      setNotice(String(e?.message ?? e));
    }
  };

  const handleCopy = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setNotice(`已复制${label}`);
    } catch {
      setNotice("复制失败，请手动选中文本");
    }
  };

  const items = page?.items ?? [];

  // 按 turn 分组（turn 为空归入「未标注轮次」）
  const grouped: { key: string; rows: JournalSummary[] }[] = [];
  for (const it of items) {
    const key = it.turn ?? "__none__";
    const last = grouped[grouped.length - 1];
    if (last && last.key === key) last.rows.push(it);
    else grouped.push({ key, rows: [it] });
  }

  return (
    <div className="flex flex-col h-full gap-2 min-h-0">
      {/* 工具条：搜索 + 每页条数 + 翻页 + 清空导出 */}
      <div className="flex items-center gap-2 flex-wrap text-[11.5px]">
        <div className="flex items-center gap-1.5 bg-panel2 border border-edge rounded-lg px-2 py-1">
          <Search size={12} className="text-inkdim" />
          <input
            value={keyword}
            onChange={(e) => setKeyword(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void loadPage({ cursor: null });
            }}
            placeholder="搜索关键字（回车）"
            className="bg-transparent outline-none text-ink w-40 placeholder:text-inkdim"
          />
        </div>

        <select
          value={limit}
          onChange={(e) => {
            const n = Number(e.target.value);
            setLimit(n);
            void loadPage({ cursor: null, lim: n });
          }}
          className="bg-panel2 border border-edge rounded-lg px-1.5 py-1 text-ink outline-none cursor-pointer"
        >
          <option value={10}>每页 10</option>
          <option value={20}>每页 20</option>
          <option value={50}>每页 50</option>
        </select>

        <div className="flex items-center gap-1">
          <button
            onClick={() => void loadPage({ cursor: page?.prev_cursor ?? null, dir: "fwd" })}
            disabled={!page?.prev_cursor || loading}
            className="px-2 py-1 rounded-lg border border-edge bg-panel2 text-inkdim hover:text-ink disabled:opacity-40 flex items-center gap-0.5 cursor-pointer"
            title="更新一页"
          >
            <ChevronLeft size={12} />
            更新
          </button>
          <button
            onClick={() => void loadPage({ cursor: page?.next_cursor ?? null, dir: "back" })}
            disabled={!page?.next_cursor || loading}
            className="px-2 py-1 rounded-lg border border-edge bg-panel2 text-inkdim hover:text-ink disabled:opacity-40 flex items-center gap-0.5 cursor-pointer"
            title="更旧一页"
          >
            更旧
            <ChevronRight size={12} />
          </button>
        </div>

        <button
          onClick={() => {
            void loadStats();
            void loadPage({ cursor: null });
          }}
          className="px-2 py-1 rounded-lg border border-edge bg-panel2 text-inkdim hover:text-ink flex items-center gap-1 cursor-pointer"
        >
          <RefreshCw size={12} className={loading ? "animate-spin" : ""} />
          刷新
        </button>

        <button
          onClick={() => {
            if (!confirm("确认清空全部浏览器调试日志？该操作不可恢复。")) return;
            void (async () => {
              try {
                await ipc.journalClear();
                setDetail(null);
                setFullText(null);
                setSelectedId(null);
                await loadStats();
                await loadPage({ cursor: null });
                setNotice("已清空");
              } catch (e: any) {
                setNotice(String(e?.message ?? e));
              }
            })();
          }}
          className="px-2 py-1 rounded-lg border border-edge bg-panel2 text-inkdim hover:text-red-400 flex items-center gap-1 cursor-pointer"
        >
          <Trash2 size={12} />
          清空
        </button>

        <button
          onClick={() => {
            void (async () => {
              try {
                const p = await ipc.journalExport();
                setNotice(`已导出：${p}`);
              } catch (e: any) {
                setNotice(String(e?.message ?? e));
              }
            })();
          }}
          className="px-2 py-1 rounded-lg border border-edge bg-panel2 text-inkdim hover:text-accent flex items-center gap-1 cursor-pointer"
        >
          <FileText size={12} />
          导出
        </button>

        <div className="ml-auto flex items-center gap-3 text-inkdim font-mono text-[11px]">
          <span>共 {page?.total ?? 0} 条</span>
          {stats && <span>{fmtBytes(stats.bytes)}</span>}
        </div>
      </div>

      {/* 提示条 */}
      {notice && (
        <div className="text-[11.5px] px-2 py-1 rounded-lg bg-accent/10 border border-accent/30 text-accent flex items-center gap-1.5">
          <AlertTriangle size={12} />
          <span className="truncate">{notice}</span>
          <button onClick={() => setNotice(null)} className="ml-auto text-inkdim hover:text-ink cursor-pointer">
            ×
          </button>
        </div>
      )}

      {!enabled && (
        <div className="text-[11.5px] px-2 py-1 rounded-lg bg-amber-500/10 border border-amber-500/30 text-amber-300">
          调试日志当前处于关闭状态，不会记录新事件。可在顶部开关中开启后再复现问题。
        </div>
      )}

      {/* 主体：左时间轴 + 右详情 */}
      <div className="flex-1 min-h-0 flex gap-2">
        {/* 左：时间轴 */}
        <div className="flex-1 min-h-0 overflow-y-auto border border-edge rounded-xl bg-black/30 divide-y divide-edge/30">
          {loading && items.length === 0 ? (
            <div className="p-6 flex items-center justify-center gap-2 text-inkdim text-[12px]">
              <Loader2 size={14} className="animate-spin" />
              加载中…
            </div>
          ) : items.length === 0 ? (
            <div className="p-6 text-center text-inkdim text-[12px] leading-relaxed">
              {keyword.trim() ? (
                <>未匹配到含「{keyword}」的事件</>
              ) : (
                <>
                  暂无调试日志。
                  <br />
                  开启顶部开关后，Agent 每次浏览器工具调用、页面快照与人工接管动作都会记录在这里。
                </>
              )}
            </div>
          ) : (
            grouped.map((g) => (
              <div key={g.key}>
                <div className="px-2 py-1 bg-panel3/60 text-[10.5px] text-inkdim font-mono sticky top-0 z-10 backdrop-blur flex items-center gap-2">
                  <Terminal size={10} />
                  <span>{g.key === "__none__" ? "未标注轮次" : `轮次 ${g.key.slice(0, 8)}`}</span>
                  <span className="text-inkdim/60">{g.rows.length} 条</span>
                </div>
                {g.rows.map((row) => {
                  const km = kindMeta(row.kind);
                  const active = selectedId === row.id;
                  return (
                    <button
                      key={row.id}
                      onClick={() => void handleSelect(row)}
                      className={`w-full text-left px-2 py-1.5 flex items-start gap-2 transition-colors cursor-pointer ${
                        active ? "bg-accent/15" : "hover:bg-panel3/60"
                      } ${!row.ok ? "border-l-2 border-red-500/70" : "border-l-2 border-transparent"}`}
                    >
                      <span className={`shrink-0 text-[10px] px-1 py-0.5 rounded border ${km.cls} font-medium`}>
                        {km.label}
                      </span>
                      <span className="min-w-0 flex-1">
                        <span className="flex items-center gap-1.5 text-[10.5px] text-inkdim font-mono">
                          <span>{shortTs(row.ts)}</span>
                          <span className="text-accent/80">{row.tool}</span>
                          {row.dur_ms > 0 && <span>{row.dur_ms}ms</span>}
                          {row.truncated && (
                            <span className="text-amber-400" title={`原始 ${row.orig_chars} 字符，预览已截断`}>
                              ⚠️截断
                            </span>
                          )}
                          {!row.ok && <span className="text-red-400">失败</span>}
                        </span>
                        <span
                          className={`block text-[11.5px] truncate ${
                            active ? "text-ink" : "text-inkdim"
                          }`}
                          title={row.title}
                        >
                          {row.title || "（无标题）"}
                        </span>
                      </span>
                      <span className="shrink-0 text-[10px] text-inkdim/60 font-mono">#{row.id}</span>
                    </button>
                  );
                })}
              </div>
            ))
          )}
        </div>

        {/* 右：详情（点击后才加载） */}
        <div className="w-[46%] shrink-0 min-h-0 flex flex-col border border-edge rounded-xl bg-black/30">
          {detailLoading ? (
            <div className="flex-1 flex items-center justify-center gap-2 text-inkdim text-[12px]">
              <Loader2 size={14} className="animate-spin" />
              读取详情…
            </div>
          ) : !detail ? (
            <div className="flex-1 flex items-center justify-center text-inkdim text-[12px] text-center px-4 leading-relaxed">
              点击左侧任意一条事件，
              <br />
              查看当时的完整现场与 Agent 实际收到的内容。
            </div>
          ) : (
            <>
              {/* 详情头：元数据 + 视图切换 */}
              <div className="px-2 py-1.5 border-b border-edge flex items-center gap-2 flex-wrap text-[10.5px] font-mono text-inkdim">
                <span className="text-ink">#{detail.id}</span>
                <span>{detail.ts}</span>
                <span className="text-accent">{detail.tool}</span>
                <span>{detail.dur_ms}ms</span>
                <span>{detail.orig_chars} 字符</span>
                <div className="ml-auto flex items-center gap-1">
                  <button
                    onClick={() => setViewMode("text")}
                    className={`px-1.5 py-0.5 rounded border cursor-pointer ${
                      viewMode === "text"
                        ? "bg-accent/20 text-accent border-accent/40"
                        : "border-edge text-inkdim hover:text-ink"
                    }`}
                  >
                    原始文本
                  </button>
                  <button
                    onClick={() => setViewMode("json")}
                    className={`px-1.5 py-0.5 rounded border cursor-pointer ${
                      viewMode === "json"
                        ? "bg-accent/20 text-accent border-accent/40"
                        : "border-edge text-inkdim hover:text-ink"
                    }`}
                  >
                    JSON
                  </button>
                </div>
              </div>

              {/* 截断明示条：让用户清楚这是全貌还是残片 */}
              {detail.truncated && (
                <div className="px-2 py-1 bg-amber-500/10 border-b border-amber-500/30 text-[10.5px] text-amber-300 flex items-center gap-1.5">
                  <AlertTriangle size={11} />
                  <span>
                    预览已截断：{detail.orig_chars} → {detail.kept_chars} 字符
                  </span>
                  {detail.text_file && fullText === null && (
                    <button
                      onClick={() => void handleLoadFull()}
                      className="ml-auto px-1.5 py-0.5 rounded border border-amber-500/40 hover:bg-amber-500/20 cursor-pointer"
                    >
                      查看完整原文
                    </button>
                  )}
                  {fullText !== null && <span className="ml-auto">已加载完整原文</span>}
                </div>
              )}

              {/* 正文 */}
              <div className="flex-1 min-h-0 overflow-auto p-2 font-mono text-[11.5px] leading-relaxed whitespace-pre-wrap break-all text-ink">
                {viewMode === "text"
                  ? fullText ?? detail.text
                  : JSON.stringify(
                      {
                        ...detail,
                        text: undefined,
                        payload: detail.payload,
                        fullTextLoaded: fullText !== null,
                      },
                      null,
                      2,
                    )}
              </div>

              {/* 底栏操作 */}
              <div className="px-2 py-1 border-t border-edge flex items-center gap-1.5 text-[10.5px]">
                <button
                  onClick={() => void handleCopy(fullText ?? detail.text, "正文")}
                  className="px-1.5 py-0.5 rounded border border-edge bg-panel2 text-inkdim hover:text-ink flex items-center gap-1 cursor-pointer"
                  title="Agent 实际收到的内容"
                >
                  <Copy size={10} />
                  复制原文
                </button>
                <button
                  onClick={() => void handleCopy(String(detail.id), "事件 ID")}
                  className="px-1.5 py-0.5 rounded border border-edge bg-panel2 text-inkdim hover:text-ink flex items-center gap-1 cursor-pointer"
                >
                  <Copy size={10} />
                  ID
                </button>
                {detail.artifact && (
                  <button
                    onClick={() => void handleCopy(detail.artifact!, "资产路径")}
                    className="px-1.5 py-0.5 rounded border border-edge bg-panel2 text-inkdim hover:text-accent truncate max-w-[45%] cursor-pointer"
                    title={detail.artifact}
                  >
                    资产：{detail.artifact}
                  </button>
                )}
                <span className="ml-auto text-inkdim/60">
                  {detail.turn ? `轮次 ${detail.turn.slice(0, 8)}` : "未标注轮次"}
                </span>
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
