import { memo } from "react";

import { Clock } from "./Icons";
import { formatDuration, useElapsedMs } from "../utils/duration";

/**
 * 对话末尾「常驻运行计时器」—— 唯一的实时计时出口。
 *
 * ## 为什么要单独抽成一个叶组件（2026-12-25 性能修复）
 *
 * 此前 `useElapsedMs` 是被上提到 `ChatView` 根上调用的，于是每次 tick（200ms）
 * 都会让 **ChatView 整棵对话树重渲染**：无虚拟化的 `groupedItems.map(...)` +
 * 未 memo 的 `MessageItem` / `ExecutionProcessBlock` / `ToolCard`。
 * 当单次渲染耗时超过 tick 间隔时，interval 回调开始堆积，主线程饱和，
 * 连 `message:final` / `queue:update` 这类事件回调都被排到长队列末尾 ——
 * 外在表现就是「运行中发消息要十几秒才上屏 / 才进待执行列表」。
 *
 * 现在把持有 `now` state 的 hook 下沉到本叶组件内部：
 * tick 只重渲染这一个 `<span>`，父组件（ChatView）完全不参与，
 * 重渲染范围从「整棵对话树」收敛为「一个文本节点」。
 *
 * 本组件自身也用 `memo` 包裹：父组件因其它原因重渲染时，
 * 只要 `anchorMs` / `active` 未变就不会重新计算。
 */
export const RunningClock = memo(function RunningClock({
  anchorMs,
  active,
  prefix = "正在执行...",
}: {
  /** 计时基准时刻（epoch ms）。为空时不启动定时器。 */
  anchorMs: number | null;
  /** 是否计时；false 时零开销且不渲染任何内容。 */
  active: boolean;
  /** 文案前缀，默认「正在执行...」 */
  prefix?: string;
}) {
  const elapsedMs = useElapsedMs(anchorMs, active);
  if (!active) return null;

  return (
    <div className="inline-flex items-center gap-1 text-[11px] text-accent font-mono select-none px-0.5 mt-0.5 animate-in fade-in duration-150">
      <Clock size={12} className="animate-spin shrink-0" />
      <span className="tabular-nums">
        {prefix} {formatDuration(elapsedMs)}
      </span>
    </div>
  );
});
