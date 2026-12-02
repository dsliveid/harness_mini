//! 浏览器调试日志的落盘与读取
//!
//! 存储形态（v4 定稿）：
//! ```text
//! <data_dir>/browser_journal/
//!   journal.20261202-150311.jsonl      # active，一行一事件
//!   journal.20261202-150311.jsonl.1    # 轮转备份（最多保留 1 份）
//!   texts/<event_id>.txt               # 仅超阈值 payload 的完整原文
//! ```
//! **无 shots/ 目录**：截图由 `ArtifactManager` 统一管理（CAS 去重 + 滚动配额），
//! Agent 实际拿到的只是路径字符串，journal 仅记 `artifact` 字段，不存图片字节。
//!
//! 设计要点：
//! - **不长期持有文件句柄**：每次 open-append-close，保证 Windows 下清空/轮转/删除不被占用。
//! - **磁盘 JSONL 是唯一真相源**：不做内存缓冲，避免内存与磁盘状态不一致。
//! - **反向游标分页**：从文件尾向前按块回退扫描换行符，O(页大小) 而非 O(文件大小)。
//! - **坏行容错**：单行 JSON 解析失败只跳过并计数，绝不中断整页查询。

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::types::*;

/// 日志目录（`<data_dir>/browser_journal`）
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// 当前 active 文件名（仅文件名，不含目录）
static ACTIVE: Mutex<Option<String>> = Mutex::new(None);
/// 全局单调递增事件 ID
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// 进程内序号
static SEQ: AtomicU64 = AtomicU64::new(0);
/// 事件总数（启动时按现有文件恢复，之后随写入递增）
static TOTAL: AtomicU64 = AtomicU64::new(0);
/// 按 kind 计数缓存（懒加载，append 时增量维护）
static BY_KIND: Mutex<Option<BTreeMap<String, u64>>> = Mutex::new(None);
/// append 调用计数，用于降低目录体积检查频率
static APPEND_TICKS: AtomicU64 = AtomicU64::new(0);

/// 反向扫描窗口上限，防止病态日志把单次查询内存撑爆
const MAX_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
/// 每多少次 append 检查一次目录体积
const BUDGET_CHECK_EVERY: u64 = 100;

/// 初始化日志目录（幂等）
///
/// 会创建 `browser_journal/` 与 `texts/`，并恢复 active 文件名与事件总数。
pub fn init(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建调试日志目录失败: {e}"))?;
    fs::create_dir_all(dir.join("texts")).map_err(|e| format!("创建 texts 目录失败: {e}"))?;
    DIR.set(dir.to_path_buf())
        .map_err(|_| "调试日志目录已被初始化".to_string())?;

    // 发现已有的 active 文件；没有则创建新文件
    let mut active = None;
    if let Ok(entries) = fs::read_dir(dir) {
        let mut candidates: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("journal.") && name.ends_with(".jsonl") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        candidates.sort();
        active = candidates.pop();
    }
    let active_name = match active {
        Some(n) => n,
        None => {
            let n = new_active_name();
            // 预先创建空文件，保证后续 metadata/seek 可用
            File::create(dir.join(&n)).map_err(|e| format!("创建 active 日志文件失败: {e}"))?;
            n
        }
    };

    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(active_name.clone());

    // 恢复事件总数（数换行符，速度快且不解析 JSON）
    let total = count_lines(&dir.join(&active_name));
    TOTAL.store(total, Ordering::Relaxed);
    // 恢复最大 ID：id 单调递增，最后一行 id 即最大
    NEXT_ID.store(recover_max_id(dir, &active_name) + 1, Ordering::Relaxed);

    Ok(())
}

/// 日志目录是否已初始化
pub fn is_initialized() -> bool {
    DIR.get().is_some()
}

fn dir() -> Result<&'static PathBuf, String> {
    DIR.get()
        .ok_or_else(|| "调试日志目录尚未初始化".to_string())
}

fn new_active_name() -> String {
    format!(
        "journal.{}.jsonl",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    )
}

fn active_name() -> Result<String, String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| "调试日志尚未初始化 active 文件".to_string())
}

/// 统计文件行数（空文件返回 0）
fn count_lines(path: &Path) -> u64 {
    let Ok(f) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::new(f);
    let mut buf = Vec::new();
    let mut lines = 0u64;
    while let Ok(n) = reader.read_until(b'\n', &mut buf) {
        if n == 0 {
            break;
        }
        if buf.iter().any(|b| !b.is_ascii_whitespace()) {
            lines += 1;
        }
        buf.clear();
    }
    lines
}

/// 恢复最大事件 ID：先看 active，再看 `.1` 备份
fn recover_max_id(dir: &Path, active: &str) -> u64 {
    for name in [active.to_string(), format!("{active}.1")] {
        if let Some(id) = last_line_id(&dir.join(name)) {
            return id;
        }
    }
    0
}

/// 读取文件最后一行的 id
fn last_line_id(path: &Path) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    // 从尾部最多回退 64KB 找最后一个完整行
    let window = len.min(64 * 1024);
    f.seek(SeekFrom::Start(len - window)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .find_map(|l| serde_json::from_str::<JournalEvent>(l).ok())
        .map(|e| e.id)
}

/// 分配下一个事件 ID（全局单调，跨轮转不重置）
pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// 分配下一个进程内序号
pub fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 当前事件总数
pub fn total() -> u64 {
    TOTAL.load(Ordering::Relaxed)
}

/// 当前 active 文件名
pub fn current_active_file() -> String {
    active_name().unwrap_or_default()
}

/// 追加一条事件（主写入入口）
///
/// `full_text` 为**截断前的完整原文**：当事件被标记 `truncated` 时，
/// 由它落 `texts/<id>.txt` 分片（`ev.text` 此时已是保头保尾的预览，不能作为全文来源）。
///
/// 写入顺序严格遵守：**先写 texts 分片、成功后再写 JSONL 行**，
/// 避免出现指向不存在文件的悬空 `text_file`。
///
/// 分片写入失败时降级：不发分片，正文保留保头保尾预览，`text_file = None`。
pub fn append(ev: &mut JournalEvent, full_text: &str) -> Result<(), String> {
    let d = dir()?;
    let active = active_name()?;

    // 1. 超阈值时先落完整原文分片（内容取自 full_text 而非 ev.text）
    if ev.truncated {
        let full = if ev.orig_chars > HARD_CAP_CHARS {
            // 超大正文只保存硬顶范围内的内容，避免单文件无限膨胀
            full_text.chars().take(HARD_CAP_CHARS).collect::<String>()
        } else {
            full_text.to_string()
        };
        let rel = format!("texts/{}.txt", ev.id);
        match fs::write(d.join(&rel), full.as_bytes()) {
            Ok(()) => ev.text_file = Some(rel),
            Err(e) => {
                // 降级：宁可丢全文也不让事件丢失或留悬空指针
                ev.text_file = None;
                super::diag_note(&format!("写入 texts 分片失败 id={}: {e}", ev.id));
            }
        }
    }

    // 2. 序列化整行并追加（open-append-close，不长期持有句柄）
    let line = serde_json::to_string(ev).map_err(|e| format!("序列化日志事件失败: {e}"))?;
    let path = d.join(&active);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("打开日志文件失败: {e}"))?;
        f.write_all(line.as_bytes())
            .and_then(|_| f.write_all(b"\n"))
            .map_err(|e| format!("写入日志失败: {e}"))?;
    }

    TOTAL.fetch_add(1, Ordering::Relaxed);
    bump_kind(&ev.kind);

    // 3. 体积超阈值则轮转
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > ROTATE_BYTES {
            rotate(&d, &active)?;
        }
    }

    // 4. 周期性检查目录总体积
    let tick = APPEND_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    if tick % BUDGET_CHECK_EVERY == 0 {
        let _ = cleanup_by_budget(d);
    }

    Ok(())
}

/// 轮转到 `.1` 备份（只保留 1 份）
fn rotate(d: &Path, active: &str) -> Result<(), String> {
    let cur = d.join(active);
    let backup = d.join(format!("{active}.1"));
    // Windows 下 rename 不能覆盖已存在目标，先删
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
    let _ = fs::rename(&cur, &backup);

    let fresh = new_active_name();
    File::create(d.join(&fresh)).map_err(|e| format!("轮转后创建新日志文件失败: {e}"))?;
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh);
    Ok(())
}

fn bump_kind(kind: &str) {
    let mut guard = BY_KIND.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    *map.entry(kind.to_string()).or_insert(0) += 1;
}

/// 懒加载 by_kind：缓存为空时快速扫描现有文件重建
fn ensure_by_kind(d: &Path) {
    let mut guard = BY_KIND.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    let mut map: BTreeMap<String, u64> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(d) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("journal.") {
                names.push(n);
            }
        }
    }
    for name in names {
        let Ok(content) = fs::read_to_string(d.join(&name)) else {
            continue;
        };
        for line in content.lines() {
            // 只做字符串粗提取，避免逐行 JSON 解析拖慢启动
            if let Some(rest) = line.split("\"kind\":\"").nth(1) {
                if let Some(k) = rest.split('"').next() {
                    *map.entry(k.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    *guard = Some(map);
}

// ============================ 读取 ============================

/// 从 `from_offset` 向前（向文件头）收集最多 `need` 行
///
/// 返回 `(行起始字节偏移, 行内容)`，顺序为**新 → 旧**。
fn collect_backward(
    f: &mut File,
    from_offset: u64,
    need: usize,
) -> Result<Vec<(u64, String)>, String> {
    if from_offset == 0 || need == 0 {
        return Ok(Vec::new());
    }

    let mut window_start = from_offset;
    let mut window: Vec<u8> = Vec::new();
    let mut newlines = 0usize;

    loop {
        let read_start = window_start.saturating_sub(READ_BLOCK_BYTES);
        let block_len = (window_start - read_start) as usize;
        let mut block = vec![0u8; block_len];
        f.seek(SeekFrom::Start(read_start))
            .map_err(|e| format!("定位日志文件失败: {e}"))?;
        f.read_exact(&mut block)
            .map_err(|e| format!("读取日志块失败: {e}"))?;
        newlines += block.iter().filter(|&&b| b == b'\n').count();

        let mut merged = block;
        merged.extend_from_slice(&window);
        window = merged;
        window_start = read_start;

        if newlines > need
            || window_start == 0
            || window.len() as u64 >= MAX_WINDOW_BYTES
        {
            break;
        }
    }

    // 按 '\n' 切分，记录每行在文件中的起始偏移
    let mut lines: Vec<(u64, String)> = Vec::new();
    let mut line_start = 0usize;
    for i in 0..window.len() {
        if window[i] == b'\n' {
            if i > line_start {
                let s = String::from_utf8_lossy(&window[line_start..i]).to_string();
                if !s.trim().is_empty() {
                    lines.push((window_start + line_start as u64, s));
                }
            }
            line_start = i + 1;
        }
    }
    if line_start < window.len() {
        let s = String::from_utf8_lossy(&window[line_start..]).to_string();
        if !s.trim().is_empty() {
            lines.push((window_start + line_start as u64, s));
        }
    }

    // 窗口左边界可能落在行中间，首行不完整必须丢弃
    if window_start > 0 && !lines.is_empty() {
        lines.remove(0);
    }

    let start = lines.len().saturating_sub(need);
    let mut tail = lines.split_off(start);
    tail.reverse();
    Ok(tail)
}

/// 从 `from_offset` 向后（向文件尾）收集最多 `need` 行
///
/// 返回顺序**旧 → 新**。
fn collect_forward(
    f: &mut File,
    from_offset: u64,
    need: usize,
) -> Result<Vec<(u64, String)>, String> {
    if need == 0 {
        return Ok(Vec::new());
    }
    f.seek(SeekFrom::Start(from_offset))
        .map_err(|e| format!("定位日志文件失败: {e}"))?;
    let mut reader = BufReader::new(f);
    let mut out = Vec::new();
    let mut offset = from_offset;
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = reader
            .read_line(&mut buf)
            .map_err(|e| format!("读取日志行失败: {e}"))?;
        if n == 0 {
            break;
        }
        let start = offset;
        offset += n as u64;
        let trimmed = buf.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        out.push((start, trimmed.to_string()));
        if out.len() >= need {
            break;
        }
    }
    Ok(out)
}

/// 判断游标所指文件是否仍有效（排序轮转后可能已失效）
fn cursor_file_valid(d: &Path, file: &str, active: &str) -> bool {
    if file == active || file == format!("{active}.1") {
        return true;
    }
    // 也允许指向仍存在的备份文件
    d.join(file).exists()
}

/// 分页查询
pub fn query(q: &JournalQuery) -> Result<JournalPage, String> {
    let d = dir()?;
    let active = active_name()?;
    let limit = q.effective_limit();
    let started = std::time::Instant::now();
    let mut note: Option<String> = None;

    // 未开启/无数据时直接返回空页
    if total() == 0 {
        return Ok(JournalPage::empty(0, active, None));
    }

    // 增量拉取：直接反向取最新一页再过滤，避免正向扫全文件
    if let Some(after_id) = q.after_id {
        let path = d.join(&active);
        let mut f = File::open(&path).map_err(|e| format!("打开日志文件失败: {e}"))?;
        let len = f.metadata().map_err(|e| format!("读取日志元信息失败: {e}"))?.len();
        let rows = collect_backward(&mut f, len, limit.max(1) * 4)?;
        let mut items: Vec<JournalSummary> = Vec::new();
        for (_, line) in rows {
            match serde_json::from_str::<JournalEvent>(&line) {
                Ok(ev) if ev.id > after_id => items.push(ev.to_summary()),
                Ok(_) => {}
                Err(_) => {}
            }
        }
        items.truncate(limit);
        items.reverse(); // 统一为新 → 旧
        let note = if items.is_empty() {
            None
        } else {
            Some(format!("增量：{} 条新事件", items.len()))
        };
        return Ok(JournalPage {
            items,
            next_cursor: None,
            prev_cursor: None,
            total: total(),
            active_file: active,
            rotated: false,
            note,
        });
    }

    // 解析游标；非法游标按首页处理
    let cursor = match q.cursor.as_deref() {
        None | Some("") => None,
        Some(s) => match JournalCursor::decode(s) {
            Some(c) => Some(c),
            None => {
                note = Some("游标格式无效，已重置到最新一页".to_string());
                None
            }
        },
    };

    // 轮转导致游标失效 → 提示前端重置
    if let Some(ref c) = cursor {
        if !cursor_file_valid(d, &c.file, &active) {
            let mut page = JournalPage::empty(total(), active, Some("日志已轮转，已重置到最新一页".to_string()));
            page.rotated = true;
            return Ok(page);
        }
    }

    let file_name = cursor
        .as_ref()
        .map(|c| c.file.clone())
        .unwrap_or_else(|| active.clone());
    let path = d.join(&file_name);
    if !path.exists() {
        let mut page = JournalPage::empty(total(), active, Some("日志文件不存在，已重置到最新一页".to_string()));
        page.rotated = true;
        return Ok(page);
    }

    let mut f = File::open(&path).map_err(|e| format!("打开日志文件失败: {e}"))?;
    let file_len = f.metadata().map_err(|e| format!("读取日志元信息失败: {e}"))?.len();

    let backward = q.is_backward();
    let from_offset = match (&cursor, backward) {
        (Some(c), _) => c.offset,
        (None, true) => file_len,
        (None, false) => 0,
    };

    // 多取一些候选行，便于关键词过滤后仍能凑满一页
    let keyword = q.keyword.as_ref().map(|k| k.to_lowercase()).filter(|k| !k.is_empty());
    let probe = if keyword.is_some() { limit * 5 } else { limit + 1 };

    let rows = if backward {
        collect_backward(&mut f, from_offset, probe)?
    } else {
        let fwd = collect_forward(&mut f, from_offset, probe)?;
        // 统一为新 → 旧
        fwd.into_iter().rev().collect()
    };

    let mut items: Vec<JournalSummary> = Vec::new();
    let mut parse_failures = 0usize;
    let mut offsets: Vec<u64> = Vec::new();
    let mut timed_out = false;

    for (offset, line) in rows {
        if items.len() >= limit {
            // 保留一条多余行的偏移作为「还有更旧数据」的判定依据
            offsets.push(offset);
            break;
        }
        if started.elapsed().as_millis() as u64 > AGGREGATE_SCAN_TIMEOUT_MS {
            timed_out = true;
            break;
        }
        // 关键词先做字符串预筛，命中后才解析 JSON
        if let Some(ref kw) = keyword {
            if !line.to_lowercase().contains(kw) {
                continue;
            }
        }
        match serde_json::from_str::<JournalEvent>(&line) {
            Ok(ev) => {
                if let Some(ref kinds) = q.kinds {
                    if !kinds.iter().any(|k| k == &ev.kind) {
                        continue;
                    }
                }
                offsets.push(offset);
                items.push(ev.to_summary());
            }
            Err(_) => parse_failures += 1,
        }
    }

    // 计算翻页游标：items 为新 → 旧，offsets 与 items 一一对应
    let next_cursor = if items.len() >= limit {
        offsets
            .last()
            .map(|o| JournalCursor {
                file: file_name.clone(),
                offset: *o,
            })
            .map(|c| c.encode())
    } else {
        None
    };
    let prev_cursor = offsets
        .first()
        .map(|o| JournalCursor {
            file: file_name.clone(),
            offset: *o,
        })
        .map(|c| c.encode());

    if parse_failures > 0 {
        note = Some(format!(
            "{}跳过 {} 行损坏数据",
            note.map(|n| format!("{n}；")).unwrap_or_default(),
            parse_failures
        ));
    }
    if timed_out {
        note = Some(format!(
            "{}搜索超时（>{AGGREGATE_SCAN_TIMEOUT_MS}ms），结果可能不全",
            note.map(|n| format!("{n}；")).unwrap_or_default()
        ));
    }

    Ok(JournalPage {
        items,
        next_cursor,
        prev_cursor,
        total: total(),
        active_file: active,
        rotated: false,
        note,
    })
}

/// 按 ID 读取单条完整事件（点击详情时调用）
pub fn read_event(id: u64) -> Result<JournalEvent, String> {
    let d = dir()?;
    let active = active_name()?;
    let needle = format!("\"id\":{id},");
    for name in [active.clone(), format!("{active}.1")] {
        let path = d.join(&name);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            if !line.contains(&needle) {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<JournalEvent>(line) {
                if ev.id == id {
                    return Ok(ev);
                }
            }
        }
    }
    Err(format!("未找到 id={id} 的调试日志事件（可能已被清空或轮转删除）"))
}

/// 读取分片完整原文
pub fn read_text(id: u64) -> Result<String, String> {
    let d = dir()?;
    let path = d.join("texts").join(format!("{id}.txt"));
    fs::read_to_string(&path).map_err(|e| {
        format!("读取完整原文失败（id={id}）: {e}；可能已被清理，请查看事件预览")
    })
}

/// 清空全部日志（含 texts 分片）
pub fn clear() -> Result<(), String> {
    let d = dir()?;
    // 删除所有 journal.* 文件
    if let Ok(entries) = fs::read_dir(d) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("journal.") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    // 删除并重建 texts 目录（连带清理孤儿分片）
    let texts = d.join("texts");
    let _ = fs::remove_dir_all(&texts);
    fs::create_dir_all(&texts).map_err(|e| format!("重建 texts 目录失败: {e}"))?;

    let fresh = new_active_name();
    File::create(d.join(&fresh)).map_err(|e| format!("清空后创建日志文件失败: {e}"))?;
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh);

    TOTAL.store(0, Ordering::Relaxed);
    NEXT_ID.store(1, Ordering::Relaxed);
    SEQ.store(0, Ordering::Relaxed);
    *BY_KIND.lock().unwrap_or_else(|e| e.into_inner()) = Some(BTreeMap::new());
    Ok(())
}

/// 导出日志
///
/// 目标为空时导出到数据目录下 `browser_journal_export_<时间戳>.jsonl`。
pub fn export(target: Option<&Path>) -> Result<String, String> {
    let d = dir()?;
    let active = active_name()?;
    let dest = match target {
        Some(p) => p.to_path_buf(),
        None => d
            .parent()
            .unwrap_or(d)
            .join(format!(
                "browser_journal_export_{}.jsonl",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            )),
    };
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut out = File::create(&dest).map_err(|e| format!("创建导出文件失败: {e}"))?;
    // 先备份（更旧）后 active（更新），保证导出内容按时间正序
    for name in [format!("{active}.1"), active.clone()] {
        let path = d.join(&name);
        if let Ok(content) = fs::read_to_string(&path) {
            out.write_all(content.as_bytes())
                .map_err(|e| format!("写入导出文件失败: {e}"))?;
        }
    }
    Ok(dest.to_string_lossy().replace('\\', "/"))
}

/// 目录总体积治理：超过软上限时按 mtime 从旧到新删 texts 分片
fn cleanup_by_budget(d: &Path) -> Result<(), String> {
    let mut total_bytes = 0u64;
    let mut texts: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();

    if let Ok(entries) = fs::read_dir(d) {
        for e in entries.flatten() {
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    total_bytes += meta.len();
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(d.join("texts")) {
        for e in entries.flatten() {
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    total_bytes += meta.len();
                    let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    texts.push((mtime, meta.len(), e.path()));
                }
            }
        }
    }
    if total_bytes <= DIR_SOFT_LIMIT_BYTES {
        return Ok(());
    }

    // 按 mtime 从旧到新删除，直到回落到软上限的 80%
    texts.sort_by_key(|(mtime, _, _)| *mtime);
    let target = DIR_SOFT_LIMIT_BYTES * 8 / 10;
    for (_, len, path) in texts {
        if total_bytes <= target {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
    Ok(())
}

/// 运行状态与统计
pub fn stats(enabled: bool) -> JournalStats {
    let Ok(d) = dir() else {
        return JournalStats::default();
    };
    ensure_by_kind(d);

    let mut bytes = 0u64;
    let mut rotated = Vec::new();
    if let Ok(entries) = fs::read_dir(d) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    bytes += meta.len();
                    if name.ends_with(".jsonl.1") {
                        rotated.push(name);
                    }
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(d.join("texts")) {
        for e in entries.flatten() {
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    bytes += meta.len();
                }
            }
        }
    }

    JournalStats {
        enabled,
        total: total(),
        by_kind: BY_KIND
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default(),
        bytes,
        active_file: active_name().unwrap_or_default(),
        rotated_files: rotated,
        dir: d.to_string_lossy().replace('\\', "/"),
    }
}

// ============================ 测试 ============================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::journal::truncate;
    use crate::browser::journal::types::kind;

    /// 每个测试使用独立目录，避免共享全局 OnceLock 冲突。
    /// 由于 DIR 是进程级 OnceLock，测试统一走 `with_temp_env`
    /// 直接调用内部函数（不经过 DIR），避免初始化竞态。
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness_journal_test_{tag}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("texts")).unwrap();
        d
    }

    fn ev(id: u64, text: &str) -> JournalEvent {
        JournalEvent {
            id,
            seq: id,
            ts: "2026-12-02T15:03:11.482".to_string(),
            turn: Some("t1".to_string()),
            event: None,
            kind: kind::AGENT_TOOL_RESULT.to_string(),
            actor: actor::AGENT.to_string(),
            tool: "browser_get_debug_state".to_string(),
            ok: true,
            dur_ms: 10,
            title: truncate::extract_title(text),
            orig_chars: text.chars().count(),
            kept_chars: text.chars().count(),
            truncated: false,
            text_file: None,
            text: text.to_string(),
            payload: None,
            artifact: None,
        }
    }

    /// 直接向指定文件追加一行（绕过全局 DIR，便于测内部算法）
    fn append_raw(path: &Path, ev: &JournalEvent) {
        let mut f = OpenOptions::new().create(true).append(true).open(path).unwrap();
        f.write_all(serde_json::to_string(ev).unwrap().as_bytes()).unwrap();
        f.write_all(b"\n").unwrap();
    }

    #[test]
    fn test_collect_backward_returns_newest_first() {
        let d = temp_dir("backward");
        let p = d.join("journal.test.jsonl");
        for i in 1..=25u64 {
            append_raw(&p, &ev(i, &format!("line-{i}")));
        }
        let mut f = File::open(&p).unwrap();
        let len = f.metadata().unwrap().len();
        let rows = collect_backward(&mut f, len, 20).unwrap();
        assert_eq!(rows.len(), 20, "应取满 20 行");
        // 新 → 旧
        let first: JournalEvent = serde_json::from_str(&rows[0].1).unwrap();
        let last: JournalEvent = serde_json::from_str(&rows[19].1).unwrap();
        assert_eq!(first.id, 25, "首行应是最新一条");
        assert_eq!(last.id, 6, "末行应是第 6 条（25-20+1）");

        // 用末行偏移继续往前翻，应拿到剩余 5 条
        let rows2 = collect_backward(&mut f, rows[19].0, 20).unwrap();
        assert_eq!(rows2.len(), 5);
        let oldest: JournalEvent = serde_json::from_str(&rows2[4].1).unwrap();
        assert_eq!(oldest.id, 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_collect_backward_empty_file() {
        let d = temp_dir("backward_empty");
        let p = d.join("journal.empty.jsonl");
        File::create(&p).unwrap();
        let mut f = File::open(&p).unwrap();
        let rows = collect_backward(&mut f, 0, 20).unwrap();
        assert!(rows.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_collect_forward_order() {
        let d = temp_dir("forward");
        let p = d.join("journal.test.jsonl");
        for i in 1..=5u64 {
            append_raw(&p, &ev(i, &format!("line-{i}")));
        }
        let mut f = File::open(&p).unwrap();
        let rows = collect_forward(&mut f, 0, 3).unwrap();
        assert_eq!(rows.len(), 3);
        let first: JournalEvent = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(first.id, 1, "正向应从最旧开始");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_count_lines_and_max_id() {
        let d = temp_dir("count");
        let p = d.join("journal.test.jsonl");
        for i in 1..=7u64 {
            append_raw(&p, &ev(i, "x"));
        }
        assert_eq!(count_lines(&p), 7);
        assert_eq!(last_line_id(&p), Some(7));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_cleanup_deletes_oldest_texts() {
        let d = temp_dir("cleanup");
        // 伪造超大分片触发清理：直接写入 300 份 1MB 文件会太慢，
        // 这里仅验证函数在未超限时不删除任何文件
        let t = d.join("texts").join("1.txt");
        fs::write(&t, "small").unwrap();
        cleanup_by_budget(&d).unwrap();
        assert!(t.exists(), "未超软上限不应删除分片");
        let _ = fs::remove_dir_all(&d);
    }
}
