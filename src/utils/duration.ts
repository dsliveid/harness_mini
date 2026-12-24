import { useEffect, useState } from "react";

/**
 * 时长统一格式化（全站单一事实源）
 *
 * - < 60s  ：`12.3s`（保留一位小数，便于观察秒级抖动）
 * - < 1h   ：`2分05秒`（分秒结构，长任务更易读）
 * - 其余   ：`1:02:05`
 *
 * 注意：负数 / NaN / null 一律返回空串，由调用方决定是否兜底展示。
 */
export function formatDuration(ms?: number | null): string {
  if (ms == null || isNaN(ms)) return "";
  const v = ms < 0 ? 0 : ms;
  if (v < 60_000) return `${(v / 1000).toFixed(1)}s`;
  if (v < 3_600_000) {
    const mins = Math.floor(v / 60_000);
    const secs = Math.floor((v % 60_000) / 1000);
    return `${mins}分${String(secs).padStart(2, "0")}秒`;
  }
  const h = Math.floor(v / 3_600_000);
  const m = Math.floor((v % 3_600_000) / 60_000);
  const s = Math.floor((v % 60_000) / 1000);
  return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

/**
 * 紧凑时钟格式，专供「常驻计时器」使用：秒级宽度恒定、不跳字。
 * - < 1h ：`01:23`
 * - 其余 ：`1:02:05`
 */
export function formatClock(ms?: number | null): string {
  if (ms == null || isNaN(ms) || ms < 0) return "00:00";
  if (ms < 3_600_000) {
    const mins = Math.floor(ms / 60_000);
    const secs = Math.floor((ms % 60_000) / 1000);
    return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
  }
  const h = Math.floor(ms / 3_600_000);
  const m = Math.floor((ms % 3_600_000) / 60_000);
  const s = Math.floor((ms % 60_000) / 1000);
  return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

/**
 * 实时耗时计时 hook（本地纯时钟，不发起任何 IPC / 网络请求）
 *
 * @param startedAt 计时基准时刻（epoch ms）。可来自消息 createdAt、工具事件 createdAt、
 *                  或轮次起点的 turnStartTime —— 一律取服务端/落库时间戳，避免前端重启或
 *                  切会话后计时归零。为空时返回 0。
 * @param active    是否计时；false 时不启动定时器（无运行任务时零开销）
 * @param tickMs    刷新间隔，默认 500ms。
 *
 * ⚠️ 性能纪律（2026-12-25 修复上屏延迟时确立，务必遵守）：
 * 1. 本 hook 会把「now」写进**调用组件自身**的 state，因此**绝不可在高层组件
 *    （如 ChatView 根、消息列表容器）调用** —— 那会让每个 tick 都重渲染整棵子树。
 *    正确做法是封装成独立叶组件（参考 `components/RunningClock.tsx`），
 *    让 tick 只落在一个文本节点上。
 * 2. 显示粒度都是「秒」（formatClock / formatDuration），500ms 足以保证秒位不跳帧，
 *    相比 200ms 直接把定时器回调和重渲染次数降到 1/2.5。
 */
export function useElapsedMs(startedAt?: number | null, active = true, tickMs = 500): number {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (!active || !startedAt) return;
    // 基准变化（新一轮开始）时立刻对齐一次，避免用到上一轮的陈旧 now
    setNow(Date.now());
    const t = window.setInterval(() => setNow(Date.now()), tickMs);
    return () => window.clearInterval(t);
  }, [active, startedAt, tickMs]);

  if (!active || !startedAt) return 0;
  return Math.max(0, now - startedAt);
}
