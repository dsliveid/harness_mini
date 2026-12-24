/**
 * 虚拟桌面工作台 store 逻辑自检（临时验证脚本，非产品代码）
 *
 * 手法：把 zustand / @tauri-apps/api 通过 esbuild alias 换成 mock，
 * 在 node 里真实执行 `src/desktop-panel/store.ts`，断言多 Tab 的核心语义。
 *
 * 覆盖的语义（对应计划验收清单 4/5/8/9/10 条 + 缺陷 A/B 的数据前提）：
 *   · joinSession 自动接管 vs pinned 不覆盖
 *   · leaveSession 关闭激活 tab 后的自动切换 + 解除 pin
 *   · replaceSessions 保留激活项 / 清理已消失缓存
 *   · cacheSnapshot 冻结与恢复、leaveSession 时清缓存防泄漏
 *   · initDesktopPanelWindow 的事件 → join/leave 串联
 */
import { strict as assert } from "node:assert";

const failures = [];
function check(name, fn) {
  try {
    fn();
    console.log(`  PASS  ${name}`);
  } catch (e) {
    failures.push(`${name}: ${e.message}`);
    console.log(`  FAIL  ${name} -> ${e.message}`);
  }
}

function item(key, title) {
  return { sessionKey: key, pid: 100, windowTitle: title ?? `${key}-win`, desktopName: "desk" };
}

function frame(n) {
  return {
    dataUrl: "",
    hasImage: false,
    width: 100,
    height: 100,
    capturedAt: 1000 + n,
  };
}

async function main() {
  const { useDesktopPanelStore, initDesktopPanelWindow } = await import(
    "../src/desktop-panel/store.ts"
  );
  const S = useDesktopPanelStore;
  const g = () => S.getState();

  console.log("\n[1] joinSession：首个会话自动接管");
  check("空态 join 后成为激活项", () => {
    S.getState().joinSession(item("a"));
    assert.deepEqual(g().tabSessions, ["a"]);
    assert.equal(g().activeSessionKey, "a");
    assert.equal(g().pinned, false, "事件自动接管必须是 pin=false");
  });

  console.log("\n[2] joinSession：第二个会话不抢画面（未 pin 时也只加 tab）");
  check("非 pin 状态下新会话进列表但 active 不变", () => {
    S.getState().joinSession(item("b"));
    assert.deepEqual(g().tabSessions, ["a", "b"]);
    // shouldTakeOver = !pinned || active===null → pinned=false 时应为 true
    // 注意：这是设计意图「未 pin 则由事件接管」，故 active 会切到 b
    assert.equal(g().activeSessionKey, "b", "未 pin 时事件可接管（Agent 刚启动的程序应被看见）");
  });

  console.log("\n[3] pinned 语义：用户手选后事件不得覆盖");
  check("setActive(pin=true) 后新会话只进列表", () => {
    S.getState().setActive("a", true);
    assert.equal(g().activeSessionKey, "a");
    assert.equal(g().pinned, true);
    S.getState().joinSession(item("c"));
    assert.deepEqual(g().tabSessions, ["a", "b", "c"]);
    assert.equal(g().activeSessionKey, "a", "已 pin 时新会话绝不能抢走画面");
    assert.equal(g().pinned, true, "pin 状态必须保持");
  });

  console.log("\n[4] leaveSession：关闭非激活 tab 不影响当前");
  check("移除 b（非激活）", () => {
    S.getState().leaveSession("b");
    assert.deepEqual(g().tabSessions, ["a", "c"]);
    assert.equal(g().activeSessionKey, "a");
    assert.equal(g().pinned, true, "非激活项被移除不该动 pin");
  });

  console.log("\n[5] leaveSession：关闭激活 tab 自动切换并解除 pin");
  check("移除 a（激活）后切到首个剩余项", () => {
    S.getState().leaveSession("a");
    assert.deepEqual(g().tabSessions, ["c"]);
    assert.equal(g().activeSessionKey, "c");
    assert.equal(g().pinned, false, "激活项被关必须解除 pin，否则再无法被事件接管");
  });

  console.log("\n[6] leaveSession：关闭最后一个 → 空态");
  check("移除 c 后为 null", () => {
    S.getState().leaveSession("c");
    assert.deepEqual(g().tabSessions, []);
    assert.equal(g().activeSessionKey, null);
    assert.equal(g().pinned, false);
  });

  console.log("\n[7] cacheSnapshot：冻结与恢复");
  check("写入/读取/清除冻结帧", () => {
    S.getState().cacheSnapshot("x", { frame: frame(1), snapshot: null, capturedAt: 1001 });
    const cached = g().snapshotCache["x"];
    assert.ok(cached, "应存在缓存");
    assert.equal(cached.capturedAt, 1001);
    assert.equal(cached.frame.width, 100);
    S.getState().cacheSnapshot("x", null);
    assert.equal(g().snapshotCache["x"], undefined, "传 null 应清除");
  });

  console.log("\n[8] leaveSession 必须清掉该会话的冻结帧（防缓存泄漏）");
  check("关闭 tab 同时删缓存", () => {
    S.getState().joinSession(item("d"));
    S.getState().cacheSnapshot("d", { frame: frame(2), snapshot: null, capturedAt: 1002 });
    assert.ok(g().snapshotCache["d"]);
    S.getState().leaveSession("d");
    assert.equal(g().snapshotCache["d"], undefined, "缓存必须随之删除，否则重开会话会拿到陈旧帧");
  });

  console.log("\n[9] replaceSessions：保留存在的激活项、清理消失项缓存");
  check("探活对齐后激活项保留", () => {
    S.getState().clearSessions();
    S.getState().joinSession(item("e"));
    S.getState().joinSession(item("f"));
    S.getState().setActive("f", true);
    S.getState().cacheSnapshot("e", { frame: frame(3), snapshot: null, capturedAt: 1003 });
    S.getState().cacheSnapshot("gone", { frame: frame(4), snapshot: null, capturedAt: 1004 });

    // 后端返回 e/f（f 仍在），外加一个新会话 g
    S.getState().replaceSessions([item("e"), item("f"), item("g")]);
    assert.deepEqual(g().tabSessions, ["e", "f", "g"]);
    assert.equal(g().activeSessionKey, "f", "仍存在的激活项必须保留");
    assert.equal(g().pinned, true, "激活项未变则 pin 保持");
    assert.ok(g().snapshotCache["e"], "仍存在的会话缓存保留");
    assert.equal(g().snapshotCache["gone"], undefined, "消失会话的缓存应被清理");
  });

  console.log("\n[10] replaceSessions：激活项消失时回退到首项并解除 pin");
  check("激活项不在新列表", () => {
    S.getState().replaceSessions([item("h"), item("i")]);
    assert.deepEqual(g().tabSessions, ["h", "i"]);
    assert.equal(g().activeSessionKey, "h", "回退到首个");
    assert.equal(g().pinned, false, "切换了目标就必须解除 pin");
  });

  console.log("\n[11] replaceSessions：去重防御");
  check("重复 key 只保留一个", () => {
    S.getState().replaceSessions([item("k"), item("k"), item("l")]);
    assert.deepEqual(g().tabSessions, ["k", "l"]);
  });

  console.log("\n[12] imageEnabled 持久化（唯一持久化的项）");
  check("setImageEnabled 写入 localStorage", () => {
    S.getState().setImageEnabled(true);
    assert.equal(g().imageEnabled, true);
    assert.equal(
      globalThis.localStorage.getItem("harness_desktop_panel_image_enabled_v1"),
      "1",
    );
    S.getState().setImageEnabled(false);
    assert.equal(
      globalThis.localStorage.getItem("harness_desktop_panel_image_enabled_v1"),
      "0",
    );
  });

  console.log("\n[13] activeSessionKey 绝不可持久化");
  check("localStorage 中不存在会话键", () => {
    const dump = (globalThis.localStorage.__dump?.() ?? []).join("|");
    assert.ok(!dump.includes("harness_desktop_inspector_v1"), "旧的会话持久化 key 不得再出现");
    assert.ok(!dump.includes("sessionKey"), "不得持久化任何会话键");
  });

  console.log("\n[14] toast 上限与驳回");
  check("超过 4 条时裁剪，dismiss 可移除", () => {
    S.getState().clearSessions();
    for (let i = 0; i < 6; i++) S.getState().notify(`t${i}`, "info");
    assert.equal(g().toasts.length, 4, "toast 最多 4 条");
    assert.equal(g().toasts[3].text, "t5", "保留最新的");
    const id = g().toasts[0].id;
    S.getState().dismissToast(id);
    assert.equal(g().toasts.length, 3);
  });

  console.log("\n[15] 事件 → join/leave 串联（后端全局广播路径）");
  const unbind = initDesktopPanelWindow();
  await new Promise((r) => setTimeout(r, 60));
  check("desktop:session_started 自动进 tab", () => {
    globalThis.__emit("desktop:session_started", {
      session_key: "evt-1",
      pid: 555,
      window_title: "Event 程序",
      desktop_name: "desk-e",
    });
    assert.ok(g().tabSessions.includes("evt-1"), "事件应把会话加入 tab");
    assert.equal(g().activeSessionKey, "evt-1", "无 pin 时事件接管画面");
    assert.equal(g().summaries["evt-1"].windowTitle, "Event 程序", "snake_case 应被归一化");
    assert.equal(g().summaries["evt-1"].pid, 555);
  });

  check("缺 session_key 的事件被忽略（不得切成空 key）", () => {
    const before = g().activeSessionKey;
    globalThis.__emit("desktop:session_started", { pid: 1 });
    assert.equal(g().activeSessionKey, before, "无效事件必须原样不动");
  });

  check("desktop:session_closed 自动移除 tab", () => {
    globalThis.__emit("desktop:session_closed", { session_key: "evt-1" });
    assert.ok(!g().tabSessions.includes("evt-1"), "关闭事件应移除 tab");
  });

  check("camelCase 载荷同样能识别", () => {
    globalThis.__emit("desktop:session_started", { sessionKey: "evt-2", pid: 556 });
    assert.ok(g().tabSessions.includes("evt-2"));
    globalThis.__emit("desktop:session_closed", { sessionKey: "evt-2" });
    assert.ok(!g().tabSessions.includes("evt-2"));
  });

  unbind();

  console.log("\n[16] 空态保护");
  check("clearSessions 清空一切", () => {
    S.getState().joinSession(item("z"));
    S.getState().cacheSnapshot("z", { frame: frame(9), snapshot: null, capturedAt: 1009 });
    S.getState().clearSessions();
    assert.deepEqual(g().tabSessions, []);
    assert.equal(g().activeSessionKey, null);
    assert.deepEqual(g().snapshotCache, {});
    assert.deepEqual(g().summaries, {});
  });

  console.log("\n" + "=".repeat(56));
  if (failures.length === 0) {
    console.log("全部断言通过 ✅");
    process.exit(0);
  } else {
    console.log(`${failures.length} 项失败 ❌`);
    failures.forEach((f) => console.log("  - " + f));
    process.exit(1);
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
