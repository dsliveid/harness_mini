import { useEffect } from "react";
import { useAppEvents } from "./events";
import { useStore, SUBAGENT_MIN_PANEL_WIDTH, MAIN_PANEL_MIN_WIDTH } from "./store";
import { ArchiveModal } from "./components/ArchiveModal";
import { ChatView } from "./components/ChatView";
import { Composer } from "./components/Composer";
import { DataDirGate } from "./components/DataDirGate";
import { DiffModal } from "./components/DiffModal";
import { GrowthModal } from "./components/GrowthModal";
import { PendingQueue } from "./components/PendingQueue";
import { PromptHost } from "./components/PromptModal";
import { ProjectSettingsModal } from "./components/ProjectSettingsModal";
import { SettingsModal } from "./components/SettingsModal";
import { SessionSettingsModal } from "./components/SessionSettingsModal";
import { Sidebar } from "./components/Sidebar";
import { TempActions } from "./components/TempActions";
import { Toasts } from "./components/Toasts";
import { TokenStatsModal } from "./components/TokenStatsModal";
import { LogViewerModal } from "./components/LogViewerModal";
import { TopBar } from "./components/TopBar";
import { CollaboratorBar } from "./components/CollaboratorBar";
import { CollaboratorView } from "./components/CollaboratorView";
import { ApprovalDock } from "./components/ApprovalDock";
import { SubagentResizeHandle } from "./components/SubagentResizeHandle";
import { CreateCollaboratorModal } from "./components/CreateCollaboratorModal";
import { EditCollaboratorModal } from "./components/EditCollaboratorModal";
import { ModelMatrixModal } from "./components/ModelMatrixModal";
import { ImageLightboxModal } from "./components/ImageLightboxModal";
import { DiagramLightboxModal } from "./components/DiagramLightboxModal";
import { BrowserInspectorHost } from "./browser-panel/BrowserInspectorHost";
import { WindowHeader } from "./components/WindowHeader";

import { DRAFT_ID } from "./types";

const EMPTY_COLLABS: any[] = [];

export default function App() {
  useAppEvents();
  const bootstrap = useStore((s) => s.bootstrap);
  const ready = useStore((s) => s.ready);
  const tempClearing = useStore((s) => s.tempClearing);
  const activeCollaboratorId = useStore((s) => s.activeCollaboratorId);
  const activeSubprocessId = useStore((s) => s.activeSubprocessId);
  const activeSubagentId = useStore((s) => s.activeSubagentId);
  const currentParentId = useStore((s) => s.currentId);
  const allCollabs = useStore((s) => s.collaborators);
  const collabs = currentParentId ? allCollabs[currentParentId] ?? EMPTY_COLLABS : EMPTY_COLLABS;
  const subagentPanelWidth = useStore((s) => s.subagentPanelWidth);

  // 判定右侧分屏当前要激活的面板类型与 ID（新对话草稿或无会话时不开启右侧分屏）
  const hasValidParent = !!currentParentId && currentParentId !== DRAFT_ID;
  const activeSideId = hasValidParent
    ? activeSubprocessId || activeCollaboratorId || activeSubagentId
    : null;
  // 审批坞已改为左侧浮窗（挂在 ChatView 的 relative 容器内），不再依赖右侧分栏可见性，
  // 因此这里不再因「存在待审批」而凭空撑开一个空侧栏。
  const sidePanelVisible = hasValidParent && Boolean(activeSideId);
  const isCollaborator = activeCollaboratorId
    ? true
    : activeSubprocessId
    ? false
    : activeSubagentId
    ? collabs.some((c) => c.id === activeSubagentId)
    : false;

  useEffect(() => {
    void bootstrap();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 窗口聚焦状态直接驱动「前台会话」上报：
  // - 窗口聚焦且有会话 → 上报会话 ID（后端据此做前置豁免，正在看的会话不被点亮）
  // - 窗口失焦 / 无会话 → 上报 null（此后完成的 run 会被标记未读）
  // 用 DOM 的 focus/blur 而非 Tauri window 事件，跨平台一致且无需额外 API 权限。
  useEffect(() => {
    const sessionId = hasValidParent ? currentParentId : null;
    const report = (active: boolean) => {
      useStore.getState().setActiveSession(active ? sessionId : null);
    };
    report(true);
    const onFocus = () => report(true);
    const onBlur = () => report(false);
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onBlur);
    };
  }, [hasValidParent, currentParentId]);

  if (!ready) {
    return (
      <div className="h-full flex flex-col text-[14px]">
        <WindowHeader />
        <div className="flex-1 flex items-center justify-center text-inkdim">加载中…</div>
      </div>
    );
  }

  return (
    <div className="h-full flex flex-col text-[14px]">
      <WindowHeader />
      <div className="flex-1 min-h-0 flex overflow-x-auto scrollbar-none">
        <Sidebar />
        <div
          style={{ minWidth: `${MAIN_PANEL_MIN_WIDTH}px` }}
          className="flex-1 flex flex-col relative overflow-hidden"
        >
          <TopBar />
          <CollaboratorBar />
          <ChatView />
          <PendingQueue />
          <div className="relative">
            <Composer />
            {/* 临时空间操作（变更 / 临时目录 / 合并 / 清空空间）：悬浮在输入框上方左对齐 */}
            <TempActions />
          </div>
          {tempClearing && (
            <div className="absolute inset-0 z-40 bg-black/40 flex items-center justify-center">
              <div className="bg-panel2 border border-edge rounded-xl px-6 py-5 flex flex-col items-center gap-3 shadow-xl">
                <span className="w-6 h-6 rounded-full border-2 border-edge border-t-accent animate-spin" />
                <span className="text-[13px] text-inkdim">正在删除临时空间…</span>
              </div>
            </div>
          )}
        </div>
        {sidePanelVisible && (
          <>
            <SubagentResizeHandle />
            <div
              style={{
                width: `${Math.max(SUBAGENT_MIN_PANEL_WIDTH, Math.min(subagentPanelWidth, window.innerWidth - 240 - MAIN_PANEL_MIN_WIDTH))}px`,
                minWidth: `${SUBAGENT_MIN_PANEL_WIDTH}px`,
              }}
              className="shrink-0 flex flex-col min-h-0 overflow-hidden"
            >
              {/* 统一审批坞已改为左侧浮窗（见 ChatView 的 relative 容器），此处仅渲染会话详情 */}
              {activeSideId && <CollaboratorView collaboratorId={activeSideId} />}
            </div>
          </>
        )}
      </div>
      <SettingsModal />
      <SessionSettingsModal />
      <ProjectSettingsModal />
      <ArchiveModal />
      <DiffModal />
      <GrowthModal />
      <TokenStatsModal />
      <LogViewerModal />
      <CreateCollaboratorModal />
      <EditCollaboratorModal />
      <ModelMatrixModal />
      <ImageLightboxModal />
      <DiagramLightboxModal />
      <BrowserInspectorHost />
      {/* 虚拟桌面调试面板已于 2026-12-24 改为纯独立窗口（DesktopPanelApp），
          主窗口不再挂载浮窗宿主 —— 会话事件的唯一消费者是独立窗口自身。 */}
      {/* 设计器同为纯独立窗口（DesignPanelApp，2026-12-24），主窗口不挂载宿主。 */}
      <PromptHost />
      <Toasts />
      <DataDirGate />
    </div>
  );
}
