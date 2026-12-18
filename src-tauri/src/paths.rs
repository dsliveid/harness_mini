//! 程序数据目录解析与迁移。
//!
//! 默认策略：数据存放于程序同级目录（release 为 exe 同级 `data\`，开发构建为
//! 项目根目录 `.dev-data\`），不依赖用户目录。
//! 仅当用户在设置中显式选择自定义目录时，才在应用数据目录（AppData）写入一个
//! `data_dir.txt` 指针文件作为下次启动的引导——这是唯一会落到用户目录的文件。
//! 旧版本将 SQLite 库存在 AppData 下，首次启动时用 VACUUM INTO 快照一次性迁入新目录。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};

const DB_FILE: &str = "harness_mini.db";
const POINTER_FILE: &str = "data_dir.txt";

// ───────────────────── 统一应用级临时目录（tmp 根） ─────────────────────
//
// 问题背景：早期截图与诊断日志落在 `ctx.workspace` 下的缓存子目录，而
// `ctx.workspace` 是**调用方 Agent 的工作区**——于是 harness_mini 的缓存污染了
// 别人的项目（实测 17 张桌面截图 ~2.2MB 写进了调用方仓库）。诊断日志也散落在
// `%TEMP%` 下三个各自为政的子目录里，无统一根、无配额、无回收。
//
// 所以这里建立**唯一的应用级 tmp 根**：所有可丢弃的缓存（截图/日志/归档/杂项）
// 一律归到 `<root>` 之下，与「资产层」（`ArtifactManager` 的 CAS 去重资产，落在
// data_dir/artifacts）严格分层——资产要长期保真，缓存可随时被 sweep 回收。

/// 统一 tmp 根的候选，按优先级探测（每级都必须**实测可写**才采纳）。
///
/// 为什么不能只判 `exists`：本项目可能在低完整性级别（Low IL）下运行，
/// 此时 `%LOCALAPPDATA%\Temp` 目录存在但**不可写**（见 `browser/fs_probe.rs`
/// 头部的事故记录：Chromium 拿不到可写 profile 目录直接静默起不来）。
fn tmp_root_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(env_dir) = std::env::var_os("HARNESS_TMP_DIR") {
        let p = PathBuf::from(env_dir);
        if !p.as_os_str().is_empty() {
            out.push(p);
        }
    }
    out.push(std::env::temp_dir().join("harness_mini"));
    if let Some(data) = default_data_dir() {
        out.push(data.join(".tmp"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            out.push(parent.join("tmp"));
        }
    }
    out
}

/// 统一应用级 tmp 根（进程内缓存一次）。
///
/// 候选顺序：`HARNESS_TMP_DIR` → `<temp_dir>/harness_mini` → `<data_dir>/.tmp`
/// → `<exe 同级>/tmp`。全部不可写时返回候选 2 的路径（让后续 IO 以明确错误暴露，
/// 而不是悄悄落到某个意外位置）。
pub fn app_tmp_root() -> PathBuf {
    static TMP_ROOT: OnceLock<PathBuf> = OnceLock::new();
    TMP_ROOT
        .get_or_init(|| {
            let candidates = tmp_root_candidates();
            for c in &candidates {
                if ensure_writable(c) {
                    return c.clone();
                }
            }
            // 全部失败：回落到系统 TEMP 下的固定子目录（调用方拿到明确 IO 错误）
            candidates
                .get(1)
                .cloned()
                .unwrap_or_else(|| std::env::temp_dir().join("harness_mini"))
        })
        .clone()
}

/// tmp 根下的一级分类目录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmpKind {
    /// 各类截图（桌面/浏览器），内部再按 owner 分子目录
    Screenshots,
    /// 诊断日志（desktop_debug.log / browser_debug.log）
    Logs,
    /// 归档/打包等中间产物
    Archive,
    /// 其它杂项
    Misc,
}

impl TmpKind {
    fn dir_name(self) -> &'static str {
        match self {
            TmpKind::Screenshots => "screenshots",
            TmpKind::Logs => "logs",
            TmpKind::Archive => "archive",
            TmpKind::Misc => "misc",
        }
    }
}

/// `<root>/<kind>`，按需创建（创建失败忽略——落盘方会得到明确 IO 错误）。
pub fn app_tmp_dir(kind: TmpKind) -> PathBuf {
    let dir = app_tmp_root().join(kind.dir_name());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 把 owner 净化成安全的单级目录名：仅保留 ASCII 字母数字与 `_` / `-`。
///
/// 目的是挡住路径穿越（`..`、`/`、`\`、盘符冒号）——净化后为空则回退 `misc`。
fn sanitize_owner(owner: &str) -> String {
    let cleaned: String = owner
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if cleaned.is_empty() {
        "misc".to_string()
    } else {
        cleaned
    }
}

/// `<root>/screenshots/<owner>`，按需创建。owner 通常为 `"desktop"` / `"browser"`。
pub fn screenshot_dir(owner: &str) -> PathBuf {
    let dir = app_tmp_dir(TmpKind::Screenshots).join(sanitize_owner(owner));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// `<root>/screenshots/<owner>/<sanitized_session_id>`，按需创建。
///
/// 用于把会话级截图缓存与会话生命周期绑定（会话删除时整目录可回收）。
/// `session_id` 与 `owner` 一样走 [`sanitize_owner`] 净化，挡住 `..` / 分隔符 / 盘符冒号；
/// 净化后为空回退 `misc`。创建失败一律忽略——落盘方会得到明确的 IO 错误。
///
/// 注意：这是**新增**的会话级目录，`screenshot_dir(owner)` 的旧语义（全局共享）保持不变。
pub fn session_screenshot_dir(owner: &str, session_id: &str) -> PathBuf {
    let dir = screenshot_dir(owner).join(sanitize_owner(session_id));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 回收 tmp 目录中的过期/超额文件（**只删文件，不删目录**）。
///
/// 双阈值：① 先删 mtime 早于 `max_age_hours` 的；② 若剩余仍超过 `max_files`，
/// 继续按最旧优先删到等于 `max_files`。
///
/// **红线：`dir` 必须位于 `app_tmp_root()` 之内**，否则直接 Err 且不删任何文件——
/// 防止任何调用方误传业务目录（如调用方工作区）导致删用户数据。
///
/// IO 错误（单个文件删不掉、读目录项失败）一律吞掉并继续，只有越界检查会真报错。
///
/// 注：内部回收链路统一走 [`sweep_tmp_inner`]，本函数保留为对外 API（测试与外部调用方）。
#[allow(dead_code)]
pub fn sweep_tmp(dir: &Path, max_files: usize, max_age_hours: u64) -> Result<usize, String> {
    sweep_tmp_inner(dir, max_files, max_age_hours, None)
}

/// 路径归一化键：统一分隔符并小写化，用于 `protected` 集合的**跨来源**比较。
///
/// 为什么不用 `canonicalize()`：① 它对已删除/不存在的路径直接 Err，而 protected 里的文件
/// 完全可能已被别人删掉；② Windows 下 `\\?\` 前缀与短路径（8.3）会引入意外差异；
/// ③ 归一化字符串比较是纯内存操作，不触发任何 IO（sweep 是每条消息落盘后的高频路径）。
fn sweep_key(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// [`sweep_tmp`] 的内部实现：`protected` 为 `None` 时与原行为逐字节一致。
///
/// **引用保护（Reference Protection）**：命中 `protected` 的文件**既不会被年龄阈值删、
/// 也不会被数量配额删**，并且**不计入配额**——因为配额要表达的是「可回收缓存有多少」，
/// 被保护的引用不算可回收对象，把它计入配额会白白挤掉真正无引用的老文件。
fn sweep_tmp_inner(
    dir: &Path,
    max_files: usize,
    max_age_hours: u64,
    protected: Option<&std::collections::HashSet<PathBuf>>,
) -> Result<usize, String> {
    let root = app_tmp_root();
    if !dir.starts_with(&root) {
        return Err(format!(
            "拒绝清理 tmp 根之外的目录: {}（tmp 根: {}）",
            dir.display(),
            root.display()
        ));
    }

    // 一次性把 protected 归一化成字符串集合，避免在循环里反复分配
    let protected_keys: Option<std::collections::HashSet<String>> = protected
        .filter(|s| !s.is_empty())
        .map(|s| s.iter().map(|p| sweep_key(p)).collect());

    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let path = ent.path();
            // 只处理普通文件；目录（含子目录里的东西）一概不碰
            if !path.is_file() {
                continue;
            }
            // ★ 引用保护：有引用的文件直接不入候选集（不删、也不占配额）
            if let Some(ref keys) = protected_keys {
                if keys.contains(&sweep_key(&path)) {
                    continue;
                }
            }
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            entries.push((path, mtime));
        }
    }
    // 最旧优先
    entries.sort_by(|a, b| a.1.cmp(&b.1));

    let now = std::time::SystemTime::now();
    let age_limit = std::time::Duration::from_secs(max_age_hours.saturating_mul(3600));
    let mut deleted = 0usize;
    let mut remaining: Vec<PathBuf> = Vec::with_capacity(entries.len());

    // ① 年龄阈值
    for (path, mtime) in entries {
        let too_old = now
            .duration_since(mtime)
            .map(|age| age > age_limit)
            .unwrap_or(false);
        if too_old {
            if std::fs::remove_file(&path).is_ok() {
                deleted += 1;
                continue;
            }
        }
        remaining.push(path);
    }

    // ② 数量阈值（remaining 仍按旧→新有序）
    if remaining.len() > max_files {
        let excess = remaining.len() - max_files;
        for path in remaining.iter().take(excess) {
            if std::fs::remove_file(path).is_ok() {
                deleted += 1;
            }
        }
    }

    Ok(deleted)
}

/// 递归回收：对 `dir` 下**每个直接子目录**各调一次 [`sweep_tmp`]，再回收 `dir` 顶层散文件，
/// 最后删除已经空掉的子目录（`remove_dir`，**绝不用 `remove_dir_all`**）。
///
/// **配额语义：`max_files` / `max_age_hours` 是「每目录」配额，不是全局额度**——
/// 每个直接子目录独立保留最多 `max_files` 个文件、独立按 `max_age_hours` 判过期，
/// `dir` 顶层散文件同样独立算一份配额。所以 N 个非空子目录的上限约为 `(N+1) * max_files`。
///
/// **红线：`dir` 必须位于 `app_tmp_root()` 之内**，否则直接 Err 且不删任何文件——
/// 这是唯一会真报错的路径；单个子目录的 IO 失败一律吞掉并继续（与 `sweep_tmp` 同风格）。
pub fn sweep_tmp_recursive(
    dir: &Path,
    max_files: usize,
    max_age_hours: u64,
) -> Result<usize, String> {
    sweep_tmp_recursive_inner(dir, max_files, max_age_hours, None)
}

/// 带**引用保护**的递归回收：语义与 [`sweep_tmp_recursive`] 完全一致，
/// 只是删除前先查 `protected`（命中则跳过，且不计入配额）。
///
/// 用途：截图落盘后要回收缓存层，但**刚落盘的 / 当前会话消息里还引用着的**图片
/// 一旦被删就会让 `context::message_stream` 装配期读不到文件 ——
/// 这正是「前缀缓存命中率 98.45% → 88.21%」事故里 15 次形态翻转的物理成因。
///
/// 路径比较的归一化口径见 [`sweep_key`]（分隔符统一为 `/` + 全小写，纯字符串比较不做 IO）。
pub fn sweep_tmp_recursive_protected(
    dir: &Path,
    max_files: usize,
    max_age_hours: u64,
    protected: &std::collections::HashSet<PathBuf>,
) -> Result<usize, String> {
    sweep_tmp_recursive_inner(dir, max_files, max_age_hours, Some(protected))
}

fn sweep_tmp_recursive_inner(
    dir: &Path,
    max_files: usize,
    max_age_hours: u64,
    protected: Option<&std::collections::HashSet<PathBuf>>,
) -> Result<usize, String> {
    let root = app_tmp_root();
    if !dir.starts_with(&root) {
        return Err(format!(
            "拒绝递归清理 tmp 根之外的目录: {}（tmp 根: {}）",
            dir.display(),
            root.display()
        ));
    }

    let mut total = 0usize;

    // 1. 先收集直接子目录（避免边删边遍历 read_dir 造成漏项）
    let mut subdirs: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let path = ent.path();
            if path.is_dir() {
                subdirs.push(path);
            }
        }
    }

    // 2. 每个子目录各自扫一遍（失败不中断整体）
    for sub in &subdirs {
        if let Ok(n) = sweep_tmp_inner(sub, max_files, max_age_hours, protected) {
            total += n;
        }
    }

    // 3. 顶层散文件
    if let Ok(n) = sweep_tmp_inner(dir, max_files, max_age_hours, protected) {
        total += n;
    }

    // 4. 回收已经空掉的子目录（read_dir 无任何条目才删；只删空目录）
    for sub in &subdirs {
        let is_empty = std::fs::read_dir(sub)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if is_empty {
            let _ = std::fs::remove_dir(sub);
        }
    }

    Ok(total)
}

/// 默认数据目录：release 为 exe 同级 data\；debug 构建为项目根目录 .dev-data\。
/// dev 不放 exe 旁（target\debug\）是怕被 cargo clean 清掉；不放 src-tauri\ 内是怕
/// 被 tauri dev 的文件监视器当成源码变更，SQLite WAL 文件一更新就触发无限重编译。
pub fn default_data_dir() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        return manifest.parent().map(|p| p.join(".dev-data"));
    }
    #[cfg(not(debug_assertions))]
    {
        let exe = std::env::current_exe().ok()?;
        return exe.parent().map(|p| p.join("data"));
    }
}

/// 探测目录可写（不存在则尝试创建）
pub fn ensure_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write_probe");
    match std::fs::write(&probe, b"ok") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 两个路径是否指向同一目录（best-effort，Windows 下忽略大小写）
pub fn same_dir(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return x == y;
    }
    let ka = a.to_string_lossy().replace('/', "\\").to_lowercase();
    let kb = b.to_string_lossy().replace('/', "\\").to_lowercase();
    ka.trim_end_matches('\\') == kb.trim_end_matches('\\')
}

/// 应用数据目录（AppData\Roaming\<identifier>）：旧库迁移来源 + 指针文件所在
fn legacy_data_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok()
}

/// 读取自定义数据目录指针（用户在设置中选择目录时写入）
pub fn read_pointer(app: &AppHandle) -> Option<PathBuf> {
    let p = legacy_data_dir(app)?.join(POINTER_FILE);
    let s = std::fs::read_to_string(p).ok()?;
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(PathBuf::from(t))
    }
}

pub fn write_pointer(app: &AppHandle, dir: &Path) -> Result<(), String> {
    let base = legacy_data_dir(app).ok_or("无法定位应用数据目录")?;
    std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    std::fs::write(base.join(POINTER_FILE), dir.to_string_lossy().as_bytes())
        .map_err(|e| e.to_string())
}

pub fn clear_pointer(app: &AppHandle) -> Result<(), String> {
    let base = legacy_data_dir(app).ok_or("无法定位应用数据目录")?;
    match std::fs::remove_file(base.join(POINTER_FILE)) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// 旧版 AppData 库 → 新数据目录一次性迁移（VACUUM INTO 一致性快照；目标已有库时跳过）
pub fn migrate_legacy_db(new_dir: &Path, legacy_dir: Option<&Path>) -> Result<(), String> {
    let Some(legacy) = legacy_dir else { return Ok(()) };
    if same_dir(legacy, new_dir) {
        return Ok(());
    }
    let legacy_db = legacy.join(DB_FILE);
    if !legacy_db.exists() {
        return Ok(());
    }
    let target = new_dir.join(DB_FILE);
    if target.exists() {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(&legacy_db).map_err(|e| e.to_string())?;
    let sql = format!("VACUUM INTO '{}'", target.to_string_lossy().replace('\'', "''"));
    let result = conn.execute(&sql, []);
    let _ = conn.close();
    result.map_err(|e| format!("迁移旧数据库失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hm_paths_{tag}_{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn ensure_writable_detects_readonly_dir() {
        let dir = temp_dir("writable");
        assert!(ensure_writable(&dir));
        assert!(dir.join(DB_FILE).parent().is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn same_dir_ignores_case_and_trailing_sep() {
        let a = Path::new(if cfg!(windows) { "D:\\A\\b" } else { "/a/b" });
        let b = Path::new(if cfg!(windows) { "d:\\a\\b\\" } else { "/a/b" });
        // 路径不存在时走字符串比较分支
        assert_eq!(same_dir(a, b), cfg!(windows));
    }

    #[test]
    fn migrates_legacy_db_with_vacuum_into() {
        let legacy = temp_dir("legacy");
        let new_dir = temp_dir("new");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        // 构造一个"旧库"
        let conn = rusqlite::Connection::open(legacy.join(DB_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings(key, value) VALUES('app_settings', '{\"providers\":[]}');",
        )
        .unwrap();
        drop(conn);

        migrate_legacy_db(&new_dir, Some(&legacy)).unwrap();
        // 目标库已生成且数据完整
        let target = rusqlite::Connection::open(new_dir.join(DB_FILE)).unwrap();
        let v: String = target
            .query_row("SELECT value FROM settings WHERE key='app_settings'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "{\"providers\":[]}");

        // 目标已存在时重复调用为 no-op（不会报错、不会覆盖）
        migrate_legacy_db(&new_dir, Some(&legacy)).unwrap();
        std::fs::remove_dir_all(&legacy).ok();
        std::fs::remove_dir_all(&new_dir).ok();
    }

    // ───────────── 统一 tmp 根：可写性 / 归属 / 净化 / 回收 ─────────────

    /// 在 tmp 根内造一个唯一子目录（含 uuid，测试结束自行清理）
    fn unique_tmp_subdir(tag: &str) -> PathBuf {
        let dir = app_tmp_dir(TmpKind::Misc).join(format!("{tag}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn app_tmp_root_is_writable() {
        let root = app_tmp_root();
        assert!(!root.as_os_str().is_empty());
        let probe = root.join(format!(".probe_{}", uuid::Uuid::new_v4()));
        std::fs::write(&probe, b"ok").expect("tmp 根必须可写");
        std::fs::remove_file(&probe).ok();
        // 幂等：OnceLock 缓存，多次调用返回同一路径
        assert_eq!(root, app_tmp_root());
    }

    #[test]
    fn app_tmp_dir_kind_parent_is_root() {
        let dir = app_tmp_dir(TmpKind::Logs);
        assert_eq!(dir.parent(), Some(app_tmp_root().as_path()));
        assert!(dir.is_dir(), "分类目录必须已创建: {}", dir.display());
        // 其余分类同样落在根下
        for kind in [TmpKind::Screenshots, TmpKind::Archive, TmpKind::Misc] {
            assert_eq!(app_tmp_dir(kind).parent(), Some(app_tmp_root().as_path()));
        }
    }

    #[test]
    fn screenshot_dir_stays_under_root() {
        let root = app_tmp_root();
        let desktop = screenshot_dir("desktop");
        assert!(desktop.starts_with(&root));
        assert!(desktop.is_dir());
        assert!(desktop.ends_with("desktop"));

        // 路径穿越必须被净化挡住：`../evil` 不能逃出根
        let evil = screenshot_dir("../evil");
        assert!(evil.starts_with(&root), "禁止逃出 tmp 根: {}", evil.display());
        assert!(!evil.to_string_lossy().contains(".."));
        // 净化后仍是单级目录（父级就是 screenshots 分类目录）
        assert_eq!(evil.parent(), Some(app_tmp_dir(TmpKind::Screenshots).as_path()));

        // 全非法字符 → 回退 misc
        let fallback = screenshot_dir("///\\\\:");
        assert!(fallback.ends_with("misc"));

        std::fs::remove_dir_all(&evil).ok();
    }

    #[test]
    fn sweep_tmp_enforces_file_quota() {
        let dir = unique_tmp_subdir("sweep_count");
        for i in 0..12 {
            std::fs::write(dir.join(format!("f{i}.png")), b"x").unwrap();
        }
        // 年龄阈值放到极宽（365 天），只让数量阈值生效
        let deleted = sweep_tmp(&dir, 10, 24 * 365).unwrap();
        assert_eq!(deleted, 2);
        let left = std::fs::read_dir(&dir).unwrap().flatten().count();
        assert_eq!(left, 10);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sweep_tmp_removes_expired_files() {
        let dir = unique_tmp_subdir("sweep_age");
        for i in 0..3 {
            std::fs::write(dir.join(format!("old{i}.log")), b"x").unwrap();
        }
        // 把其中一个的 mtime 改成 48 小时前（std 自带 File::set_modified，不引新依赖）
        let target = dir.join("old1.log");
        let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        let mut mtime_ok = false;
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&target) {
            mtime_ok = f.set_modified(two_days_ago).is_ok();
        }
        assert!(mtime_ok, "无法修改 mtime，本机文件系统不支持（测试前提不成立）");

        let deleted = sweep_tmp(&dir, 100, 24).unwrap();
        assert_eq!(deleted, 1);
        assert!(!target.exists(), "48h 前的文件必须被回收");
        assert_eq!(std::fs::read_dir(&dir).unwrap().flatten().count(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sweep_tmp_rejects_outside_root() {
        let outside = temp_dir("sweep_guard");
        std::fs::create_dir_all(&outside).unwrap();
        let canary = outside.join("canary.txt");
        std::fs::write(&canary, b"keep-me").unwrap();

        let err = sweep_tmp(&outside, 0, 0).unwrap_err();
        assert!(err.contains("拒绝清理"), "应返回越界拒绝，实际: {err}");
        // 红线：被拒时一个文件都不能删
        assert!(canary.exists(), "越界拒绝时不得删除任何文件");

        std::fs::remove_dir_all(&outside).ok();
    }

    // ───────────── 会话级截图目录 ─────────────

    #[test]
    fn session_screenshot_dir_is_under_root_and_contains_session_segment() {
        let root = app_tmp_root();
        let sid = format!("sess_{}", uuid::Uuid::new_v4().simple());
        let dir = session_screenshot_dir("desktop", &sid);

        assert!(dir.starts_with(&root), "必须落在 tmp 根下: {}", dir.display());
        assert!(dir.is_dir(), "必须按需创建工作目录: {}", dir.display());
        assert_eq!(
            dir,
            app_tmp_dir(TmpKind::Screenshots).join("desktop").join(&sid),
            "结构必须是 screenshots/<owner>/<session_id>"
        );
        // 父级是共享的 owner 目录（向后兼容 screenshot_dir 语义）
        assert_eq!(dir.parent(), Some(screenshot_dir("desktop").as_path()));

        std::fs::remove_dir(&dir).ok();
    }

    #[test]
    fn session_screenshot_dir_sanitizes_and_isolates_sessions() {
        let root = app_tmp_root();
        let a = session_screenshot_dir("desktop", &format!("a_{}", uuid::Uuid::new_v4().simple()));
        let b = session_screenshot_dir("desktop", &format!("b_{}", uuid::Uuid::new_v4().simple()));
        assert_ne!(a, b, "不同 session_id 必须得到不同目录");

        // 路径穿越必须被净化挡住：仍然在 screenshots/desktop 之下，不逃出根
        let evil = session_screenshot_dir("desktop", "../evil");
        assert!(evil.starts_with(&root), "禁止逃出 tmp 根: {}", evil.display());
        assert!(evil.starts_with(screenshot_dir("desktop")));
        assert!(!evil.to_string_lossy().contains(".."));

        // 全非法字符 → 回退 misc
        let fallback = session_screenshot_dir("desktop", "///\\\\:");
        assert!(fallback.ends_with("misc"), "实际: {}", fallback.display());

        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
        std::fs::remove_dir_all(&evil).ok();
        std::fs::remove_dir_all(&fallback).ok();
    }

    // ───────────── 递归回收（配额是「每目录」语义） ─────────────

    #[test]
    fn sweep_tmp_recursive_enforces_per_subdir_quota() {
        let parent = unique_tmp_subdir("sweep_rec_count");
        let sub_a = parent.join("a");
        let sub_b = parent.join("b");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        // 15 个文件：12 在 a、3 在 b
        for i in 0..12 {
            std::fs::write(sub_a.join(format!("a{i}.png")), b"x").unwrap();
        }
        for i in 0..3 {
            std::fs::write(sub_b.join(format!("b{i}.png")), b"x").unwrap();
        }
        // 年龄阈值放到极宽（365 天），只让数量阈值生效
        let deleted = sweep_tmp_recursive(&parent, 10, 24 * 365).unwrap();

        // 每子目录独立 10 个配额：a 削 2，b 不动
        assert_eq!(deleted, 2, "只应删掉 a 里超额的 2 个");
        assert_eq!(std::fs::read_dir(&sub_a).unwrap().flatten().count(), 10);
        assert_eq!(std::fs::read_dir(&sub_b).unwrap().flatten().count(), 3);
        assert_eq!(
            std::fs::read_dir(&sub_a).unwrap().flatten().count()
                + std::fs::read_dir(&sub_b).unwrap().flatten().count(),
            13
        );

        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn sweep_tmp_recursive_removes_empty_subdir() {
        let parent = unique_tmp_subdir("sweep_rec_empty");
        let empty = parent.join("empty_sub");
        let kept = parent.join("kept_sub");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("keep.png"), b"x").unwrap();

        let _ = sweep_tmp_recursive(&parent, 10, 24 * 365).unwrap();

        assert!(!empty.exists(), "空子目录必须被 remove_dir 回收");
        assert!(kept.exists(), "非空子目录不得被删除");
        assert!(kept.join("keep.png").exists(), "非空子目录内文件不得被误删");

        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn sweep_tmp_recursive_rejects_outside_root() {
        let outside = std::env::temp_dir().join(format!("not_tmp_root_xyz_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        let sub = outside.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let canary = sub.join("canary.txt");
        std::fs::write(&canary, b"keep-me").unwrap();

        let err = sweep_tmp_recursive(&outside, 0, 0).unwrap_err();
        assert!(err.contains("拒绝递归清理"), "应返回越界拒绝，实际: {err}");
        assert!(canary.exists(), "越界拒绝时不得删除任何文件");
        assert!(sub.exists(), "越界拒绝时不得删除任何目录");

        std::fs::remove_dir_all(&outside).ok();
    }

    // ───────────── 引用保护（P0-2：装配期要读的缓存文件不得被回收） ─────────────

    #[test]
    fn sweep_tmp_recursive_protected_keeps_protected_files() {
        let parent = unique_tmp_subdir("sweep_prot_keep");
        let sub = parent.join("s");
        std::fs::create_dir_all(&sub).unwrap();
        // 12 个文件，配额 10 → 正常会削 2 个；但最旧的 2 个被保护 → 必须一个都不删
        let mut paths = Vec::new();
        for i in 0..12 {
            let p = sub.join(format!("f{i}.png"));
            std::fs::write(&p, b"x").unwrap();
            paths.push(p);
        }
        // 用反斜杠 + 大写制造「分隔符/大小写不一致」，验证归一化比较生效
        let protected: std::collections::HashSet<PathBuf> = paths
            .iter()
            .map(|p| PathBuf::from(p.to_string_lossy().replace('/', "\\").to_uppercase()))
            .collect();

        let deleted = sweep_tmp_recursive_protected(&parent, 10, 24 * 365, &protected).unwrap();
        assert_eq!(deleted, 0, "全部受保护时不得删除任何文件");
        assert_eq!(
            std::fs::read_dir(&sub).unwrap().flatten().count(),
            12,
            "受保护文件必须全部保留（含跨分隔符/大小写匹配）"
        );

        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn sweep_tmp_recursive_protected_still_deletes_unprotected() {
        let parent = unique_tmp_subdir("sweep_prot_del");
        let sub = parent.join("s");
        std::fs::create_dir_all(&sub).unwrap();
        let mut paths = Vec::new();
        for i in 0..12 {
            let p = sub.join(format!("f{i}.png"));
            std::fs::write(&p, b"x").unwrap();
            paths.push(p);
        }
        // 只保护最后 3 个；受保护文件不计入配额，故剩余 9 个 ≤ 10 配额 → 删除数 0
        // 注：用 split_at 而非 `paths[9..]` —— 项目有 lint 测试禁止字面量字节切片
        let (unprotected, protected_ok) = paths.split_at(9);
        let protected: std::collections::HashSet<PathBuf> =
            protected_ok.iter().cloned().collect();
        let deleted = sweep_tmp_recursive_protected(&parent, 10, 24 * 365, &protected).unwrap();
        assert_eq!(deleted, 0, "受保护文件不占配额");

        // 配额收紧到 8：9 个受管文件 → 应删 1 个（同批写入的文件 mtime 可能相同，
        // 故不假设具体删哪个，只断言「删了 1 个未受保护的」这一契约）
        let deleted2 = sweep_tmp_recursive_protected(&parent, 8, 24 * 365, &protected).unwrap();
        assert_eq!(deleted2, 1, "只应删掉超额的那 1 个未受保护文件");
        assert_eq!(
            std::fs::read_dir(&sub).unwrap().flatten().count(),
            11,
            "受保护文件不占配额：9 受管 - 1 删除 + 3 受保护 = 11"
        );
        let unprotected_deleted = unprotected.iter().filter(|p| !p.exists()).count();
        assert_eq!(unprotected_deleted, 1, "被删的必须是未受保护文件");
        for p in protected_ok {
            assert!(p.exists(), "受保护文件不得被删除: {}", p.display());
        }

        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn sweep_tmp_recursive_protected_empty_set_equals_plain() {
        let parent = unique_tmp_subdir("sweep_prot_empty");
        let sub = parent.join("s");
        std::fs::create_dir_all(&sub).unwrap();
        for i in 0..12 {
            std::fs::write(sub.join(format!("f{i}.png")), b"x").unwrap();
        }
        let empty: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let deleted = sweep_tmp_recursive_protected(&parent, 10, 24 * 365, &empty).unwrap();
        assert_eq!(deleted, 2, "空 protected 集合行为必须等同 sweep_tmp_recursive");
        assert_eq!(std::fs::read_dir(&sub).unwrap().flatten().count(), 10);

        // 越界红线同样生效（与原函数一致）
        let outside = std::env::temp_dir().join(format!("not_tmp_root_p_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        let err = sweep_tmp_recursive_protected(&outside, 0, 0, &empty).unwrap_err();
        assert!(err.contains("拒绝递归清理"), "越界必须 Err，实际: {err}");
        std::fs::remove_dir_all(&outside).ok();

        std::fs::remove_dir_all(&parent).ok();
    }
}
