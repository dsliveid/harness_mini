import { useState } from "react";
import { Markdown } from "./Markdown";
import type { SessionCompaction } from "../types";
import { Sparkles, ChevronDown, ChevronRight } from "./Icons";

/**
 * 已完成压缩的历史折叠卡片。
 *
 * 说明（统一审批侧栏治理 v1.0）：本文件原先还导出一个 `CompactionBanner`
 * ——会话内嵌的**大尺寸**压缩确认横幅。该组件因以下原因已下线：
 *   1. 与左侧审批坞（`ApprovalDock`）重复渲染同一个 `CompactionRequest`；
 *   2. 它内部的 30 秒倒计时是**纯前端装饰**（只改本地 `timedOut` 标记），
 *      无法真正暂停后端定时器，与「点查看 → 暂停 → 手动模式」的新流程冲突。
 * 现压缩确认统一由 `ApprovalDock` 内的 `CompactionItem` 承载，
 * 点击「查看内容」打开 `CompactionDetailModal` 并暂停倒计时。
 */
export function CompactedHistoryCard({
  compaction,
}: {
  compaction: SessionCompaction;
}) {
  const [expanded, setExpanded] = useState(false);

  return (
    <div className="my-2 mx-auto w-full max-w-[820px] rounded-xl border border-edge/80 bg-panel2/70 overflow-hidden shadow-xs">
      <button
        type="button"
        className="w-full px-4 py-2.5 flex items-center justify-between text-left hover:bg-panel3/50 transition-colors"
        onClick={() => setExpanded(!expanded)}
      >
        <div className="flex items-center gap-2.5 text-[12px]">
          <div className="w-5 h-5 rounded-md bg-accent/15 text-accent flex items-center justify-center">
            <Sparkles size={12} />
          </div>
          <span className="font-medium text-ink">
            历史对话已压缩（第 {compaction.startSeq ?? 0} ~ {compaction.endSeq ?? 0} 条消息）
          </span>
          <span className="text-inkdim text-[11px]">
            · 释放约 {(compaction.tokensBefore ?? 0).toLocaleString()} tokens
          </span>
        </div>
        <div className="flex items-center gap-1 text-[11px] text-accent">
          <span>{expanded ? "收起备忘" : "查看备忘录"}</span>
          {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        </div>
      </button>

      {expanded && (
        <div className="px-4 pb-4 pt-2 border-t border-edge/60 bg-panel/50 text-[13px] leading-relaxed animate-in fade-in duration-150">
          <div className="text-[11px] text-inkdim mb-2 font-mono flex items-center justify-between">
            <span>压缩生成时间：{new Date(compaction.createdAt).toLocaleString("zh-CN")}</span>
            <span className="text-[11px] text-accent/80 font-sans">前序原始对话已完整保留展示在上方</span>
          </div>
          <Markdown content={compaction.summaryMarkdown} />
        </div>
      )}
    </div>
  );
}
