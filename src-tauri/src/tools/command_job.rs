//! 命令作业化（Command Job）
//!
//! ## 要解决的问题
//! 历史实现里 `run_command` 是**同步阻塞取样**：在 `tokio::select!` 中等 `command_timeout`
//! （默认 120s），一旦超时立刻 `start_kill()` 并返回「`[命令超时（120s），已强制终止]`」，
//! 而 status 仍记为 `success`。实证后果（会话 81f53a59）：
//! - 4 条构建命令精确撞满 120,023 / 120,039 / 120,041 / 120,044 ms，全部被掐断；
//! - 模型看到的是**被截断的空输出**，于是误判「cargo 说 Finished 但产物没变」，
//!   在「为什么改了还不生效」上白耗 40+ 步，主观上等同于「又断了一次」。
//!
//! ## 架构改变
//! 把「一次命令执行」建模为**作业（Job）**，而不是一次阻塞函数调用：
//! - 作业有独立句柄（`job_id`）、有持续累积的输出缓冲、有单调的状态机；
//! - 调用方可以选择 [`WaitPolicy::Block`]（等一段时间）或 [`WaitPolicy::Background`]（立即返回）；
//! - `Block` 超时**不再销毁输出**，而是把作业转后台并返回「作业仍在运行 + 已收集输出尾 + 续取指引」；
//! - 提供 `poll` / `kill` 以在后续步骤里取增量输出与真实退出码。
//!
//! 这样 `tools/command.rs` 的 `select!` 分支不增反降，且彻底消灭
//! 「看空输出误判构建成功」这一整类错误。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// 单条命令输出的收集上限（超出即停止收集并截断，避免单条命令吃光内存）
const MAX_OUTPUT_BYTES: usize = 512 * 1024;
/// 注册表内最多保留的已结束作业数（超出后按创建顺序淘汰最老的已结束作业）
const MAX_RETAINED_FINISHED_JOBS: usize = 32;

/// 作业状态机（单向推进，终态不再改变）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobStatus {
    Running,
    /// 正常退出，携带退出码
    Exited(i32),
    /// 等待策略超时：进程被强杀
    TimedOut,
    /// 被用户/调用方显式终止
    Killed,
    /// 启动失败（进程未能拉起）
    SpawnFailed,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, JobStatus::Running)
    }

    /// 供工具返回体展示的中文说明。
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Running => "运行中",
            JobStatus::Exited(_) => "已退出",
            JobStatus::TimedOut => "等待超时（已转后台）",
            JobStatus::Killed => "已被手动终止",
            JobStatus::SpawnFailed => "启动失败",
        }
    }
}

/// 等待策略：由 `run_command` 的 schema 参数决定。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WaitPolicy {
    /// 最多等待指定时长；超时后作业转后台存活（不丢输出）
    Block(Duration),
    /// 立即返回作业句柄
    Background,
}

/// 一个命令作业的句柄。克隆无副作用（内部共享状态）。
#[derive(Clone)]
pub struct CommandJob {
    pub id: String,
    pub session_id: String,
    pub command: String,
    pub pid: Option<u32>,
    /// 已收集输出（stdout + stderr 交错行）
    output: Arc<Mutex<String>>,
    status: watch::Receiver<JobStatus>,
    /// 终止信号发送端；只在需要强杀时使用（消费后置 None）
    stop: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    started_at: Instant,
    created_seq: u64,
}

impl CommandJob {
    /// 当前已收集到的完整输出（克隆快照，调用方无需持锁）。
    pub fn output_snapshot(&self) -> String {
        self.output.lock().clone()
    }

    /// 当前状态。
    pub fn status(&self) -> JobStatus {
        *self.status.borrow()
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    /// 请求终止该作业（幂等：重复调用不会 panic）。
    pub fn request_kill(&self) {
        if let Some(tx) = self.stop.lock().take() {
            let _ = tx.send(());
        }
    }

    /// 等待作业进入终态；超时则原样返回当前状态（作业继续在后台存活）。
    pub async fn wait(&self, timeout: Duration) -> JobStatus {
        let mut rx = self.status.clone();
        if rx.borrow().is_terminal() {
            return *rx.borrow();
        }
        let _ = tokio::time::timeout(timeout, async {
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                if rx.borrow().is_terminal() {
                    break;
                }
            }
        })
        .await;
        *self.status.borrow()
    }
}

/// 作业注册表：随 `AppState` 存活，跨 run 保留（这正是「后台作业」能续取结果的前提）。
#[derive(Default)]
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, CommandJob>>,
    seq: AtomicU64,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, job_id: &str) -> Option<CommandJob> {
        self.jobs.lock().get(job_id).cloned()
    }

    /// 列出当前会话的全部作业（按创建顺序升序），供排障与前端展示。
    pub fn list_for_session(&self, session_id: &str) -> Vec<CommandJob> {
        let mut v: Vec<CommandJob> = self
            .jobs
            .lock()
            .values()
            .filter(|j| j.session_id == session_id)
            .cloned()
            .collect();
        v.sort_by_key(|j| j.created_seq);
        v
    }

    fn insert(&self, job: CommandJob) {
        let mut map = self.jobs.lock();
        prune_finished(&mut map);
        map.insert(job.id.clone(), job);
    }

    /// 会话结束/停止时清理该会话的作业（终止仍在运行者并移除句柄）。
    pub fn reap_session(&self, session_id: &str) {
        let mut map = self.jobs.lock();
        let ids: Vec<String> = map
            .values()
            .filter(|j| j.session_id == session_id)
            .map(|j| j.id.clone())
            .collect();
        for id in ids {
            if let Some(job) = map.get(&id) {
                if !job.status().is_terminal() {
                    job.request_kill();
                }
            }
            map.remove(&id);
        }
    }
}

/// 淘汰策略（纯函数，独立可测）：仅当「已结束作业」超过上限时，按创建顺序移除最老的已结束作业。
fn prune_finished(map: &mut HashMap<String, CommandJob>) {
    let finished: Vec<(u64, String)> = map
        .values()
        .filter(|j| j.status().is_terminal())
        .map(|j| (j.created_seq, j.id.clone()))
        .collect();
    if finished.len() <= MAX_RETAINED_FINISHED_JOBS {
        return;
    }
    let mut sorted = finished;
    sorted.sort_by_key(|(seq, _)| *seq);
    let overflow = sorted.len() - MAX_RETAINED_FINISHED_JOBS;
    for (_, id) in sorted.into_iter().take(overflow) {
        map.remove(&id);
    }
}

/// 输出尾部截取（纯函数，独立可测）：保留最后 `tail_lines` 行。
pub fn tail_lines(output: &str, tail_lines: usize) -> String {
    if tail_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= tail_lines {
        return output.to_string();
    }
    lines[lines.len() - tail_lines..].join("\n")
}

/// 长构建命令启发式（纯函数，独立可测）。
///
/// 用途：模型未显式指定 `wait` 时，把已知会超过默认命令超时的构建类命令**默认转后台**，
/// 从源头避免「撞 120s 被掐断 → 看空输出误判成功」。
pub fn looks_like_long_build(command: &str) -> bool {
    let lower = command.to_lowercase();
    // 先排除明显只读/快速的子命令（cargo check 也慢，故不排除；但 `cargo --version` 之类要排除）
    const LONG_MARKERS: &[&str] = &[
        "cargo build",
        "cargo test",
        "cargo run",
        "cargo check",
        "cargo clippy",
        "tauri build",
        "tauri dev",
        "npm run build",
        "npm run tauri",
        "npm install",
        "npm ci",
        "yarn build",
        "pnpm build",
        "dotnet build",
        "msbuild",
    ];
    LONG_MARKERS.iter().any(|m| lower.contains(m))
}

/// 解析调用方给的等待时长（秒）；缺省返回 None（由调用方套用全局默认）。
pub fn parse_wait_secs(args: &serde_json::Value) -> Option<u64> {
    args.get("wait_secs").and_then(|v| v.as_u64())
}

/// 决定本工具的等待策略（纯函数，独立可测）。
///
/// 优先级：
/// 1. 显式 `background: true` → 后台
/// 2. 显式 `background: false` 或给出 `wait_secs` → 阻塞（时长取 wait_secs）
/// 3. 未显式指定 + 命令命中长构建启发式 → 后台（避免撞超时被掐断）
/// 4. 其余 → 阻塞（默认时长）
pub fn decide_wait_policy(
    args: &serde_json::Value,
    command: &str,
    default_timeout: Duration,
) -> WaitPolicy {
    let explicit_bg = args.get("background").and_then(|v| v.as_bool());
    if explicit_bg == Some(true) {
        return WaitPolicy::Background;
    }
    if let Some(secs) = parse_wait_secs(args) {
        return WaitPolicy::Block(Duration::from_secs(secs.max(1)));
    }
    if explicit_bg == Some(false) {
        return WaitPolicy::Block(default_timeout);
    }
    if looks_like_long_build(command) {
        return WaitPolicy::Background;
    }
    WaitPolicy::Block(default_timeout)
}

/// 拉起一个命令作业。
///
/// `on_partial` 用于把输出行实时回推给前端（保留既有流式体验）。
pub async fn spawn_job(
    registry: Arc<JobRegistry>,
    session_id: &str,
    command: &str,
    cwd: &Path,
    proxy_url: Option<&str>,
    on_partial: Option<Arc<dyn Fn(&str) + Send + Sync>>,
) -> Result<CommandJob, String> {
    let mut cmd = build_command(command);
    if let Some(proxy) = proxy_url {
        apply_proxy_env(&mut cmd, proxy);
    }
    cmd.current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("启动命令失败: {e}"))?;
    let pid = child.id();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();
    #[cfg(windows)]
    if let Some(p) = pid {
        super::command::assign_pid_to_job(p);
    }

    let output = Arc::new(Mutex::new(String::new()));
    let (status_tx, status_rx) = watch::channel(JobStatus::Running);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let job_id = uuid::Uuid::new_v4().to_string();
    let seq = registry.seq.fetch_add(1, Ordering::Relaxed);

    let job = CommandJob {
        id: job_id.clone(),
        session_id: session_id.to_string(),
        command: command.to_string(),
        pid,
        output: output.clone(),
        status: status_rx,
        stop: Arc::new(Mutex::new(Some(stop_tx))),
        started_at: Instant::now(),
        created_seq: seq,
    };

    // 监控任务：行流收集 + 退出/终止判定（独立于调用方的等待，因此超时不会丢输出）
    {
        let output = output.clone();
        let job_id_for_log = job_id.clone();
        let status_tx = status_tx.clone();
        // child_stdout / child_stderr 已在 spawn 之后立即 take，故这里直接移交
        tokio::spawn(async move {
            let mut child = child;
            let stdout_reader = async {
                if let Some(s) = child_stdout {
                    collect_stream(s, output.clone(), on_partial.clone()).await;
                }
            };
            let stderr_reader = async {
                if let Some(s) = child_stderr {
                    collect_stream(s, output.clone(), on_partial.clone()).await;
                }
            };
            let waiter = async {
                tokio::select! {
                    st = child.wait() => st,
                    _ = stop_rx => {
                        if let Some(p) = child.id() { super::command::kill_process_tree(p); }
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "killed"))
                    }
                }
            };
            let (_, res) = tokio::join!(async { tokio::join!(stdout_reader, stderr_reader) }, waiter);
            let st = match res {
                Ok(s) => JobStatus::Exited(s.code().unwrap_or(-1)),
                Err(_) => JobStatus::Killed,
            };
            let _ = status_tx.send(st);
            let _ = job_id_for_log;
        });
    }

    registry.insert(job.clone());
    Ok(job)
}

/// 构造跨平台 shell 命令（与历史行为保持一致：Windows 走 powershell 且强制 UTF-8）。
fn build_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"]);
        c.arg(format!(
            "$OutputEncoding = [Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n\
             $PSDefaultParameterValues = @{{ 'Out-File:Encoding' = 'utf8'; '*:Encoding' = 'utf8' }};\n\
             {command}\n\
             if ($LASTEXITCODE -ne $null) {{ exit $LASTEXITCODE }}"
        ));
        c.creation_flags(super::command::CREATE_NO_WINDOW);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    }
}

/// 代理环境注入（与历史行为一致，含 no_proxy 白名单）。
fn apply_proxy_env(cmd: &mut tokio::process::Command, proxy: &str) {
    let norm = crate::llm::normalize_proxy_url(proxy);
    if norm.is_empty() {
        return;
    }
    for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        cmd.env(k, &norm);
    }
    cmd.env("NO_PROXY", "localhost,127.0.0.1,::1");
    cmd.env("no_proxy", "localhost,127.0.0.1,::1");
}

/// 逐行收集输出到共享缓冲（达上限即停止累积，避免内存失控）。
async fn collect_stream<T>(
    stream: T,
    output: Arc<Mutex<String>>,
    on_partial: Option<Arc<dyn Fn(&str) + Send + Sync>>,
) where
    T: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let reader = tokio::io::BufReader::new(stream);
    let mut lines = reader.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let over = {
            let mut buf = output.lock();
            if buf.len() >= MAX_OUTPUT_BYTES {
                true
            } else {
                use std::fmt::Write;
                let _ = writeln!(buf, "{line}");
                false
            }
        };
        if over {
            break;
        }
        if let Some(cb) = &on_partial {
            cb(&line);
        }
    }
}

/// 生成「作业仍在后台运行」的续取指引（单一来源，避免提示语散落）。
pub fn background_hint(job: &CommandJob, tail: &str) -> String {
    format!(
        "{tail}\n\
         [作业尚未结束] job_id={} 状态={} 已运行={}ms\n\
         该命令已转入后台继续执行（输出不会丢失）。\
         请调用 poll_command(job_id=\"{}\") 获取增量输出与真实退出码，\
         或调用 kill_command(job_id=\"{}\") 终止它。",
        job.id,
        job.status().label(),
        job.elapsed_ms(),
        job.id,
        job.id
    )
}

/// 列出工作区可读的作业摘要（`list_command_jobs` 工具的渲染体）。
pub fn render_job_table(jobs: &[CommandJob]) -> String {
    if jobs.is_empty() {
        return "当前没有记录任何命令作业。".to_string();
    }
    let mut s = String::from("job_id | 状态 | 已运行(ms) | 命令\n");
    for j in jobs {
        s.push_str(&format!(
            "{} | {} | {} | {}\n",
            j.id,
            j.status().label(),
            j.elapsed_ms(),
            first_line(&j.command)
        ));
    }
    s
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(80).collect()
}

/// 便于工具层复用的 workspace 路径解析（保持与 `tools::helpers::resolve` 同源语义）。
pub fn resolve_cwd(workspace: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(c) => {
            let p = Path::new(c);
            if p.is_absolute() { p.to_path_buf() } else { workspace.join(p) }
        }
        None => workspace.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tail_lines_keeps_last_n() {
        let out = (1..=10).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(tail_lines(&out, 3), "line8\nline9\nline10");
        assert_eq!(tail_lines(&out, 100), out);
        assert_eq!(tail_lines(&out, 0), "");
    }

    #[test]
    fn long_build_heuristic_matches_real_offenders() {
        // 实证：这 4 条都是撞满 120s 的构建命令
        assert!(looks_like_long_build("cd F:\\x; $env:CARGO_BUILD_JOBS=1; cargo build -p hd-host --features gui"));
        assert!(looks_like_long_build("cargo test --all"));
        assert!(looks_like_long_build("npm run build"));
        assert!(looks_like_long_build("cargo tauri build"));
        // 快速命令不应被误判为长构建
        assert!(!looks_like_long_build("git status"));
        assert!(!looks_like_long_build("dir src"));
        assert!(!looks_like_long_build("cargo --version"));
    }

    #[test]
    fn explicit_background_wins() {
        let args = json!({"command": "cargo build", "background": true});
        assert_eq!(
            decide_wait_policy(&args, "cargo build", Duration::from_secs(120)),
            WaitPolicy::Background
        );
    }

    #[test]
    fn explicit_wait_secs_forces_block_with_that_duration() {
        let args = json!({"command": "cargo build", "wait_secs": 5});
        assert_eq!(
            decide_wait_policy(&args, "cargo build", Duration::from_secs(120)),
            WaitPolicy::Block(Duration::from_secs(5))
        );
    }

    #[test]
    fn unspecified_long_build_defaults_to_background() {
        let args = json!({"command": "cargo build -p hd-host --features gui"});
        assert_eq!(
            decide_wait_policy(&args, "cargo build -p hd-host --features gui", Duration::from_secs(120)),
            WaitPolicy::Background
        );
    }

    #[test]
    fn unspecified_fast_command_defaults_to_block() {
        let args = json!({"command": "git status"});
        assert_eq!(
            decide_wait_policy(&args, "git status", Duration::from_secs(120)),
            WaitPolicy::Block(Duration::from_secs(120))
        );
    }

    #[test]
    fn explicit_false_background_forces_block_even_for_long_build() {
        let args = json!({"command": "cargo build", "background": false});
        assert_eq!(
            decide_wait_policy(&args, "cargo build", Duration::from_secs(120)),
            WaitPolicy::Block(Duration::from_secs(120))
        );
    }

    #[test]
    fn job_status_terminal_classification() {
        assert!(!JobStatus::Running.is_terminal());
        assert!(JobStatus::Exited(0).is_terminal());
        assert!(JobStatus::TimedOut.is_terminal());
        assert!(JobStatus::Killed.is_terminal());
        assert!(JobStatus::SpawnFailed.is_terminal());
    }

    #[test]
    fn resolve_cwd_is_workspace_relative() {
        let ws = Path::new("F:\\ws");
        assert_eq!(resolve_cwd(ws, None), ws.to_path_buf());
        assert_eq!(resolve_cwd(ws, Some("sub")), ws.join("sub"));
        assert_eq!(resolve_cwd(ws, Some("F:\\abs")), PathBuf::from("F:\\abs"));
    }
}
