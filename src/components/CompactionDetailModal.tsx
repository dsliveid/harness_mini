import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { ipc } from "../ipc";
import { useStore } from "../store";
import { Markdown } from "./Markdown";
import type { CompactionReq } from "../types";
import {
  Sparkles,
  Check,
  Edit2,
  Eye,
  RotateCw,
  Clock,
  X,
} from "./Icons";

/**
 * 压缩详情弹窗（统一审批侧栏专用）
 *
 * 关键契约（v1.0）：组件挂载即调用 pause_compaction —— 「点开详情即暂停倒计时、转手动模式」，
 * 后端 pause_flag 置位后不再自动超时应用，必须由用户显式确认或跳过。
 *
 * 渲染位置：通过 `createPortal` 挂到 `document.body`。
 * 原因——审批坞（`ApprovalDock`）使用了 `backdrop-blur-md`，其 `backdrop-filter`
 * 会创建一个新的 containing block，使内部 `fixed inset-0` 相对**浮窗**而非视口定位；
 * 叠加浮窗的 `overflow-hidden` 还会裁剪弹窗。Portal 到 body 可彻底脱离该影响，
 * 保证弹窗始终是独立的全屏遮罩层，且不影响左侧浮动窗的布局与滚动。
 */
export function CompactionDetailModal({
  pending,
  onClose,
}: {
  pending: CompactionReq;
  onClose: () => void;
}) {
  const pauseCompaction = useStore((s) => s.pauseCompaction);
  const acknowledgeSettled = useStore((s) => s.acknowledgeSettled);
  const compactionDone = useStore((s) => s.compactionDone);
  const pushToast = useStore((s) => s.pushToast);

  const [mode, setMode] = useState<"preview" | "edit">("preview");
  const [draftSummary, setDraftSummary] = useState<string>(pending.summary ?? "");
  const [busy, setBusy] = useState<boolean>(false);
  // 打开即暂停：记录打开瞬间的剩余倒计时（此后不再自动推进）
  const [remainAtOpen] = useState<number>(() => Math.max(0, (pending.deadlineMs ?? 0) - Date.now()));

  useEffect(() => {
    setDraftSummary(pending.summary ?? "");
  }, [pending.eventId, pending.summary]);

  // 打开即暂停倒计时（转手动模式，后端停止自动应用）
  useEffect(() => {
    void pauseCompaction(pending.eventId);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pending.eventId]);

  const settled = pending.settled === true;

  const handleConfirm = async () => {
    setBusy(true);
    try {
      await ipc.respondCompaction(pending.eventId, true, draftSummary);
      compactionDone(pending.eventId);
      pushToast("已确认并应用上下文压缩，Agent 继续执行下一步");
      onClose();
    } catch (e) {
      pushToast(`确认压缩失败: ${e}`);
    } finally {
      setBusy(false);
    }
  };

  const handleSkip = async () => {
    setBusy(true);
    try {
      await ipc.respondCompaction(pending.eventId, false, "");
      compactionDone(pending.eventId);
      pushToast("已跳过本次上下文压缩");
      onClose();
    } catch (e) {
      pushToast(`跳过压缩失败: ${e}`);
    } finally {
      setBusy(false);
    }
  };

  const handleAcknowledge = async () => {
    await acknowledgeSettled(pending.eventId);
    onClose();
  };

  return createPortal(
    <div className="fixed inset-0 z-[80] bg-black/50 flex items-center justify-center" onMouseDown={onClose}>
      <div
        className="bg-panel2 border border-edge rounded-2xl w-[760px] max-h-[82vh] flex flex-col shadow-2xl overflow-hidden"
        onMouseDown={(e) => e.stopPropagation()}
      >
        {/* 头部 */}
        <div className="h-12 px-5 border-b border-edge/60 flex items-center justify-between shrink-0">
          <div className="flex items-center gap-2">
            {settled ? <Clock size={16} className="text-amber-400" /> : <Sparkles size={16} className="text-accent" />}
            <span className="font-medium">{settled ? "上下文已自动压缩" : "上下文自动压缩确认"}</span>
            {!settled && (
              <span className="text-[11px] px-2 py-0.5 rounded-full bg-emerald-500/10 text-emerald-400 border border-emerald-500/20">
                已暂停倒计时 · 手动模式
              </span>
            )}
            {!settled && remainAtOpen > 0 && (
              <span className="text-[11px] px-2 py-0.5 rounded-full bg-accent/10 text-accent border border-accent/20 font-mono">
                暂停于 {Math.ceil(remainAtOpen / 1000)}s
              </span>
            )}
          </div>
          <button
            className="w-7 h-7 rounded-lg hover:bg-panel3 flex items-center justify-center text-inkdim hover:text-ink transition-colors"
            onClick={onClose}
          >
            <X size={15} />
          </button>
        </div>

        <div className="flex-1 overflow-y-auto px-5 py-4 flex flex-col gap-3">
          {/* 压缩范围指标 */}
          <div className="grid grid-cols-3 gap-2 p-2.5 rounded-xl bg-panel/60 border border-edge text-[12px]">
            <div className="flex flex-col">
              <span className="text-inkdim text-[11px]">压缩起止范围</span>
              <span className="font-mono text-ink font-medium mt-0.5">
                第 {pending.startSeq ?? 0} ~ {pending.endSeq ?? 0} 条
              </span>
            </div>
            <div className="flex flex-col">
              <span className="text-inkdim text-[11px]">消息条数</span>
              <span className="text-ink mt-0.5">共 {pending.messageCount ?? 0} 条</span>
            </div>
            <div className="flex flex-col">
              <span className="text-inkdim text-[11px]">原占用 Token 预估</span>
              <span className="text-accent font-mono font-medium mt-0.5">
                约 {(pending.tokensBefore ?? 0).toLocaleString()} tokens
              </span>
            </div>
          </div>

          {/* 范围预览 */}
          <div className="text-[11px] text-inkdim flex items-center gap-2 px-1">
            <span className="shrink-0 text-ink/70">范围起点：</span>
            <span className="truncate italic">"{pending.startPreview}"</span>
            <span className="shrink-0 text-ink/70 ml-2">范围终点：</span>
            <span className="truncate italic">"{pending.endPreview}"</span>
          </div>

          {/* 模式切换 */}
          {!settled && (
            <div className="flex items-center gap-1 bg-panel p-1 rounded-lg border border-edge w-fit">
              <button
                type="button"
                className={`px-2.5 py-1 rounded text-[12px] flex items-center gap-1.5 transition-colors ${
                  mode === "preview" ? "bg-panel2 text-accent font-medium shadow-xs" : "text-inkdim hover:text-ink"
                }`}
                onClick={() => setMode("preview")}
              >
                <Eye size={13} />
                <span>查看内容</span>
              </button>
              <button
                type="button"
                className={`px-2.5 py-1 rounded text-[12px] flex items-center gap-1.5 transition-colors ${
                  mode === "edit" ? "bg-panel2 text-accent font-medium shadow-xs" : "text-inkdim hover:text-ink"
                }`}
                onClick={() => setMode("edit")}
              >
                <Edit2 size={13} />
                <span>编辑 / 补充</span>
              </button>
            </div>
          )}

          {/* 内容区 */}
          <div className="rounded-xl border border-edge bg-panel overflow-hidden">
            {mode === "preview" || settled ? (
              <div className="p-3.5 max-h-[46vh] overflow-y-auto text-[13px] leading-relaxed">
                <Markdown content={draftSummary} />
              </div>
            ) : (
              <div className="flex flex-col">
                <div className="px-3 py-1.5 bg-panel2/60 border-b border-edge/60 text-[11px] text-inkdim">
                  可在下方 Markdown 中直接修改或在末尾追加人工补充说明（支持标准 Markdown）
                </div>
                <textarea
                  className="w-full p-3 bg-transparent text-[13px] font-mono outline-none resize-y min-h-[240px] max-h-[46vh] text-ink"
                  value={draftSummary}
                  onChange={(e) => setDraftSummary(e.target.value)}
                  placeholder="在此输入或补充备忘录内容..."
                />
              </div>
            )}
          </div>
        </div>

        {/* 底部操作 */}
        <div className="h-14 px-5 border-t border-edge/60 flex items-center justify-between shrink-0">
          <div className="text-[12px] text-inkdim">
            {settled
              ? "压缩备忘录已注入后续上下文，流程已继续执行。"
              : "已暂停自动倒计时，仅由您手动确认或跳过，不会自动应用。"}
          </div>
          <div className="flex items-center gap-2.5">
            {settled ? (
              <button
                type="button"
                className="px-4 py-1.5 rounded-lg bg-panel hover:bg-panel3 border border-edge text-ink text-[12px] font-medium transition-colors shadow-xs"
                onClick={() => void handleAcknowledge()}
              >
                我知道了
              </button>
            ) : (
              <>
                <button
                  type="button"
                  disabled={busy}
                  className="px-3.5 py-1.5 rounded-lg border border-edge hover:bg-panel3 text-inkdim hover:text-ink text-[12px] font-medium transition-colors"
                  onClick={() => void handleSkip()}
                >
                  跳过本次压缩
                </button>
                <button
                  type="button"
                  disabled={busy}
                  className="px-4 py-1.5 rounded-lg bg-accent hover:bg-blue-500 text-white text-[12px] font-medium transition-colors flex items-center gap-1.5 shadow-sm"
                  onClick={() => void handleConfirm()}
                >
                  {busy ? <RotateCw size={13} className="animate-spin" /> : <Check size={14} />}
                  <span>确认并应用（继续执行）</span>
                </button>
              </>
            )}
          </div>
        </div>
      </div>
    </div>,
    document.body
  );
}
