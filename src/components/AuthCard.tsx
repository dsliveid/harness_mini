import { useStore } from "../store";
import {
  ShieldAlert,
  Monitor,
} from "./Icons";

interface AuthCardProps {
  sessionId: string;
  targetUrl?: string;
  reason?: string;
  onHealed?: () => void;
}

/**
 * 未登录提示卡片（2026-12-02 重构）
 *
 * 登录态快照 (StorageState) 机制已整体移除，不再提供「注入登录态快照」。
 * 免登唯一通道是持久化浏览器 profile 的原生缓存：用户在视窗内人工登录一次后，
 * 只要登录未过期，下次进入浏览器即自动保持登录（与普通浏览器一致），
 * 全程没有任何自动注入/自动登录动作。
 */
export function AuthCard({ sessionId, targetUrl, reason }: AuthCardProps) {
  const openBrowserDetachedFor = useStore((s) => s.openBrowserDetachedFor);

  // 【2026-12-03 需求纠偏】主入口改为直接打开独立窗口：
  // 用户在对话里遇到「需要人工登录」时，最不希望的就是弹窗把对话盖住，
  // 独立窗口可以并排放在旁边边看对话边操作。
  const handleOpenInspector = () => {
    void openBrowserDetachedFor(sessionId, "view");
  };

  return (
    <div className="my-2 p-3.5 rounded-xl border border-amber-500/30 bg-amber-500/5 flex flex-col gap-3 text-[12px] shadow-xs">
      <div className="flex items-start justify-between gap-3">
        <div className="flex items-center gap-2">
          <ShieldAlert size={18} className="text-amber-400 shrink-0" />
          <div>
            <div className="font-semibold text-ink flex items-center gap-2">
              <span>需要人工登录</span>
              <span className="text-[10.5px] px-2 py-0.5 rounded-full bg-amber-500/15 text-amber-400 border border-amber-500/30 font-normal">
                需要登录态 / HITL
              </span>
            </div>
            <div className="text-[11.5px] text-inkdim mt-0.5">
              {reason
                ? `页面处于未登录态 (检测原因: ${reason})`
                : "目标页面检测到未登录重定向或登录态已过期。请在浏览器视窗中人工完成一次登录，登录态会由浏览器缓存自动保留。"}
              {targetUrl && (
                <span className="ml-1 font-mono text-ink/80 text-[11px]">[{targetUrl}]</span>
              )}
            </div>
          </div>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2 pt-1 border-t border-edge/40">
        <button
          onClick={() => handleOpenInspector()}
          className="px-3 py-1.5 rounded-lg bg-blue-600 hover:bg-blue-500 text-white font-medium text-[11.5px] flex items-center gap-1.5 transition-colors cursor-pointer shadow-xs"
        >
          <Monitor size={13} />
          <span>打开浏览器视窗人工登录</span>
        </button>
      </div>
    </div>
  );
}
