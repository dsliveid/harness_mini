//! desktop 域诊断日志（隐藏桌面隔离 / 抓图 / 注入链路的现场取证人）
//!
//! 为什么需要它：desktop 链路横跨「建桌面 → 起进程 → 抓图 → 注入」多级 Win32 调用，
//! 失败时几乎全部表现为「静默无效」（PostMessage 打错窗口返回 True、PrintWindow 返回 True
//! 但画面纯白）。因此必须有一条不依赖 tracing 框架、任何环境下都能落盘的日志，
//! 把每次关键调用的**真实统计值**（句柄、窗口数、nonBlack 比例、distinctColors）写下来。
//!
//! 落盘位置：与 browser 域同源的数据目录下 `desktop_debug.log`（2MB 轮转）。
//! 未显式绑定目录时降级到**统一应用级 tmp 根的 logs 分类**（`paths::app_tmp_dir(Logs)`，
//! 根解析见 `paths::app_tmp_root`），保证低完整性级别下也能落盘。
//!
//! 风格刻意与 `src-tauri/src/browser/diag.rs` 保持一致（同一套 stage + 时间戳格式），
//! 让排障时两个日志文件可以用同一套 grep 习惯。

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static LOG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<PathBuf>> {
    LOG_PATH.get_or_init(|| Mutex::new(None))
}

/// 绑定日志文件所在目录（通常在启动早期调用一次）
pub fn set_log_dir(dir: &std::path::Path) {
    let mut guard = match slot().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let target = dir.join("desktop_debug.log");
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    *guard = Some(target);
}

/// 解析最终落盘路径：显式绑定优先，否则降级到 TEMP 子目录。
fn resolve_path() -> Option<PathBuf> {
    {
        let guard = match slot().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(p) = guard.as_ref() {
            return Some(p.clone());
        }
    }
    // 降级：统一应用级 tmp 根的 logs 分类（不依赖 browser 域的 fs_probe，避免跨域耦合）
    let dir = crate::paths::app_tmp_dir(crate::paths::TmpKind::Logs);
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    Some(dir.join("desktop_debug.log"))
}

/// 记录一条诊断日志。
///
/// 设计取舍：这里**吞掉所有 IO 错误**（返回值 () ）。日志是诊断辅助，
/// 绝不能因为磁盘满/权限不足反过来把业务链路搞崩（与 browser::diag 同策略）。
pub fn log(stage: &str, msg: impl AsRef<str>) {
    let Some(path) = resolve_path() else {
        return;
    };

    // 2MB 轮转（只留一份 .1 备份，够排障又不至于吃满磁盘）
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            let backup = path.with_extension("log.1");
            let _ = std::fs::rename(&path, backup);
        }
    }

    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let line = format!("[{ts}] [{stage}] {}\n", msg.as_ref());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 返回当前诊断日志路径（供错误信息中提示用户）
pub fn log_path_hint() -> String {
    resolve_path()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| "(不可用)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_writes_to_fallback_dir() {
        // 未显式绑定 → 走统一 tmp 根的 logs 分类，必须能落盘且内容可读回
        log("unit_test", "hello-desktop-diagnostic");
        let p = crate::paths::app_tmp_dir(crate::paths::TmpKind::Logs)
            .join("desktop_debug.log");
        assert!(p.exists(), "诊断日志应已落盘: {p:?}");
        let content = std::fs::read_to_string(&p).unwrap_or_default();
        assert!(content.contains("hello-desktop-diagnostic"));
    }

    #[test]
    fn test_log_path_hint_non_empty() {
        assert!(!log_path_hint().is_empty());
    }
}
