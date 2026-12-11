use tauri::Manager;
use super::helpers::*;
use super::types::*;
use crate::models::truncate_result;
use serde_json::Value;
use std::path::Path;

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

/// `run_command`：作业化执行。
///
/// 与历史行为的**关键差异**：
/// - 等待超时不再「强杀 + 返回空输出」，而是**把作业转后台存活**，返回 job_id + 已收集输出尾
///   与续取指引（模型因此不会再误判「构建成功但产物没变」）；
/// - 显式 `background: true` 或命中长构建启发式的命令，**立即返回** job_id；
/// - 真实退出码通过 `poll_command` 获取，不再被超时掩盖。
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

    // 无宿主上下文（理论上不应出现）：回退到一次性阻塞执行，保持旧行为但明确告知
    let Some(registry) = job_registry(ctx) else {
        return legacy_blocking_run(command, &cwd, ctx, on_partial).await;
    };

    let policy = super::command_job::decide_wait_policy(args, command, ctx.command_timeout);
    // 输出回调：tools 层的 PartialCb 是裸引用，这里需要把它转成可跨协程持有的 Arc。
    // 安全性：spawn_job 内部仅在本次调用作用域内的监控任务里使用该回调，
    // 且调用方 await 的时长受 WaitPolicy 约束；为避免悬垂引用，采用「行级转发通道」方式
    // 而非直接跨任务持有引用。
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
    // 外部强杀信号 → 转发给作业
    {
        let job_for_kill = job.clone();
        tokio::spawn(async move {
            if kill_rx.await.is_ok() {
                job_for_kill.request_kill();
            }
        });
    }

    // 等待期间把子进程输出行实时转发给调用方的 on_partial（保持既有流式体验）
    let pump = async {
        while let Some(line) = line_rx.recv().await {
            on_partial(&line);
        }
    };

    let final_status = match policy {
        super::command_job::WaitPolicy::Block(dur) => {
            tokio::select! {
                st = job.wait(dur) => st,
                _ = pump => job.status(),
            }
        }
        super::command_job::WaitPolicy::Background => job.status(),
    };

    // 注销 running_commands（作业若已终态则无需外部强杀入口）
    if let Some(eid) = event_id_opt.as_ref() {
        if final_status.is_terminal() {
            let state = ctx.host.as_ref().unwrap().app.state::<crate::AppState>();
            state.running_commands.lock().remove(eid);
        }
    }

    let output = job.output_snapshot();
    match final_status {
        super::command_job::JobStatus::Exited(code) => {
            Ok(truncate_result(&format!("{output}\n[exit code: {code}]")))
        }
        super::command_job::JobStatus::Killed => {
            Err(format!("{output}\n[控制台进程已由用户手动关闭]"))
        }
        super::command_job::JobStatus::TimedOut => {
            let tail = super::command_job::tail_lines(&output, 40);
            Ok(super::command_job::background_hint(&job, &tail))
        }
        super::command_job::JobStatus::SpawnFailed => {
            Err(format!("{output}\n[命令启动失败]"))
        }
        super::command_job::JobStatus::Running => {
            // Block 等待未在时长内结束 / 显式后台：作业存活，返回句柄与续取指引
            let tail = super::command_job::tail_lines(&output, 40);
            Ok(super::command_job::background_hint(&job, &tail))
        }
    }
}

/// `poll_command`：取增量输出与真实退出码。
pub(crate) async fn poll_command(args: &Value, ctx: &ToolCtx) -> Result<String, String> {
    let job_id = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .ok_or("缺少 job_id")?;
    let tail_n = args.get("tail_lines").and_then(|v| v.as_u64()).unwrap_or(80) as usize;
    let registry = job_registry(ctx).ok_or("当前上下文无法访问作业注册表")?;
    let job = registry.get(job_id).ok_or_else(|| {
        format!("未找到作业 `{job_id}`。可用 list_command_jobs 查看当前会话的作业列表。")
    })?;

    let status = job.status();
    let out = job.output_snapshot();
    let tail = super::command_job::tail_lines(&out, tail_n);
    let mut body = format!(
        "[作业状态] job_id={} 状态={} 已运行={}ms\n[输出尾部 {tail_n} 行]\n{tail}",
        job.id,
        status.label(),
        job.elapsed_ms()
    );
    if status.is_terminal() {
        if let super::command_job::JobStatus::Exited(code) = status {
            body.push_str(&format!("\n[exit code: {code}]"));
        }
    } else {
        body.push_str(&format!(
            "\n作业仍在运行。可再次 poll_command 获取增量，或 kill_command 终止。"
        ));
    }
    Ok(truncate_result(&body))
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
    job.request_kill();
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
