use tauri::Manager;
use super::helpers::*;
use super::types::*;
use crate::models::truncate_result;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 强制杀死指定进程及其所有子进程树（跨平台安全非阻塞强杀）
pub fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut std::ffi::c_void;
            fn TerminateProcess(hProcess: *mut std::ffi::c_void, uExitCode: u32) -> i32;
            fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
        }
        const PROCESS_TERMINATE: u32 = 0x0001;

        // 1. 微秒级内核直接终止目标主进程，消除任何线程阻塞
        unsafe {
            let h_proc = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h_proc.is_null() {
                let _ = TerminateProcess(h_proc, 1);
                let _ = CloseHandle(h_proc);
            }
        }

        // 2. 异步拉起 taskkill 彻底清理深层子进程树，严禁使用 .output() 同步挂死 IPC 线程
        let taskkill_bin = std::env::var("SystemRoot")
            .map(|r| format!("{r}\\System32\\taskkill.exe"))
            .unwrap_or_else(|_| "taskkill".into());
        let mut kill_cmd = std::process::Command::new(taskkill_bin);
        kill_cmd.args(["/F", "/T", "/PID", &pid.to_string()]);
        kill_cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = kill_cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
}

/// 探测指定 PID 的进程是否仍存活（仅用于**诊断与兜底收敛**，绝不用于杀进程）。
///
/// 语义说明（Windows）：
/// - `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` 成功 → 句柄存在，说明进程仍在（或处于信号态僵尸）；
///   进一步用 `GetExitCodeProcess` 区分 `STILL_ACTIVE(259)` 与真实退出码，避免「进程已退出但句柄仍可打开」
///   的错觉（Windows 上进程对象在被所有人关闭句柄且无子进程引用前会短暂残留）。
/// - `OpenProcess` 失败 → 取 `GetLastError`：`ERROR_INVALID_PARAMETER(87)` 表示 PID 不存在，
///   属于「确定已消失」；其它错误（如 `ERROR_ACCESS_DENIED(5)`）**不能**判定消失（可能只是权限不足），
///   一律保守返回 true，宁可让调用方继续按既有逻辑等待，也绝不误报「进程已退出」。
pub fn is_process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(hProcess: *mut std::ffi::c_void, lpExitCode: *mut u32) -> i32;
            fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
            fn GetLastError() -> u32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_INVALID_PARAMETER: u32 = 87;

        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // 87 = PID 不存在（确定已消失）；其它错误保守视为「仍存活」
                return GetLastError() != ERROR_INVALID_PARAMETER;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code);
            let _ = CloseHandle(h);
            if ok == 0 {
                // 查询失败：无法确认，保守视为存活
                return true;
            }
            code == STILL_ACTIVE
        }
    }
    #[cfg(not(windows))]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}

/// 采样进程累积 CPU 时间（毫秒）。返回 `None` 表示无法采样（进程不存在或权限不足）。
///
/// 【为什么需要这个 —— 它是区分「真在计算」与「死等」的唯一直接证据】
/// 实测案例：`cargo test` 卡住时，cargo 与测试二进制两个进程都**存活**，
/// 但 CPU 累积值在 10 秒内**增量为 0**。仅凭「PID 存活 + 无输出」无法区分
/// 「正在做长计算（如链接、跑大测试）」还是「死锁/阻塞在锁或 IO 上」，
/// 而 CPU 增量能一锤定音：增量 > 0 就是真在干活，恒为 0 就是死等。
///
/// 调用方应**间隔采样两次**再比较（如相隔 5s），单次绝对值无意义。
pub fn sample_process_cpu_ms(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut std::ffi::c_void;
            fn GetProcessTimes(
                hProcess: *mut std::ffi::c_void,
                lpCreationTime: *mut FILETIME,
                lpExitTime: *mut FILETIME,
                lpKernelTime: *mut FILETIME,
                lpUserTime: *mut FILETIME,
            ) -> i32;
            fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
        }
        #[repr(C)]
        #[derive(Default)]
        struct FILETIME {
            dw_low_date_time: u32,
            dw_high_date_time: u32,
        }
        impl FILETIME {
            fn to_u64(&self) -> u64 {
                ((self.dw_high_date_time as u64) << 32) | self.dw_low_date_time as u64
            }
        }
        // PROCESS_QUERY_LIMITED_INFORMATION 足以查询 GetProcessTimes
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut created = FILETIME::default();
            let mut exited = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user);
            let _ = CloseHandle(h);
            if ok == 0 {
                return None;
            }
            // FILETIME 单位是 100ns，换算成毫秒
            Some((kernel.to_u64() + user.to_u64()) / 10_000)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// 一次性进程诊断快照：供「命令卡死」时输出可复制的证据。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProcSnapshot {
    pub pid: u32,
    pub alive: bool,
    /// 累积 CPU 毫秒（None = 无法采样）
    pub cpu_ms: Option<u64>,
}

/// 采样一组 PID 的存活与 CPU 快照。
pub fn snapshot_processes(pids: &[u32]) -> Vec<ProcSnapshot> {
    pids.iter()
        .map(|&pid| ProcSnapshot {
            pid,
            alive: is_process_alive(pid),
            cpu_ms: sample_process_cpu_ms(pid),
        })
        .collect()
}

/// 将子进程挂载到系统级 Job Object，确保主进程意外退出或崩溃时内核级联强杀孤儿进程
#[cfg(windows)]
pub fn assign_pid_to_job(pid: u32) {
    use std::sync::OnceLock;
    type HANDLE = *mut std::ffi::c_void;
    type BOOL = i32;
    type DWORD = u32;

    #[repr(C)]
    struct IO_COUNTERS {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: DWORD,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: DWORD,
        affinity: usize,
        priority_class: DWORD,
        scheduling_class: DWORD,
    }

    #[repr(C)]
    struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        basic_limit_information: JOBOBJECT_BASIC_LIMIT_INFORMATION,
        io_info: IO_COUNTERS,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_limit: usize,
        peak_job_memory_limit: usize,
    }

    extern "system" {
        fn CreateJobObjectW(lpJobAttributes: *mut std::ffi::c_void, lpName: *const u16) -> HANDLE;
        fn SetInformationJobObject(
            hJob: HANDLE,
            JobObjectInformationClass: i32,
            lpJobObjectInformation: *const std::ffi::c_void,
            cbJobObjectInformationLength: DWORD,
        ) -> BOOL;
        fn OpenProcess(dwDesiredAccess: DWORD, bInheritHandle: BOOL, dwProcessId: DWORD) -> HANDLE;
        fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
        fn CloseHandle(hObject: HANDLE) -> BOOL;
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const PROCESS_SET_QUOTA: DWORD = 0x0100;
    const PROCESS_TERMINATE: DWORD = 0x0001;

    static GLOBAL_JOB: OnceLock<usize> = OnceLock::new();
    let job_handle = *GLOBAL_JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if !job.is_null() {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
            );
        }
        job as usize
    });

    if job_handle != 0 {
        unsafe {
            let h_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if !h_proc.is_null() {
                let _ = AssignProcessToJobObject(job_handle as HANDLE, h_proc);
                let _ = CloseHandle(h_proc);
            }
        }
    }
}

/// 进程树生命周期守卫：协程被 abort / drop 时兜底强杀进程树
struct ProcessTreeGuard {
    pid: Option<u32>,
    active: bool,
}

impl ProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid, active: true }
    }
    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if self.active {
            if let Some(pid) = self.pid {
                kill_process_tree(pid);
            }
        }
    }
}

/// 从宿主上下文取出作业注册表（None = 非 run_once 执行期间，无法作业化）。
fn job_registry(ctx: &ToolCtx) -> Option<std::sync::Arc<super::command_job::JobRegistry>> {
    let host = ctx.host.as_ref()?;
    let state = host.app.state::<crate::AppState>();
    Some(state.command_jobs.clone())
}

/// `run_command`：**同步优先**执行命令。
///
/// 设计原则（本轮重构的核心）：
/// - **默认同步阻塞到命令结束**，返回完整输出 + 真实退出码。这就是旧实现稳定性的来源，
///   多数命令（几秒~一分钟）应当**1 次调用、0 次额外等待**。
/// - 只有真正超过等待预算（默认取全局 `command_timeout`，120s）时，才**转后台存活**
///   （不杀进程、不丢输出），返回 job_id + 已收集输出尾 + 「用 wait_command 等它结束」的指引。
/// - 刻意**取消了 `looks_like_long_build` 的隐式后台化**：它会让构建命令不打招呼就转异步，
///   模型拿到 job_id 后只能自己去轮询，等于从另一个入口复活短轮询。
///   `background: true` 现在只作**显式**选择。
pub(crate) async fn run_command(
    args: &Value,
    ctx: &ToolCtx,
    on_partial: PartialCb<'_>,
) -> Result<String, String> {
    let command = args.get("command").and_then(|v| v.as_str()).ok_or("缺少 command")?;
    let cwd = args
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(|c| resolve(ctx, c))
        .unwrap_or_else(|| ctx.workspace.clone());

    // 无宿主上下文（理论上不应出现）：回退到一次性阻塞执行
    let Some(registry) = job_registry(ctx) else {
        return legacy_blocking_run(command, &cwd, ctx, on_partial).await;
    };

    // 等待策略：显式 background=true 才后台；否则按 timeout_secs（缺省用全局命令超时）同步等待
    let wait_budget = match super::command_job::parse_wait_secs(args) {
        Some(secs) => Duration::from_secs(secs.clamp(1, super::command_job::MAX_WAIT_SECS)),
        None => ctx.command_timeout,
    };
    let explicit_background = args
        .get("background")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 输出回调：tools 层的 PartialCb 是裸引用（非 'static），
    // 无法移入 tokio::spawn。因此用行级通道把它转成可跨任务持有的 Arc，
    // 同时由本函数在等待期间用 `select!` 把行泵给 on_partial（保留既有流式体验）。
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cb: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>> =
        Some(std::sync::Arc::new(move |line: &str| {
            let _ = line_tx.send(line.to_string());
        }));

    let job = super::command_job::spawn_job(
        registry,
        ctx.host.as_ref().map(|h| h.session_id.clone()).unwrap_or_default().as_str(),
        command,
        &cwd,
        ctx.proxy_url.as_deref(),
        cb,
    )
    .await?;

    // 注册到 running_commands（保持既有「手动关闭控制台进程」能力）
    let event_id_opt = ctx.event_id.clone();
    let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
    if let Some(eid) = event_id_opt.as_ref() {
        if let Some(host) = ctx.host.as_ref() {
            let state = host.app.state::<crate::AppState>();
            state.running_commands.lock().insert(
                eid.clone(),
                crate::RunningCommand {
                    session_id: host.session_id.clone(),
                    pid: job.pid,
                    tx: kill_tx,
                },
            );
        }
    }
    // 外部强杀信号 → 转发给作业（意图为用户终止）
    {
        let job_for_kill = job.clone();
        tokio::spawn(async move {
            if kill_rx.await.is_ok() {
                job_for_kill.request_kill(super::command_job::StopKind::User);
            }
        });
    }

    // ★ 等待与泵送合并：用一个 select 循环同时做「等终态」和「转发输出行」。
    //
    // 关键约束（本方案的核心）：**返回值只由作业终态/等待预算决定**，
    // 绝不因为"有新输出"或"行通道关闭"而提前返回。
    // spawn_job 已保证「终态信号发出时输出必已完整」，所以拿到终态后读取快照必然完整。
    //
    // 【本次修复 · line_rx 关闭后的忙自旋】
    // `mpsc::UnboundedReceiver::recv()` 在**所有 sender 都被 drop 之后**会立刻返回
    // `Ready(None)`；旧代码的 `if let Some(line) = maybe_line { ... }` 什么都不做、
    // 也不退出循环，于是 select! 每轮都会抢到这个「立即就绪」的分支，
    // 形成 100% CPU 的空转（直到 deadline 到期），期间完全没有机会真正阻塞等待。
    // 修法：通道一旦关闭就把该分支从 select! 中彻底摘除（`lines_closed` 标志），
    // 此后只剩「等终态」一个分支，语义也更清晰。
    //
    // 【本次修复 · PID 兜底结论不能被丢弃】
    // `wait_until_terminal` 可能在「进程已消失、但终态尚未广播」时主动收敛
    // （`resolved_by_pid_probe = true`）。这个结论**只存在于返回值里**，
    // 不会写回 status 通道（终态广播只发生在 spawn_job 的监控任务）。
    // 因此本循环必须显式接住它并 break —— 否则 `job.status()` 仍是 Running，
    // 循环会继续傻等到 deadline，run_command 路径就等于白等一整段预算。
    let mut probe_resolved = false;
    // 停滞证据：由等待循环带出，最终拼进返回体
    let mut stall_report: Option<super::command_job::StallReport> = None;
    let final_status: super::command_job::JobStatus = if explicit_background {
        job.status()
    } else {
        let deadline = tokio::time::Instant::now() + wait_budget;
        let mut lines_closed = false;
        loop {
            // 终态优先判定：一旦终态成立，立即收敛
            let st = job.status();
            if st.is_terminal() {
                break st;
            }
            if tokio::time::Instant::now() >= deadline {
                // 预算耗尽：交给 wait_until_terminal 生成统一的 TimedOut 语义
                let out = job.wait_until_terminal(Duration::from_millis(0)).await;
                probe_resolved = out.resolved_by_pid_probe;
                break out.status;
            }
            if lines_closed {
                // 行通道已关闭：不再参与 select!，只等终态（真正阻塞，不空转）
                let out = job.wait_until_terminal(Duration::from_millis(200)).await;
                if out.resolved_by_pid_probe {
                    probe_resolved = true;
                    break out.status;
                }
                if out.stall.is_some() {
                    // 停滞：带上证据收敛返回，不傻等满预算
                    stall_report = out.stall;
                    break out.status;
                }
            } else {
                tokio::select! {
                    // 有新行 → 转发给前端后继续等（不返回）
                    maybe_line = line_rx.recv() => {
                        match maybe_line {
                            Some(line) => on_partial(&line),
                            // sender 全部 drop：标记关闭并退出该分支，杜绝忙自旋
                            None => lines_closed = true,
                        }
                    }
                    // 终态到达 → 立即收敛
                    out = job.wait_until_terminal(Duration::from_millis(200)) => {
                        if out.resolved_by_pid_probe {
                            probe_resolved = true;
                            break out.status;
                        }
                        if out.stall.is_some() {
                            stall_report = out.stall;
                            break out.status;
                        }
                    }
                }
            }
        }
    };

    if let Some(eid) = event_id_opt.as_ref() {
        if final_status.is_terminal() {
            if let Some(host) = ctx.host.as_ref() {
                let state = host.app.state::<crate::AppState>();
                state.running_commands.lock().remove(eid);
            }
        }
    }

    // 关键：此处读取输出发生在「终态之后」（串行不变式保证其完整）
    let output = job.output_snapshot();
    // 停滞事件落库：让 diagnose_session 能直接看到「哪个命令卡住了、卡在哪个 PID」
    if let Some(ref s) = stall_report {
        if let Some(host) = ctx.host.as_ref() {
            let state = host.app.state::<crate::AppState>();
            let sid = host.session_id.clone();
            let job_id = job.id.clone();
            let cmd = job.command.clone();
            let _ = state.with_session_db(&sid, |conn| {
                crate::store::push_diag(
                    conn,
                    &sid,
                    None,
                    crate::store::diag_kind::COMMAND_STALLED,
                    crate::store::diag_severity::WARN,
                    serde_json::json!({
                        "jobId": job_id,
                        "command": cmd,
                        "pid": s.pid,
                        "silenceMs": s.silence_ms,
                        "thresholdMs": s.threshold_ms,
                        "cpuMs": s.cpu_ms,
                        "outputLen": job.output_len(),
                        "hint": "命令进程存活但长时间无输出且 CPU 零增长，属死锁/阻塞等待",
                    }),
                );
                Ok::<(), String>(())
            });
        }
    }
    // 诊断尾注：如实告知「输出可能被截断 / 管道滞留」，正常情况为空串
    let diag_note = super::command_job::diagnostic_note(&job, probe_resolved);
    // 停滞尾注：进程活着但不动了的完整证据（这是排查「命令卡死」的核心信息）
    let stall_note = super::command_job::stall_note(&stall_report);
    match final_status {
        super::command_job::JobStatus::Exited(_) if probe_resolved => {
            // PID 兜底收敛：进程已确认退出，但退出码未知（管道滞留，见诊断尾注）
            Ok(truncate_result(&format!(
                "{output}\n[进程已确认退出，退出码未知]\
（其派生的孙进程仍持有输出管道，输出可能不完整）{diag_note}"
            )))
        }
        super::command_job::JobStatus::Exited(code) => {
            Ok(truncate_result(&format!("{output}\n[exit code: {code}]{diag_note}")))
        }
        super::command_job::JobStatus::Killed => {
            Err(format!("{output}\n[控制台进程已由用户手动关闭]{diag_note}"))
        }
        super::command_job::JobStatus::TimedOut => {
            // 等待预算耗尽：作业仍在后台存活（未被杀），如实告知并给出续等指引
            let tail = super::command_job::tail_lines(&output, 40);
            Ok(format!("{}{diag_note}{stall_note}", super::command_job::background_hint(&job, &tail)))
        }
        super::command_job::JobStatus::SpawnFailed => {
            Err(format!("{output}\n[命令启动失败]{diag_note}"))
        }
        super::command_job::JobStatus::Running => {
            // 池式等待未在预算内结束 / 显式后台 / 停滞提前收敛：作业存活，返回句柄与续取指引
            let tail = super::command_job::tail_lines(&output, 40);
            Ok(format!("{}{diag_note}{stall_note}", super::command_job::background_hint(&job, &tail)))
        }
    }
}

/// `wait_command`：**等待命令作业结束**（仿 `wait_subagents` 的服务端自旋）。
///
/// 设计要点（这是"不浪费 token"的真正保证）：
/// 1. **服务端自旋**：一次调用内部 500ms tick 循环，模型只调用一次即可覆盖整段等待。
/// 2. **只在「终态」或「等待预算耗尽」时返回** —— 绝不因"有新输出"提前返回。
///    因此调用次数**与命令产出多少行输出完全无关**（编译型命令持续刷屏也不会被高频唤醒）。
/// 3. **返回完整输出 + 真实退出码**：因为 spawn_job 保证「终态时输出必已完整」（串行不变式），
///    这里直接读快照即可，无需任何游标或增量对齐。
///
/// 与历史实现的区别（已修缺陷）：
/// - 旧 `poll_command` 把「有新输出」也当返回条件 → 长轮询名存实亡，退化为短轮询。
/// - 旧实现要求模型携带 `since_offset` 游标 → 心智负担高、易错。
///
/// 超时语义：`wait_command` 的 `timeout_secs` 到期**不代表命令被杀**，
/// 只是"本次不等了"，作业仍在后台存活，可再次调用本工具继续等。
pub(crate) async fn wait_command(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let job_id = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .ok_or("缺少 job_id")?;
    let tail_n = args.get("tail_lines").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
    let timeout_secs = super::command_job::resolve_wait_timeout(args);

    let registry = job_registry(ctx).ok_or("当前上下文无法访问作业注册表")?;
    let job = registry.get(job_id).ok_or_else(|| {
        format!("未找到作业 `{job_id}`。可用 list_command_jobs 查看当前会话的作业列表。")
    })?;

    // 服务端自旋等待：只在终态 / 超时时返回
    let outcome = job
        .wait_until_terminal(Duration::from_secs(timeout_secs))
        .await;

    let status = outcome.status;
    let output = job.output_snapshot();
    let tail = super::command_job::tail_lines(&output, tail_n);

    let mut body = format!(
        "[作业状态] job_id={} 状态={} 已运行={}ms 本次等待={}ms\n[输出（末 {tail_n} 行，共 {} 行）]\n{}",
        job.id,
        status.label(),
        job.elapsed_ms(),
        outcome.waited_ms,
        output.lines().count(),
        if tail.is_empty() { "(该作业暂无输出)" } else { tail.as_str() }
    );

    if outcome.timed_out {
        body.push_str(&format!(
            "\n[等待超时] 命令仍在后台运行，输出未丢失。\
可再次调用 wait_command(job_id=\"{}\", timeout_secs={}) 继续等待它结束，\
或用 kill_command 终止。",
            job.id, super::command_job::DEFAULT_WAIT_SECS
        ));
    } else {
        match status {
            super::command_job::JobStatus::Exited(_)
                if outcome.resolved_by_pid_probe =>
            {
                // 兜底收敛：进程确已消失，但输出管道被孙进程持有、EOF 未到达
                body.push_str(
                    "\n[作业已结束] 进程已确认退出，无需再等待。\
（未收到正常退出码：其派生的孙进程仍持有输出管道，见下方完整性提示。）",
                );
            }
            super::command_job::JobStatus::Exited(code) => {
                body.push_str(&format!("\n[exit code: {code}]\n[作业已结束] 无需再等待。"));
            }
            super::command_job::JobStatus::Killed => {
                body.push_str("\n[作业已结束（被手动终止）]");
            }
            super::command_job::JobStatus::SpawnFailed => {
                body.push_str("\n[作业已结束（启动失败）]");
            }
            _ => {
                if outcome.stall.is_some() {
                    // 停滞提前收敛：如实说明「不是还在算，而是等不到」
                    body.push_str("\n[疑似卡死] 进程仍存活但长时间无输出且 CPU 零增长，已提前返回证据以便排查。");
                } else {
                    body.push_str("\n[作业尚未结束]");
                }
            }
        }
    }
    body.push_str(&super::command_job::diagnostic_note(
        &job,
        outcome.resolved_by_pid_probe,
    ));
    // 停滞诊断段：把「卡住了」变成「卡在哪、是不是真在算」
    body.push_str(&super::command_job::stall_note(&outcome.stall));
    // 停滞事件落库：让 diagnose_session 能直接看到命令卡点
    if let Some(ref s) = outcome.stall {
        if let Some(host) = ctx.host.as_ref() {
            let state = host.app.state::<crate::AppState>();
            let sid = host.session_id.clone();
            let job_id = job.id.clone();
            let cmd = job.command.clone();
            let _ = state.with_session_db(&sid, |conn| {
                crate::store::push_diag(
                    conn,
                    &sid,
                    None,
                    crate::store::diag_kind::COMMAND_STALLED,
                    crate::store::diag_severity::WARN,
                    serde_json::json!({
                        "jobId": job_id,
                        "command": cmd,
                        "pid": s.pid,
                        "silenceMs": s.silence_ms,
                        "thresholdMs": s.threshold_ms,
                        "cpuMs": s.cpu_ms,
                        "outputLen": job.output_len(),
                        "phase": "wait_command",
                        "hint": "命令进程存活但长时间无输出且 CPU 零增长，属死锁/阻塞等待",
                    }),
                );
                Ok::<(), String>(())
            });
        }
    }
    Ok(truncate_result(&body))
}

/// `poll_command` 兼容别名：映射到 `wait_command` 语义。
///
/// 保留该名字的原因：历史会话与系统提示词中可能已出现 `poll_command`，
/// 直接报「未知工具」会造成可避免的失败。行为完全等同 `wait_command`。
pub(crate) async fn poll_command(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    wait_command(args, ctx).await
}

/// `kill_command`：定向终止某个作业（严格遵守「仅按 PID 精确终止自身派生子进程」红线）。
pub(crate) async fn kill_command(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let job_id = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .ok_or("缺少 job_id")?;
    let registry = job_registry(ctx).ok_or("当前上下文无法访问作业注册表")?;
    let job = registry.get(job_id).ok_or_else(|| format!("未找到作业 `{job_id}`"))?;
    if job.status().is_terminal() {
        return Ok(format!(
            "作业 {} 已是终态（{}），无需终止。",
            job.id,
            job.status().label()
        ));
    }
    // 精确终止：优先用作业自身 pid 强杀进程树，再发停止信号确保状态收敛
    if let Some(pid) = job.pid {
        kill_process_tree(pid);
    }
    job.request_kill(super::command_job::StopKind::User);
    let st = job.wait(std::time::Duration::from_secs(3)).await;
    Ok(format!(
        "已请求终止作业 {}（{}）。当前状态：{}",
        job.id,
        super::command_job::tail_lines(&job.output_snapshot(), 5),
        st.label()
    ))
}

/// `list_command_jobs`：列出当前会话的所有命令作业。
pub(crate) async fn list_command_jobs(ctx: &ToolCtx) -> Result<String, String> {
    let registry = job_registry(ctx).ok_or("当前上下文无法访问作业注册表")?;
    let session_id = ctx.host.as_ref().map(|h| h.session_id.clone()).unwrap_or_default();
    let jobs = registry.list_for_session(&session_id);
    Ok(super::command_job::render_job_table(&jobs))
}

/// 无宿主上下文时的回退执行路径（保留旧的一次性阻塞语义，但输出不再被静默丢弃）。
async fn legacy_blocking_run(
    command: &str,
    cwd: &Path,
    ctx: &ToolCtx,
    on_partial: PartialCb<'_>,
) -> Result<String, String> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"]);
        c.arg(format!(
            "$OutputEncoding = [Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n\
             $PSDefaultParameterValues = @{{ 'Out-File:Encoding' = 'utf8'; '*:Encoding' = 'utf8' }};\n\
             {command}\n\
             if ($LASTEXITCODE -ne $null) {{ exit $LASTEXITCODE }}"
        ));
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    if let Some(ref proxy) = ctx.proxy_url {
        let norm = crate::llm::normalize_proxy_url(proxy);
        if !norm.is_empty() {
            for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
                cmd.env(k, &norm);
            }
            cmd.env("NO_PROXY", "localhost,127.0.0.1,::1");
            cmd.env("no_proxy", "localhost,127.0.0.1,::1");
        }
    }
    cmd.current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("启动命令失败: {e}"))?;
    let pid = child.id();
    #[cfg(windows)]
    if let Some(p) = pid {
        assign_pid_to_job(p);
    }
    let mut tree_guard = ProcessTreeGuard::new(pid);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let tx_err = tx.clone();
    tokio::spawn(async move { pipe_lines(stdout, tx).await });
    tokio::spawn(async move { pipe_lines(stderr, tx_err).await });

    let mut output = String::new();
    let deadline = tokio::time::Instant::now() + ctx.command_timeout;
    loop {
        tokio::select! {
            line = rx.recv() => {
                match line {
                    Some(l) => {
                        use std::fmt::Write;
                        let _ = writeln!(output, "{l}");
                        on_partial(&l);
                        if output.len() > 512 * 1024 {
                            output.push_str("\n[输出过长，已停止收集]");
                            let _ = child.start_kill();
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = child.start_kill();
                break;
            }
        }
    }
    let wait_res = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
    let status = match wait_res {
        Ok(s) => s,
        Err(_) => {
            let _ = child.start_kill();
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "等待子进程退出超时"))
        }
    };
    tree_guard.defuse();
    let code = match status {
        Ok(s) => s.code().unwrap_or(-1),
        Err(_) => -1,
    };
    Ok(truncate_result(&format!("{output}\n[exit code: {code}]")))
}
