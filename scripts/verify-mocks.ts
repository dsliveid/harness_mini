/**
 * 验证用 mock：极简 zustand + @tauri-apps/api 替身（仅供 scripts/verify-*.mjs 使用）
 */
import { createRequire } from "node:module";

// ---------- 极简 localStorage ----------
const storage = new Map<string, string>();
const localStorageMock = {
  getItem: (k: string) => (storage.has(k) ? storage.get(k)! : null),
  setItem: (k: string, v: string) => void storage.set(k, String(v)),
  removeItem: (k: string) => void storage.delete(k),
  clear: () => storage.clear(),
  __dump: () => Array.from(storage.keys()),
};
(globalThis as any).localStorage = localStorageMock;

// ---------- Tauri event mock ----------
type Handler = (e: { payload: unknown }) => void;
const listeners = new Map<string, Handler[]>();

export function listen(event: string, cb: Handler): Promise<() => void> {
  const arr = listeners.get(event) ?? [];
  arr.push(cb);
  listeners.set(event, arr);
  return Promise.resolve(() => {
    const cur = listeners.get(event) ?? [];
    const i = cur.indexOf(cb);
    if (i >= 0) cur.splice(i, 1);
  });
}

export function emit() {
  return Promise.resolve();
}

// 供测试脚本手动触发事件
(globalThis as any).__emit = (event: string, payload: unknown) => {
  for (const cb of listeners.get(event) ?? []) cb({ payload });
};

// ---------- 极简 zustand create ----------
export function create(init: any) {
  let state: any;
  const subs = new Set<(s: any) => void>();
  const set = (partial: any) => {
    const next = typeof partial === "function" ? partial(state) : partial;
    state = { ...state, ...next };
    subs.forEach((fn) => fn(state));
  };
  const get = () => state;
  state = init(set, get, {});
  const useStore: any = (selector?: (s: any) => any) => {
    const sel = selector ?? ((s: any) => s);
    // 无 React 渲染循环，返回当前选中值即可（测试只读）
    return sel(state);
  };
  useStore.getState = get;
  useStore.setState = (partial: any) => set(partial);
  useStore.subscribe = (fn: (s: any) => void) => {
    subs.add(fn);
    return () => subs.delete(fn);
  };
  return useStore;
}
