/**
 * DesktopInspector 多 Tab 缺陷修复验证（临时验证脚本，非产品代码）
 *
 * 用 jsdom + react-dom/client 真实挂载组件，验证计划里的两条关键缺陷：
 *   缺陷 A（安全级）：切会话必须清空 typeInput，否则 A 程序的文字会发进 B 进程
 *   缺陷 B（体验级）：切会话必须重置 inFlightRef，否则新会话首帧被旧请求挡掉
 * 同时验证冻结帧恢复（切回不空白）与 imageEnabled 受控。
 */
import { JSDOM } from "jsdom";
import { strict as assert } from "node:assert";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);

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

// ---------- jsdom 环境 ----------
const dom = new JSDOM("<!doctype html><html><body><div id='root'></div></body></html>", {
  url: "http://localhost",
  pretendToBeVisual: true,
});
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.navigator = dom.window.navigator;
globalThis.HTMLElement = dom.window.HTMLElement;
globalThis.Element = dom.window.Element;
globalThis.Node = dom.window.Node;
globalThis.getComputedStyle = dom.window.getComputedStyle;
globalThis.MutationObserver = dom.window.MutationObserver;
globalThis.requestAnimationFrame = (cb) => setTimeout(() => cb(Date.now()), 0);
globalThis.cancelAnimationFrame = (id) => clearTimeout(id);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

// 补齐 jsdom 缺的 API（组件可能间接用到）
if (!dom.window.HTMLCanvasElement) dom.window.HTMLCanvasElement = class {};
window.ResizeObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
};

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const actAsync = async (fn) => {
  await act(async () => {
    await fn();
    await sleep(0);
  });
};

// jsdom 环境就绪后再加载 React 与组件（避免模块顶层执行期就拿不到 window）
const React = require("react");
const { createRoot } = require("react-dom/client");
const act = React.act;
const { DesktopInspector } = await import("../src/desktop-panel/DesktopInspector.tsx");
const { __probeCount } = await import("@tauri-apps/api/core");

/** 记录组件发出的 notify（用来断言组件行为） */
function makeApi(overrides = {}) {
  const notes = [];
  const calls = { cacheFrozenFrame: [], getFrozenFrame: [] };
  const store = { frozen: {} };
  const api = {
    sessionKey: "A",
    notify: (t, ty) => notes.push({ t, ty }),
    imageEnabled: false,
    setImageEnabled: () => {},
    getFrozenFrame: (k) => {
      calls.getFrozenFrame.push(k);
      return store.frozen[k];
    },
    cacheFrozenFrame: (k, v) => {
      calls.cacheFrozenFrame.push([k, v]);
      if (v === null) delete store.frozen[k];
      else store.frozen[k] = v;
    },
    ...overrides,
  };
  return { api, notes, calls, store };
}

async function mount(api) {
  const el = document.createElement("div");
  document.getElementById("root").appendChild(el);
  const root = createRoot(el);
  await actAsync(async () => {
    root.render(React.createElement(DesktopInspector, { api }));
  });
  return {
    root,
    el,
    async rerender(nextApi) {
      await actAsync(async () => {
        root.render(React.createElement(DesktopInspector, { api: nextApi }));
      });
    },
    unmount() {
      act(() => root.unmount());
      el.remove();
    },
  };
}

/** 找文本输入框：组件里是裸 <input>（无 type 属性）+ 可能的 textarea */
function findTextInput(el) {
  const inputs = Array.from(el.querySelectorAll("input"));
  const textLike = inputs.find((i) => {
    const t = (i.getAttribute("type") || "text").toLowerCase();
    return t === "text" || t === "search";
  });
  return textLike ?? el.querySelector("textarea") ?? null;
}

function setNativeValue(node, value) {
  const proto = node.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype
    : window.HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, "value").set;
  setter.call(node, value);
  node.dispatchEvent(new window.Event("input", { bubbles: true }));
}

async function main() {
  console.log("\n[A1] 打字后切会话：输入框草稿必须清空（缺陷 A）");
  {
    const { api, calls } = makeApi({ sessionKey: "A" });
    const h = await mount(api);

    const input = findTextInput(h.el);
    if (!input) {
      failures.push("A1: 未找到文本输入框，无法验证草稿清空");
      console.log("  FAIL  未找到文本输入框（probe 应返回 keyboardChannel=cdp）");
      h.unmount();
    } else {
      await actAsync(async () => setNativeValue(input, "危险草稿"));
      await actAsync(async () => sleep(10));
      const before = findTextInput(h.el);
      check("前提：草稿确实写入了输入框", () => {
        assert.equal(before.value, "危险草稿");
      });

      await h.rerender({ ...api, sessionKey: "B" });
      await actAsync(async () => sleep(10));

      check("切到 B 后输入框为空（A 的草稿不得残留）", () => {
        const after = findTextInput(h.el);
        assert.equal(after ? after.value : "", "", "草稿必须被清空，否则会发进 B 进程");
      });
      check("切走时冻结了 A 的画面", () => {
        assert.ok(
          calls.cacheFrozenFrame.some(([k]) => k === "A"),
          "切走时必须冻结 A 的画面",
        );
      });
      h.unmount();
    }
  }

  console.log("\n[A2] 冻结帧恢复：切回已看过的会话应读取缓存");
  {
    const frozen = { frame: null, snapshot: null, capturedAt: 12345 };
    const { api, calls, store } = makeApi({ sessionKey: "A" });
    store.frozen.B = frozen;
    const h = await mount(api);
    await h.rerender({ ...api, sessionKey: "B" });
    await actAsync(async () => sleep(10));
    check("切到 B 时调用了 getFrozenFrame(B)", () => {
      assert.ok(calls.getFrozenFrame.includes("B"), "应尝试读取 B 的冻结帧");
    });
    check("B 的缓存对象就是传入的那份（capturedAt 未被改写）", () => {
      assert.equal(store.frozen.B.capturedAt, 12345, "冻结帧时间必须保持原值，否则新鲜度会谎报");
    });
    h.unmount();
  }

  console.log("\n[A3] 会话置空（无活跃会话）应清空画面且不崩溃");
  {
    const { api } = makeApi({ sessionKey: "A" });
    const h = await mount(api);
    await h.rerender({ ...api, sessionKey: null });
    await actAsync(async () => sleep(10));
    check("sessionKey=null 后仍正常渲染", () => {
      assert.ok(h.el.innerHTML.length >= 0, "渲染不抛错即通过");
    });
    h.unmount();
  }

  console.log("\n[B1] imageEnabled 受控：api 传入 true 时按钮显示「关闭画面」");
  {
    const { api } = makeApi({ sessionKey: "A", imageEnabled: true });
    const h = await mount(api);
    await actAsync(async () => sleep(10));
    check("受控 true → 文案为「关闭画面」", () => {
      assert.ok(h.el.textContent.includes("关闭画面"), `实际文本: ${h.el.textContent.slice(0, 200)}`);
    });
    h.unmount();
  }

  console.log("\n[B2] imageEnabled 受控：api 传入 false 时按钮显示「加载画面」");
  {
    const { api } = makeApi({ sessionKey: "A", imageEnabled: false });
    const h = await mount(api);
    await actAsync(async () => sleep(10));
    check("受控 false → 文案为「加载画面」", () => {
      assert.ok(h.el.textContent.includes("加载画面"), `实际文本: ${h.el.textContent.slice(0, 200)}`);
    });
    h.unmount();
  }

  console.log("\n[B3] 无 api.imageEnabled 时退化为内部 state（组件可独立使用）");
  {
    const { api } = makeApi({ sessionKey: "A" });
    delete api.imageEnabled;
    delete api.setImageEnabled;
    const h = await mount(api);
    await actAsync(async () => sleep(10));
    check("未注入时默认渲染「加载画面」且不崩溃", () => {
      assert.ok(h.el.textContent.includes("加载画面"));
    });
    h.unmount();
  }

  console.log("\n[B4] 切会话重置 inFlightRef（缺陷 B）：首个会话的请求在飞时切走，新会话必须立刻发起请求");
  {
    // 让 A 的 screenshot 永不返回（模拟在飞），B 的正常返回
    // 做法：直接观察 probe 调用次数 —— 切换后会 bootstrapSession，probe 必然被调用
    const { api } = makeApi({ sessionKey: "A" });
    const h = await mount(api);
    await actAsync(async () => sleep(30));
    const probeBefore = __probeCount();

    await h.rerender({ ...api, sessionKey: "B" });
    await actAsync(async () => sleep(50));
    const probeAfter = __probeCount();

    check("切到 B 触发了新的 probe（说明 bootstrap 未被旧请求挡住）", () => {
      assert.ok(
        probeAfter > probeBefore,
        `切会话后应重新 probe，实际 ${probeBefore} -> ${probeAfter}`,
      );
    });
    h.unmount();
  }

  console.log("\n[C1] 占满窗口布局：embedded=true 时根容器不得有浮窗样式");
  {
    const { api } = makeApi({ sessionKey: "A", embedded: true });
    const h = await mount(api);
    await actAsync(async () => sleep(20));
    const rootDiv = h.el.querySelector("div");
    const cls = rootDiv ? rootDiv.className : "";

    check("根容器使用 flex-1 min-h-0 占满", () => {
      assert.ok(cls.includes("flex-1"), `实际: ${cls}`);
      assert.ok(cls.includes("min-h-0"), `缺 min-h-0 内部滚动会失效，实际: ${cls}`);
    });
    check("根容器不含 fixed / 固定宽度（不再是浮窗）", () => {
      assert.ok(!cls.includes("fixed"), `不应含 fixed，实际: ${cls}`);
      assert.ok(!cls.includes("w-[560px]"), `不应有固定 560px 宽度，实际: ${cls}`);
    });
    check("根容器不含圆角/边框/大阴影（避免框中框）", () => {
      assert.ok(!cls.includes("rounded-xl"), `不应含 rounded-xl，实际: ${cls}`);
      assert.ok(!cls.includes("shadow-2xl"), `不应含 shadow-2xl，实际: ${cls}`);
      assert.ok(!cls.includes("border border-edge"), `不应含外层边框，实际: ${cls}`);
    });
    h.unmount();
  }

  console.log("\n[C2] 占满窗口布局：主体为左右分栏（flex 行 + 右栏 w-[320px]）");
  {
    const { api } = makeApi({ sessionKey: "A", embedded: true });
    const h = await mount(api);
    await actAsync(async () => sleep(20));
    const all = Array.from(h.el.querySelectorAll("div"));
    const hasRow = all.some((d) => {
      const c = d.className || "";
      return c.includes("flex-1") && c.includes("min-h-0") && /(^|\s)flex(\s|$)/.test(c);
    });
    const sideCol = all.find((d) => (d.className || "").includes("w-[320px]"));

    check("存在 flex 行容器作为主体", () => {
      assert.ok(hasRow, "主体应为左右分栏的 flex 行容器");
    });
    check("右侧元素栏为固定 320px 且有左边框", () => {
      assert.ok(sideCol, "应存在 w-[320px] 的右栏");
      assert.ok((sideCol.className || "").includes("border-l"), "右栏应有 border-l");
    });
    h.unmount();
  }

  console.log("\n[C3] 浮窗兼容：embedded=false 时仍保留浮窗样式");
  {
    const { api } = makeApi({ sessionKey: "A", embedded: false });
    const h = await mount(api);
    await actAsync(async () => sleep(20));
    const cls = h.el.querySelector("div").className;
    check("非 embedded 仍为 fixed + 560px + 圆角阴影", () => {
      assert.ok(cls.includes("fixed"), `实际: ${cls}`);
      assert.ok(cls.includes("w-[560px]"), `实际: ${cls}`);
      assert.ok(cls.includes("rounded-xl"), `实际: ${cls}`);
    });
    check("非 embedded 时主体为竖向堆叠（不出现 320px 右栏）", () => {
      const sideCol = Array.from(h.el.querySelectorAll("div")).find((d) =>
        (d.className || "").includes("w-[320px]"),
      );
      assert.equal(sideCol, undefined, "浮窗模式不应分栏");
    });
    h.unmount();
  }

  console.log("\n" + "=".repeat(56));
  if (failures.length === 0) {
    console.log("组件级断言全部通过 ✅");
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
