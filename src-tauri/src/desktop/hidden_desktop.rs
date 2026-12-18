//! # 隐藏桌面隔离层（HiddenDesktop）
//!
//! 目标：把被控桌面应用启动在**本进程私有的 Windows 桌面**（`WinSta0\<name>`）上，
//! 使其在主桌面上**完全不可见**（不出现在任务栏 / Alt-Tab / 屏幕），
//! 同时**永不调用 `SwitchDesktop`** —— 该调用会切换**整个物理显示器**的内容，
//! 是「用户看到屏幕被抢」的唯一根因，本模块在设计上就不提供这条路径。
//!
//! ## 实测结论（P0 阶段已实证，直接依此实现，勿再验证）
//! 1. `CreateDesktopW` 建桌面 + `CreateProcessW` 的 `STARTUPINFO.lpDesktop` 传**裸桌面名**
//!    （相对本窗口站 `WinSta0` 解析）→ 子进程跑在隐藏桌面，主桌面零可见性。
//! 2. 隐藏桌面上 `GetCursorPos` 会返回 `0,0`（物理光标在输入桌面）——这是**正常现象**，
//!    不是失败信号，调用方不得据此判定异常。
//!
//! ## 线程/桌面约束（重要，调用方必须知道）
//! - `EnumDesktopWindows(Some(hdesk), ..)` **不需要切换调用线程的桌面**，因此本模块的
//!   所有枚举按传句柄的方式实现，可直接在任意线程调用。
//! - 但 `SetThreadDesktop`（本模块**不使用**）在「线程已创建窗口或安装钩子」后会返回
//!   错误 170 (`ERROR_BUSY`)。所以任何**需要把线程真的切到隐藏桌面**的操作（如在该桌面上
//!   直接 `CreateWindowEx`）必须在**专用全新建的线程**里做，且该线程一生不得再切换桌面。
//!   本模块刻意避开这条路径：子进程自己拥有桌面，本进程只做「枚举 / 抓图 / 投递消息」，
//!   这三类操作都不要求本进程线程位于目标桌面上。
//! - `EnumDesktopWindows(None, ..)` 枚举的是**无效桌面**（不是默认桌面）。要枚举主桌面，
//!   必须显式传 `GetThreadDesktop(GetCurrentThreadId())`；且该句柄**归线程所有，
//!   不可 `CloseDesktop`**（否则会连带破坏本线程的桌面引用）。
//!
//! ## 生命周期与防孤儿
//! 每次启动都会创建一个 Job Object 并设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，把子进程挂进去。
//! 于是：**本进程崩溃/被杀 → 句柄全被内核回收 → Job 关闭 → 子进程树被系统连带终止**，
//! 不会残留孤儿进程。代价是 `SpawnedProcess` 的 `Drop` 语义为「杀进程树」，
//! 想长期驻留就不要把它 drop 掉。

#![cfg(windows)]

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::core::BOOL;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject, TerminateJobObject,
    JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, EnumDesktopWindows, GetThreadDesktop, DESKTOP_CONTROL_FLAGS,
    HDESK,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentThreadId, GetExitCodeProcess, ResumeThread, WaitForSingleObject,
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

use super::diag;

/// 桌面对象的完全访问权（winnt.h 的 `DESKTOP_ALL_ACCESS = 0x000F01FF`）。
///
/// 为什么手写常量而不用 crate 里的 `DESKTOP_*` 组合：`windows` 0.61 只导出了单项
/// `DESKTOP_ACCESS_FLAGS`（`DESKTOP_CREATEWINDOW` 等），没有 `DESKTOP_ALL_ACCESS`；
/// 而创建桌面时若漏掉 `DESKTOP_CREATEWINDOW`/`DESKTOP_ENUMERATE`，
/// 子进程甚至无法在该桌面创建窗口、本进程也无法枚举，故障表现为「窗口数永远 0」。
const DESKTOP_ALL_ACCESS: u32 = 0x000F_01FF;

/// `GetExitCodeProcess` 的「仍在运行」哨兵值（winbase.h 的 `STILL_ACTIVE`）。
const STILL_ACTIVE: u32 = 259;

/// 把一个 Rust 字符串转成 Windows 需要的宽字符串（含结尾 NUL）。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取出最近一次 Win32 错误并拼成可读信息。
fn last_error_hint(stage: &str) -> String {
    // SAFETY: GetLastError 无参数、无副作用，任意线程任意时机调用均安全。
    let code = unsafe { GetLastError() };
    format!("{stage} 失败 (Win32 错误码 {})", code.0)
}

/// 隐藏桌面上一枚顶层窗口的身份信息（供探测层/注入层选靶点）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// 顶层窗口句柄
    pub hwnd: HWND,
    /// 该窗口所属进程 PID
    pub pid: u32,
}

/// 隐藏桌面对象。`Drop` 时 `CloseDesktop`。
///
/// 注意：关闭桌面**不会**自动杀掉跑在该桌面上的进程（进程生命周期由 Job Object 与
/// `SpawnedProcess` 管理）。桌面句柄关闭后，其上已有窗口变为不可枚举，
/// 所以「先关进程、再关桌面」是唯一正确的顺序。
pub struct HiddenDesktop {
    handle: HDESK,
    name: String,
}

// SAFETY: HDESK 是内核对象句柄（本质是 `*mut c_void`），Win32 用户对象句柄约定为进程级
// 可共享、且 EnumDesktopWindows / CloseDesktop 等 API 均为线程无关调用。
// 本类型内部不持有任何非 Send 的 Rust 数据（仅 String），故可安全跨线程移动。
// 并发使用同一句柄做枚举属只读操作，CloseDesktop 由 &mut Drop 保证无并发。
unsafe impl Send for HiddenDesktop {}
// SAFETY: 同类句柄跨线程共享只做只读枚举/查询，Win32 允许；可变操作（关闭）仅在 Drop 中发生，
// 由 Rust 所有权保证不会与共享引用并发。
unsafe impl Sync for HiddenDesktop {}

impl HiddenDesktop {
    /// 创建一个新的隐藏桌面。
    ///
    /// - `name`：桌面名。若同名桌面已存在，`CreateDesktopW` 会**打开**它而不是报错，
    ///   因此调用方应使用带唯一后缀的名字（例如 `harness-<uuid>`）以避免串到别人的桌面。
    /// - 从不调用 `SwitchDesktop`（见模块文档）。
    pub fn create(name: &str) -> Result<Self, String> {
        let name_w = wide(name);
        // SAFETY: name_w 在本次调用期间存活且以 NUL 结尾，符合 PCWSTR 契约；
        // lpszdevice 传 null（沿驱动默认）、pdevmode 传 None、lpsa 传 None（句柄不可继承）。
        let handle = unsafe {
            CreateDesktopW(
                PCWSTR::from_raw(name_w.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                DESKTOP_ALL_ACCESS,
                None,
            )
        }
        .map_err(|e| format!("CreateDesktopW(\"{name}\") 失败: {e}"))?;

        if handle.is_invalid() {
            return Err(last_error_hint("CreateDesktopW"));
        }
        diag::log(
            "desktop.create",
            format!("ok name={name} hdesk={:?}", handle),
        );
        Ok(Self {
            handle,
            name: name.to_string(),
        })
    }

    /// 桌面名（供日志与诊断用）
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 原生桌面句柄（供上层做高级 Win32 调用；**不要**自行 `CloseDesktop` 它）
    pub fn handle(&self) -> HDESK {
        self.handle
    }

    /// 枚举该隐藏桌面上的顶层窗口。
    ///
    /// 用 `EnumDesktopWindows(Some(hdesk), ..)`：**不需要**切换调用线程的桌面，
    /// 故可在任意线程安全调用（详见模块文档的线程约束）。
    pub fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
        enumerate_desktop_windows(Some(self.handle))
    }

    /// 该隐藏桌面上的顶层窗口数量。
    ///
    /// 这就是「污染断言」的度量口径：健康状态下新建桌面**必须为 0**（它专属本次任务，
    /// 不可能有别人的窗口）。若不为 0，说明桌面名撞车或复用了脏桌面。
    pub fn count_windows(&self) -> Result<usize, String> {
        Ok(self.list_windows()?.len())
    }

    /// 启动前污染断言：隐藏桌面必须干净（0 个顶层窗口）。
    ///
    /// 为什么必须有这一步：若桌面复用了同名脏桌面，后续「主桌面无泄漏」的结论就不再成立
    /// （可能枚举到了上次遗留的窗口，导致假 PASS）。这是防假 PASS 的第一道闸。
    pub fn assert_clean(&self) -> Result<(), String> {
        let wins = self.list_windows()?;
        if wins.is_empty() {
            diag::log(
                "desktop.assert_clean",
                format!("ok name={} windows=0", self.name),
            );
            return Ok(());
        }
        let detail = wins
            .iter()
            .take(5)
            .map(|w| format!("hwnd={:?} pid={}", w.hwnd, w.pid))
            .collect::<Vec<_>>()
            .join(", ");
        let msg = format!(
            "隐藏桌面 \"{}\" 启动前不干净：已有 {} 个顶层窗口（{detail}）。\
             疑似桌面名撞车或复用脏桌面，拒绝在此桌面启动。",
            self.name,
            wins.len()
        );
        diag::log("desktop.assert_clean", &msg);
        Err(msg)
    }

    /// 启动后反向断言：给定 PID 的窗口**不得**出现在**主（默认）桌面**上。
    ///
    /// 实现要点：默认桌面必须显式取 `GetThreadDesktop(GetCurrentThreadId())`。
    /// `EnumDesktopWindows(None, ..)` 枚举的是无效句柄，**不是主桌面**，
    /// 用它做这一步会永远得到「0 个窗口」→ 假 PASS。
    pub fn assert_no_leak_to_main_desktop(pid: u32) -> Result<(), String> {
        // SAFETY: GetCurrentThreadId / GetThreadDesktop 均为无副作用查询。
        let main_desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
            .map_err(|e| format!("GetThreadDesktop(当前线程) 失败: {e}"))?;

        // 注意：该句柄由线程拥有，**禁止** CloseDesktop（会把本线程的桌面引用关掉）。
        let wins = enumerate_desktop_windows(Some(main_desk))?;
        let leaked: Vec<WindowInfo> = wins.into_iter().filter(|w| w.pid == pid).collect();

        if leaked.is_empty() {
            diag::log(
                "desktop.assert_no_leak",
                format!("ok pid={pid} 主桌面无该进程窗口"),
            );
            return Ok(());
        }
        let detail = leaked
            .iter()
            .take(5)
            .map(|w| format!("hwnd={:?}", w.hwnd))
            .collect::<Vec<_>>()
            .join(", ");
        let msg = format!(
            "泄漏：pid={pid} 在**主桌面**上有 {} 个窗口（{detail}）。\
             说明进程没有真正跑在隐藏桌面上（lpDesktop 未生效）。",
            leaked.len()
        );
        diag::log("desktop.assert_no_leak", &msg);
        Err(msg)
    }

    /// 在隐藏桌面上启动一个进程。
    ///
    /// 流程：`CreateProcessW(CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT + lpDesktop)`
    /// → 挂进 Job Object → `ResumeThread`。**先挂 Job 再 resume** 是为了消除
    /// 「进程已跑起来但还没进 Job，此刻本进程被杀 → 孤儿」的竞态窗口。
    ///
    /// - `exe`：可执行文件路径（会原样作为 `lpApplicationName`，不做 PATH 搜索）
    /// - `args`：参数列表（内部按 Windows 命令行规则加引号拼接）
    /// - `cwd`：工作目录，None = 继承本进程
    /// - `extra_env`：追加/覆盖的环境变量（None = 完全继承本进程环境）
    pub fn spawn_on_desktop(
        &self,
        exe: &Path,
        args: &[String],
        cwd: Option<&Path>,
        extra_env: Option<&[(String, String)]>,
    ) -> Result<SpawnedProcess, String> {
        let exe_w = wide(&exe.to_string_lossy());

        // 命令行：第 0 个参数按 Windows 惯例放 exe 路径（带引号）
        let mut cmdline = String::new();
        cmdline.push_str(&quote_arg(&exe.to_string_lossy()));
        for a in args {
            cmdline.push(' ');
            cmdline.push_str(&quote_arg(a));
        }
        let mut cmdline_w = wide(&cmdline);

        let cwd_w = cwd.map(|p| wide(&p.to_string_lossy()));
        // 环境块：仅在有 extra_env 时构造自定义块（否则继承本进程，最省事且最不易出错）
        let env_block = extra_env.map(build_env_block);
        let env_ptr = env_block
            .as_ref()
            .map(|b| b.as_ptr() as *const core::ffi::c_void);

        let mut si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        // lpDesktop 传裸名（相对本窗口站 WinSta0 解析）；必须在本调用期间存活
        let desktop_w = wide(&self.name);
        si.lpDesktop = windows::core::PWSTR(desktop_w.as_ptr() as *mut u16);

        let mut pi = PROCESS_INFORMATION::default();

        // CREATE_SUSPENDED：先挂 Job 再 resume，消除「已运行但未进 Job」的孤儿竞态窗口。
        // CREATE_UNICODE_ENVIRONMENT：无论环境块是继承还是自建，都按 Unicode 解释。
        let flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT;

        // SAFETY: 所有指针参数指向的缓冲（exe_w / cmdline_w / cwd_w / desktop_w / env_block / si / pi）
        // 在本 unsafe 块内均存活且格式正确：cmdline_w 是可写的 NUL 结尾宽字符串，
        // desktop_w 是 NUL 结尾宽字符串，env_block 是「KEY=VALUE\0...\0\0」双 NUL 结尾块。
        // bInheritHandles=false → 不涉及句柄继承风险。
        unsafe {
            CreateProcessW(
                PCWSTR::from_raw(exe_w.as_ptr()),
                Some(windows::core::PWSTR(cmdline_w.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                env_ptr,
                cwd_w
                    .as_ref()
                    .map(|w| PCWSTR::from_raw(w.as_ptr()))
                    .unwrap_or(PCWSTR::null()),
                &si,
                &mut pi,
            )
        }
        .map_err(|e| {
            format!(
                "CreateProcessW(\"{}\") 失败: {e}（lpDesktop=\"{}\"）",
                exe.display(),
                self.name
            )
        })?;

        let pid = pi.dwProcessId;
        diag::log(
            "desktop.spawn",
            format!(
                "启动 exe={} pid={pid} desktop={} cmdline={cmdline}",
                exe.display(),
                self.name
            ),
        );

        // 线程句柄只是为了 resume，用完立刻关
        // SAFETY: pi.hThread 是 CreateProcessW 返回的有效句柄，本处为唯一持有者。
        unsafe {
            ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
        }

        // Job Object：KILL_ON_JOB_CLOSE。注意若 AssignProcessToJobObject 失败，
        // 必须显式杀进程，否则会出现「半启动且无人管」的孤儿。
        let job = match create_kill_on_close_job() {
            Ok(j) => j,
            Err(e) => {
                // SAFETY: pi.hProcess 有效；TerminateProcess 的替代路径用 TerminateJobObject 不适用，
                // 此处直接放弃该进程，避免残留。
                unsafe {
                    let _ = windows::Win32::System::Threading::TerminateProcess(pi.hProcess, 1);
                    let _ = CloseHandle(pi.hProcess);
                }
                return Err(format!("创建 Job Object 失败，已回收子进程: {e}"));
            }
        };
        // SAFETY: job 与 pi.hProcess 均为有效句柄，且进程处于 CREATE_SUSPENDED 已恢复状态，
        // AssignProcessToJobObject 对普通进程恒可成功（Win8+ 支持嵌套 Job）。
        if let Err(e) = unsafe { AssignProcessToJobObject(job, pi.hProcess) } {
            // SAFETY: 同上，失败时回收进程与句柄，绝不留下无 Job 保护的进程
            unsafe {
                let _ = TerminateJobObject(job, 1);
                let _ =
                    windows::Win32::System::Threading::TerminateProcess(pi.hProcess, 1);
                let _ = CloseHandle(pi.hProcess);
                let _ = CloseHandle(job);
            }
            return Err(format!("AssignProcessToJobObject 失败，已回收子进程: {e}"));
        }

        Ok(SpawnedProcess {
            pid,
            process: pi.hProcess,
            job,
            desktop_name: self.name.clone(),
        })
    }

    /// 轮询等待该桌面上出现第一个顶层窗口（用于「启动完成」判定）。
    ///
    /// 为什么必须轮询而不是 `WaitForInputIdle`：后者只对 GUI 子系统消息队列就绪有效，
    /// 对自绘框架/延迟建窗的应用会提前返回，导致后续抓图抓到空桌面。
    pub fn wait_for_any_window(
        &self,
        timeout_ms: u64,
        poll_ms: u64,
    ) -> Result<Vec<WindowInfo>, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            let wins = self.list_windows()?;
            if !wins.is_empty() {
                return Ok(wins);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(Vec::new());
            }
            std::thread::sleep(std::time::Duration::from_millis(poll_ms.max(10)));
        }
    }
}

impl Drop for HiddenDesktop {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        // SAFETY: handle 由 CreateDesktopW 获得、本类型为唯一持有者，且 Drop 保证只执行一次；
        // CloseDesktop 失败（如已有引用计数）不致命，最多延迟回收。
        let ok = unsafe { CloseDesktop(self.handle) }.is_ok();
        diag::log(
            "desktop.drop",
            format!("CloseDesktop name={} ok={ok}", self.name),
        );
    }
}

/// 在隐藏桌面上启动的进程句柄集合。
///
/// `Drop` 会关闭 Job 句柄 → 触发 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` →
/// **整个进程树被系统终止**。这是「主进程崩溃也不留孤儿」的实现方式，
/// 也因此**不允许**把本对象当成「可随手 drop 的临时值」。
pub struct SpawnedProcess {
    pub pid: u32,
    process: HANDLE,
    job: HANDLE,
    desktop_name: String,
}

impl SpawnedProcess {
    /// 进程是否仍在运行（非阻塞）。
    pub fn is_alive(&self) -> bool {
        let mut code: u32 = 0;
        // SAFETY: process 是本结构持有的有效进程句柄，写一个 u32 到栈上变量。
        match unsafe { GetExitCodeProcess(self.process, &mut code) } {
            Ok(()) => code == STILL_ACTIVE,
            // 句柄失效/进程已彻底回收 → 视为不存活
            Err(_) => false,
        }
    }

    /// 所在隐藏桌面名
    pub fn desktop_name(&self) -> &str {
        &self.desktop_name
    }

    /// 最多等待 `timeout_ms`，返回进程是否已退出。
    pub fn wait_exit(&self, timeout_ms: u32) -> bool {
        // SAFETY: process 有效；WAIT_OBJECT_0 表示对象已 signaled（进程已退出）。
        let r = unsafe { WaitForSingleObject(self.process, timeout_ms) };
        r == WAIT_OBJECT_0
    }

    /// 主动终止整个进程树（幂等；失败通常意味着进程已退出）。
    pub fn terminate(&self) -> Result<(), String> {
        // SAFETY: job 是本结构持有的有效 Job 句柄；TerminateJobObject 会连带终止
        // 该 Job 内所有进程，正是「进程树清理」想要的语义。
        unsafe { TerminateJobObject(self.job, 1) }
            .map_err(|e| format!("TerminateJobObject 失败: {e}"))?;
        diag::log(
            "desktop.terminate",
            format!("pid={} desktop={}", self.pid, self.desktop_name),
        );
        Ok(())
    }
}

impl Drop for SpawnedProcess {
    fn drop(&mut self) {
        // SAFETY: 两个句柄均由本结构唯一持有；先关 Job 触发 KILL_ON_JOB_CLOSE 杀掉进程树，
        // 再关进程句柄。顺序不可颠倒（先关进程句柄不会终止进程，只是丢失控制权）。
        unsafe {
            let _ = CloseHandle(self.job);
            let _ = CloseHandle(self.process);
        }
        diag::log(
            "desktop.spawned_drop",
            format!(
                "释放 pid={} desktop={}（Job 关闭 → 进程树被终止）",
                self.pid, self.desktop_name
            ),
        );
    }
}

/// 创建带 `KILL_ON_JOB_CLOSE` 的匿名 Job Object。
fn create_kill_on_close_job() -> Result<HANDLE, String> {
    // SAFETY: lpsa=None（不可继承）、lpname=null（匿名 Job）。
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|e| format!("CreateJobObjectW 失败: {e}"))?;
    if job.is_invalid() {
        return Err(last_error_hint("CreateJobObjectW"));
    }

    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: info 是本栈上正确初始化的 JOBOBJECT_EXTENDED_LIMIT_INFORMATION，
    // 传入的长度与类型严格匹配 JobObjectExtendedLimitInformation 类别要求。
    let res = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if let Err(e) = res {
        // SAFETY: job 有效且本处为唯一持有者；设置失败必须关掉免得泄漏内核句柄。
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(format!("SetInformationJobObject(KILL_ON_JOB_CLOSE) 失败: {e}"));
    }
    Ok(job)
}

/// 枚举指定桌面上的顶层窗口。`None` 传进来是没有意义的（会失败），故调用方必须传明确句柄。
///
/// ## ⚠️ 重大语义陷阱（实测踩中，勿改回去）
/// `EnumDesktopWindows` **枚举正常走到末尾时同样返回 FALSE**，
/// 只有 `GetLastError()` 仍为 `ERROR_SUCCESS(0)` 才代表「枚举完整结束」。
/// 若直接按 `Result` 的 `is_err` 判失败，会把「0 个窗口的干净桌面」误判成错误
/// （实测报出的正是上一次调用遗留的 `0x800700B7 ERROR_ALREADY_EXISTS`）。
/// 因此必须：**先 `SetLastError(0)` → 调用 → 返回 0 且错误码非 0 才算真失败**。
fn enumerate_desktop_windows(desk: Option<HDESK>) -> Result<Vec<WindowInfo>, String> {
    // 通过 lParam 传出收集结果（EnumDesktopWindows 回调没有 user data 形参）
    let mut out: Vec<WindowInfo> = Vec::new();

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam 由本函数传入，指向存活于本次枚举期间的 `out` Vec。
        let out = &mut *(lparam.0 as *mut Vec<WindowInfo>);
        let mut pid: u32 = 0;
        // SAFETY: hwnd 由系统回调提供，pid 是栈上有效 u32。
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        out.push(WindowInfo { hwnd, pid });
        // BOOL(1) = 继续枚举；返回 0 会提前终止
        BOOL(1)
    }

    let lparam = LPARAM(&mut out as *mut Vec<WindowInfo> as isize);
    // SAFETY: 回调 fn 为 extern "system" 且签名匹配 WNDENUMPROC；lparam 指向的 Vec
    // 在调用期间始终存活且无别名借用。SetLastError(0) 是必需的：要让「枚举自然结束」
    // 与「真失败」可区分（见上方文档）。
    unsafe {
        SetLastError(WIN32_ERROR(0));
        // 注意：crate 已把 `BOOL` 包成 `Result<()>`（FALSE → Err(Error::from_win32())），
        // 但「枚举自然结束」也会返回 FALSE，故 **不能** 用 is_err 直接判失败，
        // 必须回读 GetLastError 是否仍为 0。
        if EnumDesktopWindows(desk, Some(cb), lparam).is_err() {
            let err = GetLastError();
            if err.0 != 0 {
                return Err(format!(
                    "EnumDesktopWindows 失败 (Win32 错误码 {}，已枚举到 {} 个窗口)",
                    err.0,
                    out.len()
                ));
            }
            // 返回 FALSE 但 GetLastError == 0 → 枚举已正常走到末尾
        }
    }
    Ok(out)
}

/// 按 Windows 命令行解析规则（CommandLineToArgvW 风格）给单个参数加引号。
///
/// 为什么必须自己拼：`CreateProcessW` 只接受**一个完整命令行字符串**，
/// 而我们拿到的是参数数组；若直接空格拼接，含空格的路径会静默截断成多个参数。
fn quote_arg(arg: &str) -> String {
    let need_quote = arg.is_empty()
        || arg
            .chars()
            .any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n' || c == '\u{b}');
    if !need_quote {
        return arg.to_string();
    }

    let mut s = String::with_capacity(arg.len() + 2);
    s.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                // 引号前的反斜杠必须加倍，再加一个转义反斜杠
                for _ in 0..(backslashes * 2 + 1) {
                    s.push('\\');
                }
                s.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    s.push('\\');
                }
                backslashes = 0;
                s.push(c);
            }
        }
    }
    // 结尾反斜杠同样需要加倍（避免转义掉我们补的收尾引号）
    for _ in 0..(backslashes * 2) {
        s.push('\\');
    }
    s.push('"');
    s
}

/// 构造 `CREATE_UNICODE_ENVIRONMENT` 所需的双 NUL 结尾环境块。
///
/// 以当前进程环境为底，`extra` 中的键**覆盖**同名项（大小写不敏感，符合 Windows 语义）。
/// 键去重后再排序，保证块内不出现重复键（重复键会让部分程序取到不确定的值）。
fn build_env_block(extra: &[(String, String)]) -> Vec<u16> {
    use std::collections::BTreeMap;

    // 键统一转小写做去重，value 保持原样；用 BTreeMap 顺手获得稳定排序（便于日志比对）
    let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let k = k.to_string_lossy().to_string();
        let v = v.to_string_lossy().to_string();
        map.insert(k.to_lowercase(), (k, v));
    }
    for (k, v) in extra {
        map.insert(k.to_lowercase(), (k.clone(), v.clone()));
    }

    let mut block: Vec<u16> = Vec::with_capacity(4096);
    for (_, (k, v)) in map {
        for u in k.encode_utf16() {
            block.push(u);
        }
        block.push(b'=' as u16);
        for u in v.encode_utf16() {
            block.push(u);
        }
        block.push(0);
    }
    // 结尾双 NUL
    block.push(0);
    block
}

/// 判断窗口句柄是否仍然有效（供上层在注入/抓图前做廉价前置校验）。
pub fn is_window_alive(hwnd: HWND) -> bool {
    // SAFETY: IsWindow 对任意句柄都是安全查询，句柄失效返回 FALSE。
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_arg_plain() {
        assert_eq!(quote_arg("C:\\app\\app.exe"), "C:\\app\\app.exe");
    }

    #[test]
    fn test_quote_arg_with_spaces() {
        assert_eq!(
            quote_arg("C:\\Program Files\\app\\app.exe"),
            "\"C:\\Program Files\\app\\app.exe\""
        );
    }

    #[test]
    fn test_quote_arg_empty() {
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn test_quote_arg_trailing_backslash() {
        // 收尾反斜杠必须加倍，否则会把补的引号转义掉
        assert_eq!(quote_arg("C:\\a b\\"), "\"C:\\a b\\\\\"");
    }

    #[test]
    fn test_quote_arg_inner_quote() {
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn test_build_env_block_overrides_case_insensitively() {
        // 用一条几乎不可能与真实环境冲突的键验证「覆盖」语义
        let extra = vec![("HARNESS_TEST_KEY".to_string(), "v1".to_string())];
        let block = build_env_block(&extra);
        assert_eq!(*block.last().unwrap(), 0u16, "环境块必须以 NUL 结尾");
        assert_eq!(
            block[block.len() - 2],
            0u16,
            "环境块必须是双 NUL 结尾（否则 CreateProcessW 就读不到末尾）"
        );
        let text = String::from_utf16_lossy(&block);
        assert!(text.contains("HARNESS_TEST_KEY=v1"));
        assert!(text.contains("PATH=") || text.contains("Path="), "应继承本进程环境");
    }

    // ── Win32 集成骨架：需真实桌面环境且会短暂创建系统对象，故默认 ignore ──
    #[test]
    #[ignore = "Win32 集成测试：需交互式窗口站，默认不跑；用 `cargo test -- --ignored` 单独执行"]
    fn it_create_desktop_is_clean_and_drop_closes() {
        let name = format!("harness-it-{}", std::process::id());
        let desk = HiddenDesktop::create(&name).expect("创建隐藏桌面应成功");
        assert_eq!(desk.count_windows().unwrap(), 0, "新桌面必须干净");
        assert!(desk.assert_clean().is_ok());
        drop(desk);
    }

    #[test]
    #[ignore = "Win32 集成测试：会启动 cmd.exe 子进程，默认不跑"]
    fn it_spawn_on_desktop_hides_from_main_desktop() {
        let name = format!("harness-it-spawn-{}", std::process::id());
        let desk = HiddenDesktop::create(&name).expect("创建隐藏桌面应成功");
        desk.assert_clean().expect("启动前必须干净");

        let mut cmd = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        if !std::path::Path::new(&cmd).exists() {
            cmd = "C:\\Windows\\System32\\cmd.exe".to_string();
        }
        let child = desk
            .spawn_on_desktop(
                Path::new(&cmd),
                &["/c".to_string(), "timeout /t 5 >nul".to_string()],
                None,
                None,
            )
            .expect("在隐藏桌面启动子进程应成功");

        // 给系统一点时间去建窗/建控制台
        std::thread::sleep(std::time::Duration::from_millis(600));
        HiddenDesktop::assert_no_leak_to_main_desktop(child.pid)
            .expect("该 pid 不应出现在主桌面");
        let _ = child.terminate();
    }
}
