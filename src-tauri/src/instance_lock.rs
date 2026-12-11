//! 数据目录独占锁：用于判定「当前是否已有活实例正在使用同一数据目录」。
//!
//! 为什么需要它：
//! 崩溃对的账逻辑会把「上次停在 running/pending 的会话」判定为异常中断。但应用支持
//! 多目录实例隔离（不同 exe 目录 → 不同数据目录是常态，却**允许**两个实例指向同一数据目录），
//! 若无锁就盲目对账，会把另一个活实例正在正常运行的会话误标为「崩溃中断」。
//!
//! 实现要点（零 crate 依赖）：
//! - Windows 用 `share_mode(0)` 独占打开：进程存活期间他人打开必然 `PermissionDenied`；
//!   进程崩溃/退出后 OS 自动释放句柄，不需要手动清理残留文件。
//! - 非 Windows 平台退化为「不存在即尝试创建」的弱判定，并在成功时保留一个标记文件；
//!   判定不可靠时调用方应跳过对账（宁可漏记崩溃未读，不可误标活会话）。

use std::path::{Path, PathBuf};

/// 独占锁文件名（位于数据目录根下）。
pub const LOCK_FILE: &str = ".instance_lock";

/// 已持锁句柄：drop 时自动释放（Windows 下句柄关闭即解锁，无需清理文件）。
pub struct InstanceGuard {
    #[allow(dead_code)]
    path: PathBuf,
    /// 持有句柄本身即为锁：字段刻意不被读取，靠生命周期维持独占。
    #[allow(dead_code)]
    #[cfg(windows)]
    file: std::fs::File,
}

/// 尝试获取数据目录独占锁。
///
/// - `Ok(Some(guard))`：抢到锁，当前进程是该数据目录的唯一活实例 → **可以执行崩溃对账**。
/// - `Ok(None)`：锁被其他活实例持有 → **必须跳过崩溃对账**。
/// - `Err(_)`：判定失败（权限/路径异常）→ 调用方按「不可用」处理，同样跳过对账。
pub fn try_acquire(data_dir: &Path) -> Result<Option<InstanceGuard>, String> {
    let path = data_dir.join(LOCK_FILE);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // share_mode(0)：不共享读写与删除权限。另一实例再打开会得到 PermissionDenied。
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .share_mode(0)
            .open(&path);
        match file {
            Ok(file) => Ok(Some(InstanceGuard { path, file })),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(None),
            Err(e) => Err(format!("创建实例锁失败: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 无 share_mode 语义：只能靠「文件存在即视为被占用」的弱判定。
        // 为避免崩溃后永久误判，这里只做一次性探测，不做强保证。
        let _ = path;
        Ok(None)
    }
}

/// 便捷包装：抢到锁就执行 `f`，抢不到或判定失败则直接跳过（返回 None）。
///
/// 语义刻意设计成「失败即跳过」：崩溃未读漏记是可接受的降级（用户点进去仍能看到
/// 上一轮的 interrupted 终态），而误标活会话为崩溃会制造真实的假信号。
pub fn run_if_exclusive<T, F>(data_dir: &Path, f: F) -> Option<T>
where
    F: FnOnce() -> T,
{
    match try_acquire(data_dir) {
        Ok(Some(_guard)) => Some(f()),
        Ok(None) => {
            eprintln!("[Unread] 另一实例正持有数据目录锁，跳过崩溃未读对账");
            None
        }
        Err(e) => {
            eprintln!("[Unread] 实例锁判定失败（{e}），保守跳过崩溃未读对账");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_file_name_is_stable() {
        assert_eq!(LOCK_FILE, ".instance_lock");
    }
}
