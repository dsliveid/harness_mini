import { useEffect, useMemo, useRef } from "react";
import { useStore } from "../store";
import { desktopListSessions } from "../desktop-panel/bridge";
import { DesktopInspector } from "../desktop-panel/DesktopInspector";
import type { DesktopPanelApi } from "../desktop-panel/types";

/**
 * 主窗口内的虚拟桌面调试浮窗宿主（2026-12-16，对 BrowserInspectorHost 的同构改造）。
 *
 * 职责：把主 store 的虚拟桌面面板 slice 适配成 DesktopPanelApi 注入给受控组件
 * DesktopInspector，并负责浮窗显隐（showDesktopInspector）。
 *
 * 🚨 显隐为何放在这一层（沿用 BrowserInspectorHost 的设计意图，勿改成组件内自判）：
 * 组件本身**不判断 show**，由宿主决定挂载与否 ——
 *   · 主窗口浮窗：按 showDesktopInspector 挂载/卸载（本文件）
 *   · 独立窗口：由窗口自身生命周期决定，窗口存在即渲染
 * 两种宿主各管各的。若把 `if (!show) return null` 塞进组件内部，
 * 独立窗口上下文里 showDesktopInspector 恒为 false（那是主窗口 store 的值），
 * 组件会永远不渲染 —— 这正是当初拆出宿主层的原因。
 *
 * 与浏览器面板的差异：本面板**没有多 tab 白名单**，只有一个「当前观察会话」，
 * 因为虚拟桌面会话由 Agent 侧 desktop_launch 产生，与进程同生命周期，数量少。
 */
export function DesktopInspectorHost() {
  const show = useStore((s) => s.showDesktopInspector);
  const setShow = useStore((s) => s.setShowDesktopInspector);
  const sessionKey = useStore((s) => s.desktopInspectorSession);
  const setSession = useStore((s) => s.setDesktopInspectorSession);
  const pushToast = useStore((s) => s.pushToast);

  /** 本次「面板打开」是否已经探活过（防空转 + 防 StrictMode 双跑） */
  const probedRef = useRef(false);
  /** 探活是否正在进行（严格去重：上一次未返回绝不再发） */
  const probingRef = useRef(false);

  /**
   * 探活兜底：面板打开但不知道看哪个会话时，问后端一次「现在有哪些活跃会话」。
   *
   * 覆盖两类必然出现的场景：
   *   1. Agent 早已 desktop_launch 完，用户后来才点开面板 —— 事件早就发过了，
   *      前端没在监听（或监听到了但那时面板还没开），不探活就永远空态；
   *   2. 页面刷新 / WebView 重载 —— store 里 sessionKey 是内存态、刻意不持久化，
   *      刷新后必然为 null，而后端会话其实还活着。
   *
   * 为什么只试一次（而不是像画面那样 2.5s 轮询）：
   *   · 探活只是「补一次缺失的初始状态」，状态来源是事件流；只要事件通道正常，
   *     后续变化由 desktop:session_started / closed 推送，无需重复问。
   *   · 若做成轮询，一个后端暂时不可用（或本就无会话）的状态会被反复请求，
   *     属于纯噪声，还会让「用户手动清空选择」被自动填回来，与不强制覆盖相冲突。
   *
   * 失败静默降级：探活失败/为空只是「暂时没有可看的会话」，属于正常态，
   * 弹错会打断用户（何况后端 desktop_list_sessions 尚在并行开发中）。
   */
  useEffect(() => {
    if (!show) {
      // 面板关闭 → 复位，下次打开（false→true）才允许再探一次
      probedRef.current = false;
      return;
    }
    if (sessionKey !== null) return; // 已有会话（事件或用户选择填写），无需探活
    if (probedRef.current || probingRef.current) return;
    probingRef.current = true;
    probedRef.current = true;

    void (async () => {
      try {
        const list = await desktopListSessions();
        const first = list[0];
        // 竞态防护：探活期间用户可能已经手动选了会话，或事件已经填好了 → 绝不覆盖
        const st = useStore.getState();
        if (!first || st.desktopInspectorSession !== null || st.desktopInspectorSessionPinned) {
          return;
        }
        // pin=false：这是系统自动填的，用户后续手动切换仍然可以把控制权拿走
        st.setDesktopInspectorSession(first.sessionKey, false);
      } catch {
        /* 静默降级：保持空态，绝不弹错打断用户 */
      } finally {
        probingRef.current = false;
      }
    })();
  }, [show, sessionKey]);

  // 订阅 slice 的每一项，任一变化都会重建 api 触发组件重渲染
  const api = useMemo<DesktopPanelApi>(
    () => ({
      sessionKey,
      notify: pushToast,
      embedded: false,
      onClose: () => setShow(false),
      // 用户主动切换会话 → pin=true，锁住用户的选择不被后续事件覆盖
      onSelectSession: (key) => setSession(key, true),
    }),
    [sessionKey, pushToast, setShow, setSession],
  );

  if (!show) return null;
  return <DesktopInspector api={api} />;
}
