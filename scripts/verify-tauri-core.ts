/**
 * @tauri-apps/api/core 验证替身：让 desktop_* 命令返回可控数据
 *
 * 目的：组件的键盘输入区只在 `capability.keyboardChannel === "cdp"` 时渲染，
 * 而 capability 来自 `desktop_probe`。为了验证「切会话清空输入框草稿」（缺陷 A），
 * 必须让 probe 返回 cdp 能力。
 */

let probeCount = 0;

const PROBE_RESULT = {
  sessionKey: null, // 由调用方决定，下面按入参回填
  pid: 1234,
  title: "测试程序",
  desktopName: "hidden-desk-1",
  capability: {
    uiaAvailable: true,
    uiaNamesUsable: true,
    captureChannel: "printwindow",
    injectTarget: "child",
    injectTargetHwnd: 999,
    cursorPosGuarded: true,
    cdpAvailable: true,
    keyboardChannel: "cdp", // ← 关键：让文本输入区渲染
    frameworkHint: "electron",
    a11yForceEnabled: true,
    uiaElementsCount: 120,
  },
};

const SNAPSHOT_RESULT = {
  elements: [],
  count: 0,
  descendantCount: 120,
  namedCount: 100,
  rawElementCount: 0,
  includeTitleBar: false,
  maxElements: 80,
  a11yForceEnabled: true,
  uiaAvailable: true,
  uiaNamesUsable: true,
  warnings: [],
  snapshotTtlMs: 30000,
};

export async function invoke(cmd, args) {
  if (cmd === "desktop_probe") {
    probeCount += 1;
    return { ...PROBE_RESULT, sessionKey: args?.sessionKey ?? null };
  }
  if (cmd === "desktop_snapshot") {
    return { ...SNAPSHOT_RESULT, capturedAt: Date.now() };
  }
  if (cmd === "desktop_screenshot") {
    return {
      dataUrl: "",
      hasImage: false,
      width: 800,
      height: 600,
      capturedAt: Date.now(),
      snapshot: { ...SNAPSHOT_RESULT, capturedAt: Date.now() },
    };
  }
  if (cmd === "desktop_list_sessions") {
    return [
      { session_key: "A", pid: 1, window_title: "程序A", desktop_name: "d" },
      { session_key: "B", pid: 2, window_title: "程序B", desktop_name: "d" },
    ];
  }
  if (cmd === "desktop_type") return { ok: true };
  if (cmd === "desktop_close") return { ok: true };
  throw new Error(`mock invoke: 未实现的命令 ${cmd}`);
}

export function __probeCount() {
  return probeCount;
}
