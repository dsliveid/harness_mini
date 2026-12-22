/**
 * 关联项目：可视化列表 ↔ 文本直编 的双向转换、校验与注入预览。
 *
 * 设计约束（务必遵守，否则会对用户「静默欺骗」）：
 * 1. 用户可写的数据只有 `path` + `description`；`### 目录名`、对方项目自身约束、
 *    优先级声明全部由后端 `static_system.rs::project_section` 按路径实时派生，
 *    **不可在文本中编辑**，也不参与解析。
 * 2. 文本语法为「块」结构：每个块以 `path:` 行开头，其余行全部属于该块说明；
 *    独立的 `---` 行仅作视觉分隔被忽略（说明中若需单独一行 `-`，请写成 `----`）。
 *    逐行解析而非 split 分隔符，天然消除「说明里出现 --- 就歧义」的问题。
 * 3. 解析结果按 `samePath` 对齐 origLinks 复用原 id：命中复用（走 update），
 *    未命中标记 `new-`（走 add），原列表被删除的条目由外壳 apply() 的 set-diff 兜底删除。
 */
import { dirName, samePath, type ProjectLink } from "../types";

const PATH_LINE = /^path\s*[:：]\s*(.*)$/i;
const SEPARATOR_LINE = /^---\s*$/;
/** 说明里需要以 path: / --- 开头时，序列化会前置一个空格转义；解析时据此还原为普通正文 */
const ESCAPED_LINE = /^ (?:path\s*[:：]|---\s*$)/i;

export interface ParseIssue {
  /** 出问题的行号（1 开始，针对规范化换行后的文本） */
  line?: number;
  message: string;
}

export interface ParseResult {
  ok: boolean;
  links: ProjectLink[];
  issues: ParseIssue[];
}

/** 文本模式空状态的一键模板（保证用户无需记忆语法） */
export const LINKS_TEXT_TEMPLATE = `path: F:\\WorkSpace\\Other\\CommandCodeGo-manager
CommandCode 代理工具；供本项目跨目录引用其代码时遵循其目录约定。

---

path: D:\\Work\\Another
说明写在这里，支持 Markdown。
`;

/** links → 文本（必然无损：可视化模式产出的数据一定能被 parseLinks 还原） */
export function serializeLinks(links: { path: string; description: string }[]): string {
  return links
    .map((l) => {
      const desc = (l.description ?? "").trim();
      if (!desc) return `path: ${l.path}`;
      // 说明内若有会被误判为块边界的行，前面加一个空格转义，避免往返时静默多出条目
      const body = desc
        .split("\n")
        .map((line) => (PATH_LINE.test(line) || SEPARATOR_LINE.test(line) ? ` ${line}` : line))
        .join("\n");
      return `path: ${l.path}\n${body}`;
    })
    .join("\n\n---\n\n");
}

/** 解析结果与现有链接列表是否等价（id + path + description 三字段） */
export function linkListsEqual(a: ProjectLink[], b: ProjectLink[]): boolean {
  return (
    a.length === b.length &&
    a.every((l, i) => l.id === b[i].id && l.path === b[i].path && l.description === b[i].description)
  );
}

export interface LinkChangeSummary {
  added: number;
  updated: number;
  removed: number;
  total: number;
  /** 有任何增/改/删即为 true（用于驱动「应用」按钮可点与改动徽标） */
  changed: boolean;
}

/**
 * 文本变化监控：把「文本解析出的新列表」与「已落库列表」做集合对比，供 UI 实时展示改动。
 * 按 path（samePath 归一）配对，不用 id —— 文本里 id 是解析时重新匹配出来的，不可作为差异依据。
 */
export function linkChangeSummary(next: ProjectLink[], base: ProjectLink[]): LinkChangeSummary {
  let added = 0;
  let updated = 0;
  for (const n of next) {
    const b = base.find((o) => samePath(o.path, n.path));
    if (!b) added++;
    else if (b.description.trim() !== n.description.trim()) updated++;
  }
  const removed = base.filter((b) => !next.some((n) => samePath(n.path, b.path))).length;
  return { added, updated, removed, total: next.length, changed: added + updated + removed > 0 };
}

/**
 * 文本 → links，并补齐可视化模式已有的三道校验：
 * path 非空 / 不能是项目自身目录 / 同目录不可重复（大小写与分隔符归一后比较）。
 */
export function parseLinks(
  text: string,
  opts: { projectId: string; selfPath?: string | null; origLinks: ProjectLink[] },
): ParseResult {
  const issues: ParseIssue[] = [];
  const blocks: { line: number; path: string; body: string[] }[] = [];
  let cur: { line: number; path: string; body: string[] } | null = null;

  const lines = (text ?? "").replace(/\r\n?/g, "\n").split("\n");
  lines.forEach((raw, idx) => {
    const lineNo = idx + 1;
    if (SEPARATOR_LINE.test(raw)) return; // 视觉分隔，忽略
    const m = PATH_LINE.exec(raw);
    if (m) {
      if (cur) blocks.push(cur);
      cur = { line: lineNo, path: m[1].trim(), body: [] };
      return;
    }
    // 转义行：去掉一个前导空格还原为正文（说明里合法出现 path: / --- 的情形）
    if (ESCAPED_LINE.test(raw)) {
      if (cur) cur.body.push(raw.slice(1));
      else issues.push({ line: lineNo, message: `第 ${lineNo} 行不属于任何「path:」块` });
      return;
    }
    if (!cur) {
      if (raw.trim()) issues.push({ line: lineNo, message: `第 ${lineNo} 行不属于任何「path:」块` });
      return;
    }
    cur.body.push(raw);
  });
  if (cur) blocks.push(cur);

  const links: ProjectLink[] = [];
  blocks.forEach((b, i) => {
    const label = b.path ? `「${dirName(b.path)}」` : `第 ${b.line} 行的块`;
    if (!b.path) {
      issues.push({ line: b.line, message: `${label}缺少路径（格式：path: 目录绝对路径）` });
      return;
    }
    if (opts.selfPath && samePath(b.path, opts.selfPath)) {
      issues.push({ line: b.line, message: `${label}是本项目自身目录，不能关联自己` });
      return;
    }
    if (links.some((l) => samePath(l.path, b.path))) {
      issues.push({ line: b.line, message: `${label}路径与上方条目重复` });
      return;
    }
    const orig = opts.origLinks.find((o) => samePath(o.path, b.path));
    links.push({
      id: orig?.id ?? `new-${Date.now()}-${i}`,
      projectId: opts.projectId,
      path: b.path,
      description: b.body.join("\n").trim(),
      createdAt: orig?.createdAt ?? "",
    });
  });

  return { ok: issues.length === 0, links, issues };
}
