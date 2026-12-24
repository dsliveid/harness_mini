import { Check, ChevronDown, Globe, Monitor, Palette } from "./Icons";

/**
 * 调试入口下拉（2026-12-16 新增「虚拟桌面」；2026-12-24 新增「设计器」）。
 *
 * 为什么抽成独立组件而不是塞进 TopBar 内联：
 * TopBar 已达 690 行且内部已有 3 个内联下拉（ws / mode / model），
 * 再内联一份会让「调试入口」的点击语义（含 Ctrl 键分支、草稿态分支、红点）
 * 埋进 400 行后的 JSX 里，后续加第三个目标（如「真机调试」）时难维护。
 * 本组件把「入口按钮 + 下拉面板」收在一个文件，TopBar 只保留
 * `openMenu === "debug"` 的开关与回调，符合最小侵入原则。
 *
 * 样式严格对齐 TopBar 现有下拉：`bg-panel2` + `border-edge/80` + `rounded-xl`
 * + `animate-in fade-in zoom-in-95`，遮罩用 `fixed inset-0 z-40`，
 * 选中态用 `bg-accent/15 text-accent`（主色是 accent，**不是** primary）。
 */
export interface DesktopDropdownProps {
  /** 下拉是否展开（由 TopBar 的 openMenu 状态驱动） */
  open: boolean;
  onToggle: () => void;
  onClose: () => void;
  /** 是否有未加入面板的会话在后台用了浏览器（决定红点） */
  hasBrowserActivityHint: boolean;
  /** 红点 tooltip 里的会话数量 */
  activityCount: number;
  /**
   * 打开网页调试。detached=true 主点击语义（独立窗口），
   * false = Ctrl/Meta+点击（主窗口内浮窗）—— 语义与改造前完全一致。
   */
  onOpenBrowser: (detached: boolean) => void;
  /** 打开虚拟桌面工作台（纯独立窗口，无浮窗形态） */
  onOpenDesktop: () => void;
  /**
   * 打开设计器（纯独立窗口，与虚拟桌面统一：不再有 Ctrl 浮窗分支）。
   */
  onOpenDesigner: () => void;
  /** 设计器浮窗当前是否已打开（仅浮窗形态下有意义） */
  designerOpen: boolean;
}

export function DesktopDropdown({
  open,
  onToggle,
  onClose,
  hasBrowserActivityHint,
  activityCount,
  onOpenBrowser,
  onOpenDesktop,
  onOpenDesigner,
  designerOpen,
}: DesktopDropdownProps) {
  return (
    <div className="relative shrink-0">
      <button
        onClick={onToggle}
        className={`relative flex items-center gap-1.5 h-8 px-2.5 rounded-lg text-[12px] shrink-0 border transition-colors cursor-pointer ${
          open
            ? "border-accent/50 bg-accent/10 text-ink"
            : "border-edge/60 bg-panel hover:bg-panel3 text-inkdim hover:text-ink"
        }`}
        title="调试工作台：网页调试（浏览器）/ 虚拟桌面（任意 Windows 程序）"
      >
        <Globe size={13} className="text-blue-400" />
        <span>调试</span>
        <ChevronDown size={11} className={`transition-transform ${open ? "rotate-180" : ""}`} />
        {hasBrowserActivityHint && (
          <span
            className="absolute -top-0.5 -right-0.5 w-2 h-2 rounded-full bg-red-500 ring-2 ring-panel"
            title={`有 ${activityCount} 个未加入面板的会话在后台使用了浏览器`}
          />
        )}
      </button>

      {open && (
        <>
          <div className="fixed inset-0 z-40" onMouseDown={onClose} />
          <div className="absolute right-0 top-10 z-50 w-[236px] bg-panel2 border border-edge/80 rounded-xl shadow-2xl p-1 animate-in fade-in zoom-in-95 duration-100">
            <div className="px-2 py-1 text-[10.5px] font-medium text-inkdim">调试目标</div>

            <button
              onClick={(e) => {
                // Ctrl/Meta 保留「主窗口内浮窗」语义（与改造前一致，不要改）
                const detached = !(e.ctrlKey || e.metaKey);
                onClose();
                onOpenBrowser(detached);
              }}
              className="w-full text-left px-2 py-1.5 rounded-md text-[11.5px] transition-colors flex items-center gap-2 cursor-pointer text-ink/90 hover:bg-panel3 hover:text-ink"
              title="打开网页调试工作台（独立窗口，可拖到第二块屏幕与对话并排）&#10;按住 Ctrl 点击 = 改为在主窗口内浮窗打开"
            >
              <Globe size={12} className="text-blue-400 shrink-0" />
              <div className="flex-1 min-w-0">
                <div className="truncate">网页调试</div>
                <div className="text-[9.5px] text-inkdim/80 truncate">
                  浏览器 CDP：截图 / 元素 / 控制台
                </div>
              </div>
            </button>

            <button
              onClick={() => {
                onClose();
                onOpenDesktop();
              }}
              className="w-full text-left px-2 py-1.5 rounded-md text-[11.5px] transition-colors flex items-center gap-2 cursor-pointer text-ink/90 hover:bg-panel3 hover:text-ink"
              title="打开虚拟桌面工作台（独立窗口，多标签：每个被控程序一个 Tab）&#10;窗口已打开时再次点击会唤起并聚焦"
            >
              <Monitor size={12} className="text-emerald-400 shrink-0" />
              <div className="flex-1 min-w-0">
                <div className="truncate">虚拟桌面</div>
                <div className="text-[9.5px] text-inkdim/80 truncate">
                  隐藏桌面隔离：PrintWindow 截图 / 坐标注入
                </div>
              </div>
            </button>

            <button
              onClick={() => {
                onClose();
                onOpenDesigner();
              }}
              className={`w-full text-left px-2 py-1.5 rounded-md text-[11.5px] transition-colors flex items-center gap-2 cursor-pointer ${
                designerOpen ? "bg-accent/15 text-accent" : "text-ink/90 hover:bg-panel3 hover:text-ink"
              }`}
              title="打开设计器（独立窗口，多标签：界面预览 / UI 规范 / 交互 / 表结构 / 接口）"
            >
              <Palette size={12} className={designerOpen ? "text-accent shrink-0" : "text-fuchsia-400 shrink-0"} />
              <div className="flex-1 min-w-0">
                <div className="truncate">设计器</div>
                <div className="text-[9.5px] text-inkdim/80 truncate">
                  docs/design：界面预览 / 交互 / 表结构 / 接口
                </div>
              </div>
              {designerOpen && <Check size={12} className="text-accent shrink-0" />}
            </button>
          </div>
        </>
      )}
    </div>
  );
}
