import { convertFileSrc } from "@tauri-apps/api/core";
import type { Attachment } from "../types";

const IMAGE_EXTS = ["png", "jpg", "jpeg", "webp", "gif", "bmp", "svg", "ico"];

/** 从路径取小写扩展名（无扩展名返回 ""） */
function extOf(path: string): string {
  const clean = path.split("?")[0].split("#")[0];
  const idx = clean.lastIndexOf(".");
  if (idx < 0 || idx === clean.length - 1) return "";
  return clean.slice(idx + 1).toLowerCase();
}

/**
 * 附件归一化：把后端可能出现的任意拼写（camelCase / snake_case）统一收敛为 Attachment 契约对象。
 * - 兼容 `isImage` / `is_image`、`mimeType` / `mime_type` 任一拼写；
 * - `isImage` 缺失时按扩展名或 mime 前缀 `image/` 兜底推断；
 * - 返回对象严格只含 camelCase 键，不残留 snake_case。
 */
export function normalizeAttachment<T extends Record<string, any>>(raw: T): Attachment {
  const src = (raw ?? {}) as Record<string, any>;
  // 兼容读取：这是全项目唯一允许出现 snake_case 的地方
  const rawMime = src.mimeType ?? src.mime_type;
  const mimeType = typeof rawMime === "string" ? rawMime : "";
  const rawIsImage = src.isImage ?? src.is_image;

  const path = typeof src.path === "string" ? src.path : "";
  const size = typeof src.size === "number" && Number.isFinite(src.size) ? src.size : 0;

  let isImage: boolean;
  if (typeof rawIsImage === "boolean") {
    isImage = rawIsImage;
  } else {
    isImage = mimeType.toLowerCase().startsWith("image/") || IMAGE_EXTS.includes(extOf(path));
  }

  return {
    id: typeof src.id === "string" ? src.id : "",
    name: typeof src.name === "string" ? src.name : "",
    mimeType,
    size,
    path,
    isImage,
  };
}

/** 批量归一化；null / undefined / 非数组一律返回空数组 */
export function normalizeAttachments(list?: any[] | null): Attachment[] {
  if (!Array.isArray(list) || list.length === 0) return [];
  return list.map((item) => normalizeAttachment(item ?? {}));
}

export function toAssetUrl(path: string): string {
  if (!path) return "";
  let trimmed = path.trim();
  if (
    trimmed.startsWith("http://") ||
    trimmed.startsWith("https://") ||
    trimmed.startsWith("data:") ||
    trimmed.startsWith("asset:")
  ) {
    return trimmed;
  }
  // 剥离 file:/// 或 file:// 前缀
  if (trimmed.startsWith("file:///")) {
    trimmed = trimmed.slice(8);
  } else if (trimmed.startsWith("file://")) {
    trimmed = trimmed.slice(7);
  }
  // URL 百分号解码（如将 %20 解码为空格）
  try {
    trimmed = decodeURIComponent(trimmed);
  } catch {}
  // Windows 反斜杠规范化为正斜杠，避免 URL 路径解析错误
  trimmed = trimmed.replace(/\\/g, "/");
  return convertFileSrc(trimmed);
}

export function isVisionModel(modelName?: string | null): boolean {
  if (!modelName) return false;
  return /vl|vision|4v|omni|gpt-4o|claude-3|gemini|glm-4v|qwen-vl|qwen2.5-vl/i.test(modelName);
}

export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
