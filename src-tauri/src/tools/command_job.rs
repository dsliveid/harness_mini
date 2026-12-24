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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// 单条命令输出的收集上限（超出后停止**累积**，但继续读取丢弃，避免单条命令吃光内存）
const MAX_OUTPUT_BYTES: usize = 512 * 1024;
/// 注册表内最多保留的已结束作业数（超出后按创建顺序淘汰最老的已结束作业）
const MAX_RETAINED_FINISHED_JOBS: usize = 32;

/// 子进程退出后，等待 stdout/stderr 读到 EOF 的**宽限时长**（毫秒）。
///
/// 【为什么必须有这个宽限 —— 「进程早没了，wait_command 却一直等」的第一成因】
/// 终态广播排在 drain 之后（串行不变式，见 `spawn_job`），而 stdout/stderr 读到 EOF
/// 的前提是**所有**持有管道写端的进程都关闭了它。子进程派生的孙进程常会继承写端：
/// `start ...`、`Start-Process`、`npx/npm` 派生出的 node、`cargo run` 拉起的常驻服务等。
/// 此时子进程早已退出、任务管理器里看不到它，但写端仍被孙进程持有 →
/// reader 永不 EOF → drain 永久阻塞 → **终态永不广播** →
/// `wait_command` 阻塞满整个等待预算（默认 600s）后才报「仍在运行」。
///
/// 因此 drain 必须带上限：超限即认输、照常广播终态，并置 `diag.pipe_stalled` 如实告知
/// 「输出可能不完整」，而不是让调用方白等。
pub const DRAIN_GRACE_MS: u64 = 2000;

/// 连续多少次 500ms 探测到「进程已消失」才主动收敛终态（毫秒 tick × 次数）。
///
/// 取 3 次（约 1.5s）作为「进程确已退出」的置信门槛：
/// - 正常路径下进程退出 → 管道关闭 → drain 结束（毫秒级），根本走不到这里；
/// - 走到的都是 drain 被卡住的病态场景，1.5s 的确认延迟可换来「绝不误判提前返回」。
pub const PID_VANISH_CONFIRM_TICKS: u32 = 3;

/// 「输出停滞」判定阈值（秒）：进程仍存活，但连续这么久没有任何新输出。
///
/// 【为什么需要它 —— 命令卡死的第二形态，与 pipe_stalled 完全不同】
/// `pipe_stalled` 处理的是「进程已死、管道被孙进程占住」；
/// 但真正让用户崩溃的是另一种：**进程活着、CPU 却几乎不增长、输出也停了**。
/// 实证案例：`cargo test` 跑一次后永不返回，2 个进程（cargo / 测试二进制）都存活，
/// CPU 累积值在 10 秒内增量为 0 —— 典型阻塞等待（锁、IO、COM）。
/// 旧实现只看 PID 是否存活，因此这种情况只能傻等到 deadline，
/// 返回一句「仍在运行」，对排查毫无帮助。
///
/// 取值 120s：编译/测试类命令偶有长间隙（链接、跑大测试），阈值太小会误报；
/// 120s 无任何一行输出已足够说明「不正常」。
pub const OUTPUT_STALL_THRESHOLD_SECS: u64 = 120;

/// 判定「CPU 没有实质进展」的使用率上限（百分比）。
///
/// 【为什么不能要求 CPU 增量绝对为 0】（实测教训）
/// 最初用「两次采样 CPU 差值 == 0」判定死等，但实测 `ping -n 60 127.0.0.1`
/// 在 1.5 秒内仍消耗了 15ms CPU（每秒发包的内核活动）。
/// 真实卡死场景同理：进程常有心跳、定时器、日志轮转等微小活动，
/// 绝对零增长几乎不出现，用 `== 0` 会大量漏报。
///
/// 因此改用**使用率**：`Δcpu / Δwall < 1%` 即认定「不是在算，而是在等」。
/// 这个判据对「真在编译/测试」是安全的：那种场景 CPU 使用率通常 > 30%。
pub const STALL_CPU_USAGE_PERCENT: u64 = 1;

/// CPU 使用率的采样窗口（毫秒）。
///
/// 两次采样间隔太短时，`Δcpu/Δwall` 会被取整误差主导（1ms/1ms 算成 100%）。
/// 取 2s：既能与 500ms 的等待 tick 兼容（4 个 tick 成一次判定），
/// 也不会让停滞判定拖太久。
pub const STALL_CPU_SAMPLE_WINDOW_MS: u64 = 2000;

/// 作业诊断标志：供返回体**如实告知**「输出可能不完整」的具体原因。
#[derive(Default)]
pub struct JobDiagnostics {
    /// 累积输出已达 `MAX_OUTPUT_BYTES`，后续输出被读取后丢弃
    pub output_truncated: AtomicBool,
    /// 子进程已退出/被终止，但其派生的孙进程仍持有管道写端，EOF 在宽限内未到达
    pub pipe_stalled: AtomicBool,
    /// 进程仍存活但已长时间无任何新输出（卡死嫌疑），值为「无输出累计毫秒数」
    pub output_stalled_ms: AtomicU64,
}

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

/// 终止意图：决定作业终态是 `Killed`（用户）还是 `TimedOut`（等待超时）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopKind {
    /// 用户/调用方显式终止（kill_command、控制台手动关闭）
    User,
    /// 等待预算耗尽后由服务端主动终止
    Timeout,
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
    /// 终止意图（None = 尚未请求终止）；供监控任务判定终态类别
    stop_kind: Arc<Mutex<Option<StopKind>>>,
    /// 诊断标志（输出截断 / 管道滞留 / 输出停滞）
    diag: Arc<JobDiagnostics>,
    /// 最后一次收到输出的时刻（用于判定「进程活着但不再输出」）
    last_output_at: Arc<Mutex<Instant>>,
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
    ///
    /// 语义收紧：终止动作必须**声明意图**（用户终止 or 超时终止），
    /// 否则监控任务无法区分终态该记为 `Killed` 还是 `TimedOut`
    /// （历史缺陷：TerminateProcess 的退出码常为 1，被一律当成 `Exited(1)`，超时伪装成正常退出）。
    pub fn request_kill(&self, kind: StopKind) {
        let mut guard = self.stop_kind.lock();
        if guard.is_none() {
            *guard = Some(kind);
        }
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

    /// 等待作业进入终态，或等到 `max_wait` 耗尽——**仅在终态/超时退出**，绝不因"有新输出"提前返回。
    ///
    /// 这是本方案的等待核心，结构**刻意对齐 `wait_subagents_tool`**（那个已验证长期稳定）：
    /// - 服务端自己 500ms 自旋，模型只调用一次即可覆盖整段等待；
    /// - 退出条件只有两个：终态 / 超时。**与命令产出多少行输出完全解耦**。
    ///
    /// 历史缺陷（已修）：旧实现把「有新输出（len > since_offset）」也作为退出条件，
    /// 而编译型命令是持续输出的，于是每次 200ms 就返回一次 —— 长轮询名存实亡，
    /// 效果退化为短轮询（会话 08f0f459 中 9 次 poll 全部 waited_ms=0）。
    ///
    /// 返回体的 `waited_ms` 为本次真实阻塞时长，便于调用方与审计判断是否真的等住了。
    ///
    /// 兜底收敛（本次新增）：等待期间每 500ms 顺带探测一次 PID 是否仍存活。
    /// 若连续 `PID_VANISH_CONFIRM_TICKS` 次确认进程已消失、却迟迟没收到终态，
    /// 说明卡点是「孙进程持有管道写端导致 drain 不结束」，此处主动收敛并标记
    /// `resolved_by_pid_probe = true`，避免调用方白等满整个预算。
    ///
    /// 返回体的 `waited_ms` 为本次真实阻塞时长，便于调用方与审计判断是否真的等住了。
    pub async fn wait_until_terminal(&self, max_wait: Duration) -> PollOutcome {
        let started = Instant::now();
        let deadline = started + max_wait;
        let mut rx = self.status.clone();
        // PID 消失的连续确认计数（仅在「进程已不可见但无终态」时才累加）
        let mut vanish_ticks: u32 = 0;
        // 停滞判定的 CPU 基线：(采样的时刻, 累积 CPU 毫秒)
        let mut stall_cpu_baseline: Option<(Instant, u64)> = None;
        let mut stall_reported = false;
        // 最近一次算出的 CPU 使用率（百分比），随停滞报告一起带出
        let mut last_usage_pct: Option<u64> = None;
        loop {
            let status = *rx.borrow();
            if status.is_terminal() {
                return PollOutcome {
                    status,
                    output_len: self.output_len(),
                    waited_ms: started.elapsed().as_millis() as u64,
                    timed_out: false,
                    resolved_by_pid_probe: false,
                    stall: None,
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return PollOutcome {
                    status: JobStatus::TimedOut,
                    output_len: self.output_len(),
                    waited_ms: started.elapsed().as_millis() as u64,
                    timed_out: true,
                    resolved_by_pid_probe: false,
                    // 超时返回时若同时处于停滞，把停滞证据一并带出（这是排查卡死的关键）
                    stall: self.build_stall_report_with(stall_reported, last_usage_pct),
                };
            }
            // 500ms 自旋（与 wait_subagents 同频），不作死等，保证能及时感知终态
            let tick = remaining.min(Duration::from_millis(500));
            match tokio::time::timeout(tick, rx.changed()).await {
                Ok(Ok(())) => {
                    vanish_ticks = 0;
                    continue;
                }
                Ok(Err(_)) => {
                    // 状态通道关闭：以当前状态收敛返回，避免死等
                    let st = self.status();
                    return PollOutcome {
                        status: st,
                        output_len: self.output_len(),
                        waited_ms: started.elapsed().as_millis() as u64,
                        timed_out: !st.is_terminal(),
                        resolved_by_pid_probe: false,
                        stall: None,
                    };
                }
                Err(_) => {
                    // 本次 tick 内状态未变：顺带做一次 PID 存活探测
                    if let Some(pid) = self.pid {
                        if super::command::is_process_alive(pid) {
                            vanish_ticks = 0;
                            // 进程存活但已长时间无输出 → 采集 CPU 使用率作为「真计算 vs 死等」的证据。
                            if !stall_reported && self.output_stalled() {
                                self.refresh_stall_diag();
                                if let Some(cpu) = super::command::sample_process_cpu_ms(pid) {
                                    let now = Instant::now();
                                    match stall_cpu_baseline {
                                        None => {
                                            // 首 tick 记基线，下一 tick 再算使用率
                                            stall_cpu_baseline = Some((now, cpu));
                                        }
                                        Some((base_at, base_cpu)) => {
                                            let wall_ms =
                                                now.duration_since(base_at).as_millis() as u64;
                                            let delta = cpu.saturating_sub(base_cpu);
                                            // 采样窗口太短则使用率不可信，先累积
                                            if wall_ms >= STALL_CPU_SAMPLE_WINDOW_MS {
                                                let pct = if wall_ms > 0 {
                                                    (delta * 100 / wall_ms).min(100)
                                                } else {
                                                    100
                                                };
                                                last_usage_pct = Some(pct);
                                                if pct < STALL_CPU_USAGE_PERCENT {
                                                    // CPU 使用率极低 + 无输出 ⇒ 判定死等，立刻收敛返回，
                                                    // 不再傻等满 deadline（这正是 cargo test 卡死的形态）
                                                    stall_reported = true;
                                                    return PollOutcome {
                                                        status: JobStatus::Running,
                                                        output_len: self.output_len(),
                                                        waited_ms: started.elapsed().as_millis() as u64,
                                                        timed_out: false,
                                                        resolved_by_pid_probe: false,
                                                        stall: self.build_stall_report_with(true, Some(pct)),
                                                    };
                                                }
                                                // CPU 有实质使用 ⇒ 确实在干活，刷新基线继续等
                                                stall_cpu_baseline = Some((now, cpu));
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            vanish_ticks += 1;
                            if vanish_ticks >= PID_VANISH_CONFIRM_TICKS {
                                // 进程确已消失但终态未到：判定为管道滞留，主动收敛
                                self.diag.pipe_stalled.store(true, Ordering::Relaxed);
                                return PollOutcome {
                                    status: JobStatus::Exited(-1),
                                    output_len: self.output_len(),
                                    waited_ms: started.elapsed().as_millis() as u64,
                                    timed_out: false,
                                    resolved_by_pid_probe: true,
                                    stall: None,
                                };
                            }
                        }
                    } else {
                        vanish_ticks = 0;
                    }
                    continue;
                }
            }
        }
    }

    /// 构造停滞诊断报告（`None` 表示未停滞），可显式传入已算好的 CPU 使用率。
    ///
    /// 报告内容是**可直接粘贴进 issue 的证据**：PID、存活状态、CPU 累积与使用率、静默时长，
    /// 并给出「CPU 使用率极低 ⇒ 死等」的判定依据，而不是让用户面对一句「仍在运行」猜谜。
    fn build_stall_report_with(&self, forced: bool, usage_pct: Option<u64>) -> Option<StallReport> {
        if !forced && !self.output_stalled() {
            return None;
        }
        let pid = self.pid?;
        let cpu_ms = super::command::sample_process_cpu_ms(pid);
        Some(StallReport {
            pid,
            silence_ms: self.silence_ms(),
            threshold_ms: OUTPUT_STALL_THRESHOLD_SECS * 1000,
            cpu_ms,
            cpu_usage_percent: usage_pct,
        })
    }

    /// 输出是否已因超过上限而被截断（后续输出被读取后丢弃）。
    pub fn output_truncated(&self) -> bool {
        self.diag.output_truncated.load(Ordering::Relaxed)
    }

    /// 是否发生过「进程已退出但管道未关闭」的滞留（输出可能不完整）。
    pub fn pipe_stalled(&self) -> bool {
        self.diag.pipe_stalled.load(Ordering::Relaxed)
    }

    /// 当前「已有多久没有新输出」（毫秒）。
    pub fn silence_ms(&self) -> u64 {
        self.last_output_at.lock().elapsed().as_millis() as u64
    }

    /// 是否判定为「进程仍存活但长时间无输出」（卡死嫌疑）。
    ///
    /// 与 [`Self::pipe_stalled`] 的区别：那个是「进程已死、管道滞留」；
    /// 这个是「进程活着但没动静」，两者成因与处置完全不同。
    pub fn output_stalled(&self) -> bool {
        self.status() == JobStatus::Running
            && self.silence_ms() >= OUTPUT_STALL_THRESHOLD_SECS * 1000
    }

    /// 刷新停滞诊断值（在等待循环的每个 tick 调用，保持 `output_stalled_ms` 与真实时间同步）。
    pub fn refresh_stall_diag(&self) {
        if self.status() == JobStatus::Running {
            self.diag
                .output_stalled_ms
                .store(self.silence_ms(), Ordering::Relaxed);
        }
    }

    /// 停滞诊断值的当前快照（毫秒；0 表示未标记）。
    pub fn stall_diag_ms(&self) -> u64 {
        self.diag.output_stalled_ms.load(Ordering::Relaxed)
    }

    /// 当前累积输出的字节长度（用于判断「是否有新内容」）。
    pub fn output_len(&self) -> usize {
        self.output.lock().len()
    }
}

/// 停滞诊断报告：进程活着但长时间无输出时的可复制证据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallReport {
    /// 被观测的进程 PID
    pub pid: u32,
    /// 已静默时长（毫秒）
    pub silence_ms: u64,
    /// 判定阈值（毫秒），便于读者判断严重程度
    pub threshold_ms: u64,
    /// 累积 CPU 时间（毫秒）；`None` 表示无法采样
    pub cpu_ms: Option<u64>,
    /// 采样窗口内的 CPU 使用率（百分比，0~100）；`None` 表示无法计算
    pub cpu_usage_percent: Option<u64>,
}

impl StallReport {
    /// 生成面向模型/用户的中文诊断说明。
    ///
    /// 这一段存在的唯一目的：**把「卡住了」变成「卡在哪、是不是真在算」**。
    /// 没有它，调用方只能看到一句「仍在运行」，除了继续空等什么也做不了。
    pub fn describe(&self) -> String {
        let cpu = match (self.cpu_ms, self.cpu_usage_percent) {
            (Some(ms), Some(pct)) => format!(
                "采样窗口内累积 CPU {ms}ms、使用率 {pct}%（低于 {}% 判为「不是在算」）",
                STALL_CPU_USAGE_PERCENT
            ),
            (Some(ms), None) => format!("累积 CPU {ms}ms（未取得使用率）"),
            _ => "CPU 时间无法采样（可能权限不足）".to_string(),
        };
        format!(
            "[命令停滞诊断] pid={} 已静默={}ms（阈值 {}ms），{}\n\
             判定：进程**仍存活**但长时间无任何输出，且 CPU 使用率极低 —— 属于「不是算不动，而是等不到」，\
             典型成因为死锁、锁竞争（数据库/文件锁）、交互式等待输入或 COM/IO 阻塞。\n\
             建议：\n\
             1) 先用 list_command_jobs 确认该作业确实还在；\n\
             2) 若确认无进展，用 kill_command(job_id) 定向终止（精确 PID，勿按进程名通配）；\n\
             3) 若是测试类命令卡死，可改用 `-- --test-threads=1` 对比，即可区分「并发竞态」与「单点阻塞」；\n\
             4) 排查并发资源冲突：同机残留实例常共用同名 SQLite（WAL 模式）或 .instance_lock，会互相锁等待。",
            self.pid,
            self.silence_ms,
            self.threshold_ms,
            cpu
        )
    }
}

/// 等待结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollOutcome {
    pub status: JobStatus,
    pub output_len: usize,
    /// 本次阻塞时长（毫秒）；0 表示「一问就有结果，未等待」
    pub waited_ms: u64,
    /// 是否因**等待预算耗尽**而返回（true 表示作业可能仍在后台运行）
    pub timed_out: bool,
    /// 是否由「PID 存活探测兜底」收敛（进程已消失但管道滞留，输出可能不完整）
    pub resolved_by_pid_probe: bool,
    /// 停滞证据（`Some` 表示「进程活着但不动了」，这是排查卡死的核心信息）
    pub stall: Option<StallReport>,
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
                    // 会话被停止时终止其残留作业，意图归属「用户终止」
                    job.request_kill(StopKind::User);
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

/// 等待命令结束的默认预算（秒），与 `wait_subagents` 的默认值对齐（同频 500ms 自旋）。
pub const DEFAULT_WAIT_SECS: u64 = 600;
/// 等待预算下限（秒）。
pub const MIN_WAIT_SECS: u64 = 5;
/// 等待预算上限（秒），与 `wait_subagents` 的 clamp 上限一致。
pub const MAX_WAIT_SECS: u64 = 3600;

/// 解析并钳制 `wait_command` 的等待预算（纯函数，独立可测）。
///
/// 与旧 `clamp_wait_secs` 的关键差别：
/// - 旧版把下限设成 15s，是为了压制"短轮询"这个病态行为；
/// - 新版**根本不再有短间隔轮询概念**（工具自身只在终态/超时返回），
///   因此下限回到 `wait_subagents` 的 5s，语义是"最小有效等待"，而不是"最小轮询间隔"。
pub fn resolve_wait_timeout(args: &serde_json::Value) -> u64 {
    let raw = args
        .get("timeout_secs")
        .or_else(|| args.get("wait_secs"))
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_WAIT_SECS);
    raw.clamp(MIN_WAIT_SECS, MAX_WAIT_SECS)
}

/// 解析调用方给的等待时长（秒）；缺省返回 None（由调用方套用全局默认）。
pub fn parse_wait_secs(args: &serde_json::Value) -> Option<u64> {
    args.get("timeout_secs")
        .or_else(|| args.get("wait_secs"))
        .and_then(|v| v.as_u64())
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
    let stop_kind: Arc<Mutex<Option<StopKind>>> = Arc::new(Mutex::new(None));
    let diag: Arc<JobDiagnostics> = Arc::new(JobDiagnostics::default());
    let job_id = uuid::Uuid::new_v4().to_string();
    let seq = registry.seq.fetch_add(1, Ordering::Relaxed);
    // 最后一次输出时刻：初始为「刚启动」，用于判定「进程活着但不再输出」
    let last_output_at: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));

    // 两路输出读取器：**必须立刻 spawn 成独立任务开始运行**。
    //
    // 历史缺陷（本次修复）：旧实现把 reader 包进 `async move { ... }` 块，而该 future 直到
    // monitor 任务里 `drain.await` 才被**首次 poll**（select! 的另一个分支不 poll 它）。
    // 后果有二：
    //  ① 从 spawn 到首次 poll 之间没有任何人读管道 → `output` 缓冲恒为空，
    //     运行期 `wait_command` / `kill_command` 回显永远是「共 0 行」；
    //  ② 子进程输出超过 OS 管道缓冲区（约 4~64KB）即被写阻塞，而它的退出又排在写完之后
    //     → 双方互等，命令永久挂死（实测 `1..8000` 输出 47s 仍零进展，只能强杀）。
    let stdout_task = {
        let output = output.clone();
        let cb = on_partial.clone();
        let diag = Arc::clone(&diag);
        let last_out = Arc::clone(&last_output_at);
        tokio::spawn(async move {
            if let Some(s) = child_stdout {
                collect_stream(s, output, cb, diag, last_out).await;
            }
        })
    };
    let stderr_task = {
        let output = output.clone();
        let cb = on_partial.clone();
        let diag = Arc::clone(&diag);
        let last_out = Arc::clone(&last_output_at);
        tokio::spawn(async move {
            if let Some(s) = child_stderr {
                collect_stream(s, output, cb, diag, last_out).await;
            }
        })
    };

    let job = CommandJob {
        id: job_id.clone(),
        session_id: session_id.to_string(),
        command: command.to_string(),
        pid,
        output: output.clone(),
        status: status_rx,
        stop: Arc::new(Mutex::new(Some(stop_tx))),
        stop_kind: Arc::clone(&stop_kind),
        diag: Arc::clone(&diag),
        last_output_at: Arc::clone(&last_output_at),
        started_at: Instant::now(),
        created_seq: seq,
    };

    // 监控任务：**严格串行**地收集输出 → 取退出码 → 广播终态。
    //
    // 【串行不变式 · 本模块的地基】
    // 顺序必须是：先 join 读完 stdout/stderr（读到 EOF）→ 再 child.wait() → 最后 status_tx.send。
    // 因为 stdout/stderr 读到 EOF 本身就意味着子进程已关闭管道，此时所有行都已写入 output 缓冲。
    // 于是可以保证：**任何观察到终态的调用方，读到的 output_snapshot() 必然是完整的**。
    //
    // 历史缺陷（已修）：旧实现用 `tokio::select!` 让"等待退出"与"收集输出"并发，
    // 收集任务先返回时输出尚未写完，导致结果只剩一个 `[exit code]`（会话 08f0f459 有 3 例）。
    //
    // 【本次修复 · 串行不变式的唯一漏洞：drain 可能永不结束】
    // 旧实现把 `drain.await` 写成了**无上限**的等待，注释只论证了「强杀后管道会关闭」，
    // 而正常退出路径完全没有兜底。若子进程派生的孙进程继承了 stdout/stderr 写端
    // （`start ...` / `Start-Process` / `npx` 派生的 node / `cargo run` 拉起的常驻服务等），
    // 则子进程已退出、任务管理器里早已看不到它，但写端仍被孙进程持有 → reader 永不 EOF
    // → drain 永久阻塞 → **终态永不广播** → `wait_command` 白等满整个预算（默认 600s）。
    // 修法：drain 加 `DRAIN_GRACE_MS` 宽限，超限即认输——abort 两个 reader、
    // 置 `diag.pipe_stalled`，然后**照常广播终态**。宁可标注「输出可能不完整」，
    // 也绝不让调用方为一个已经退出的进程干等。
    {
        let status_tx = status_tx.clone();
        // 记录"是谁把它终止的"，用于区分 Killed（用户）与 TimedOut（等待超时）
        let stop_kind = Arc::clone(&stop_kind);
        let diag = Arc::clone(&diag);
        // abort 句柄必须在 reader 的 JoinHandle 被 move 进 drain 之前取出，
        // 否则宽限超时后无法取消仍挂死在 `next_line().await` 上的读取任务。
        let stdout_abort = stdout_task.abort_handle();
        let stderr_abort = stderr_task.abort_handle();
        tokio::spawn(async move {
            let mut child = child;

            // ① 先把两路输出读干净（EOF 即进程已关闭管道）
            //    注意：读取器已在 spawn_job 里作为独立任务启动，这里只需 await 它们的句柄。
            //    （不能把 reader 包成 future 留到这里才首次 poll，否则 spawn 到首次 poll 之间
            //     无人读管道，会导致输出缓冲恒空 + 子进程写满管道后永久挂死。）
            let drain = async {
                let _ = stdout_task.await;
                let _ = stderr_task.await;
            };

            // ② 等待退出，同时允许外部强杀信号打断
            let mut killed = false;
            let exit_status = tokio::select! {
                st = child.wait() => Some(st),
                _ = stop_rx => {
                    killed = true;
                    if let Some(p) = child.id() {
                        super::command::kill_process_tree(p);
                    }
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    None
                }
            };

            // ③ 收尾：读尽剩余输出，但**带宽限上限**（见上方注释）
            match tokio::time::timeout(Duration::from_millis(DRAIN_GRACE_MS), drain).await {
                Ok(_) => {}
                Err(_) => {
                    // 进程已退出/被终止，但孙进程仍持有管道写端，EOF 在宽限内未到达
                    diag.pipe_stalled.store(true, Ordering::Relaxed);
                    stdout_abort.abort();
                    stderr_abort.abort();
                }
            }

            // ④ 判定终态：区分超时 / 用户终止 / 正常退出
            let st = if killed {
                match stop_kind.lock().take() {
                    Some(StopKind::Timeout) => JobStatus::TimedOut,
                    _ => JobStatus::Killed,
                }
            } else {
                match exit_status {
                    Some(Ok(s)) => JobStatus::Exited(s.code().unwrap_or(-1)),
                    Some(Err(_)) => JobStatus::Killed,
                    None => JobStatus::Killed,
                }
            };

            // ⑤ 最后一步才广播终态（保证不变式）
            let _ = status_tx.send(st);
        });
    }

    registry.insert(job.clone());
    Ok(job)
}

/// 构造跨平台 shell 命令（Windows 走 PowerShell 并强制 UTF-8 输出）。
///
/// 【退出码采集的可靠性修复】
/// 旧实现把脚本作为 `-Command` 的**普通字符串参数**传入，其中包含 `$LASTEXITCODE`。
/// 若本进程是由 bash/msys 之类的外层 shell 拉起的，`$LASTEXITCODE` 会在**到达 PowerShell 之前**
/// 就被外层 shell 展开成空字符串，脚本因此变成 `if ( -ne )` 这种语法错误 ——
/// **命令根本没执行，退出码恒为 1**，而模型会把它当成"命令失败"。
///
/// 现改为 `-EncodedCommand`：把整段脚本 base64(UTF-16LE) 编码后传入，
/// PowerShell 收到的是不含任何 shell 元字符的纯 ASCII，
/// 外层 shell 完全无法展开其中的 `$变量`，退出码与 `$_` 等语法都能正确到达。
fn build_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let script = build_powershell_script(command);

        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand"]);
        c.arg(encode_powershell_command(&script));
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

/// 构造交给 PowerShell `-EncodedCommand` 执行的完整脚本（纯函数，独立可测）。
///
/// ## 三条关键设计（每一条都对应一次踩坑）
///
/// ### ① 用 `2>&1` 把错误流并入管道并转成纯文本（抑制 CLIXML）
/// `-EncodedCommand` + `-NonInteractive` 模式下，PowerShell 会把 **stderr** 序列化为
/// CLIXML（`#< CLIXML ... <Objs Version="1.1.0.1" ...>`），中文报错被 `_x000D__x000A_` 转义包住，
/// 模型读到大量 XML 噪声（会话 b3976c96 实证）。
///
/// 实测结论：**`trap` 捕获不了 `Get-Item` 这类非终止性错误**，也不能靠
/// `[Console]::Error.WriteLine` 绕开（它写入的正是被序列化的 stderr）。
/// 唯一可靠做法是把整个命令块 `2>&1` 重定向进管道，并用 `ForEach-Object { $_.ToString() }`
/// 把错误对象降级为单行纯文本，再由 stdout 统一输出。
///
/// ### ② 用 `$Error.Count` 差值判断失败，而不是 `$?`
/// `$?` 只反映**紧邻的上一条语句**是否成功。若用户命令末尾是 `Write-Output`（正常成功），
/// 那么即使中间 `Get-Item` 报错，`$?` 仍为 True，最终会 `exit 0` ——
/// 表现为「命令明明失败了却报成功」（会话 b3976c96 实证）。
///
/// ### ③ 外部命令退出码优先
/// 若用户命令调用了外部 exe（cargo/go/npm 等），`$LASTEXITCODE` 才是权威结论，
/// 优先级高于 `$Error.Count`（构建输出 warning 时 `$Error.Count` 可能增长，
/// 但进程本身成功，此时必须以退出码为准）。
pub fn build_powershell_script(command: &str) -> String {
    format!(
        "$ErrorActionPreference = 'Continue'\n\
         $ErrorView = 'ConciseView'\n\
         $OutputEncoding = [Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n\
         $PSDefaultParameterValues = @{{ 'Out-File:Encoding' = 'utf8'; '*:Encoding' = 'utf8' }}\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         $__errBefore = $Error.Count\n\
         $__exitCode = $null\n\
         $__lines = & {{\n\
         {command}\n\
         }} 2>&1 | ForEach-Object {{ $_.ToString() }}\n\
         $__lines | ForEach-Object {{ Write-Output $_ }}\n\
         if ($null -ne $LASTEXITCODE) {{ $__exitCode = $LASTEXITCODE }}\n\
         $__errDelta = $Error.Count - $__errBefore\n\
         if ($null -ne $__exitCode) {{ exit $__exitCode }}\n\
         if ($__errDelta -gt 0) {{ exit 1 }}\n\
         exit 0"
    )
}

/// 把 PowerShell 脚本编码为 `-EncodedCommand` 所需的 base64(UTF-16LE)（纯函数，独立可测）。
///
/// 这是规避外层 shell 预展开 `$变量` 的关键：编码后的字符串只含 ASCII 字符，
/// 不含 `$`、引号、`;`、`|` 等任何元字符，外层 shell 无从下手。
pub fn encode_powershell_command(script: &str) -> String {
    // 11 = UTF-16LE（Windows 代码页形式），符合 PowerShell -EncodedCommand 规范
    let utf16: Vec<u16> = script.encode_utf16().collect();
    let mut bytes = Vec::with_capacity(utf16.len() * 2);
    for unit in utf16 {
        bytes.push((unit & 0xFF) as u8);
        bytes.push((unit >> 8) as u8);
    }
    base64_encode(&bytes)
}

/// 标准 base64 编码（仅用于上面的 EncodedCommand，避免引入额外依赖）。
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let idx0 = (b0 >> 2) & 0x3F;
        let idx1 = ((b0 & 0x03) << 4 | (b1 >> 4)) & 0x3F;
        let idx2 = ((b1 & 0x0F) << 2 | (b2 >> 6)) & 0x3F;
        let idx3 = b2 & 0x3F;
        out.push(TABLE[idx0 as usize] as char);
        out.push(TABLE[idx1 as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[idx2 as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[idx3 as usize] as char } else { '=' });
    }
    out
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

/// 逐行收集输出到共享缓冲（达上限后**停止累积但继续读取丢弃**，避免内存失控与写阻塞死锁）。
///
/// 【为什么不能像旧实现那样 `break` 就走】旧实现在缓冲达 `MAX_OUTPUT_BYTES` 时直接
/// `break` 退出循环并丢弃 reader。此时管道**再也没有人读**，写端（子进程）很快把 OS
/// 管道缓冲（约 4~64KB）填满，`WriteFile` 阻塞 → 子进程永不退出 →
/// `child.wait()` 永不返回 → 作业永久挂死（只能靠超时/kill 收场）。
/// 正确做法是：超限后**照旧把数据从管道里抽干**（只是不写进 buffer），
/// 让写端始终有空间、能正常退出。这样「输出被截断」是**可控的降级**，
/// 而不是「换个位置的死锁」。
async fn collect_stream<T>(
    stream: T,
    output: Arc<Mutex<String>>,
    on_partial: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    diag: Arc<JobDiagnostics>,
    last_output_at: Arc<Mutex<Instant>>,
) where
    T: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let reader = tokio::io::BufReader::new(stream);
    let mut lines = reader.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // 记录输出时刻：这是「进程活着但不再输出」判定的唯一依据
        *last_output_at.lock() = Instant::now();
        let kept = {
            let mut buf = output.lock();
            if buf.len() >= MAX_OUTPUT_BYTES {
                false
            } else {
                use std::fmt::Write;
                let _ = writeln!(buf, "{line}");
                true
            }
        };
        if !kept {
            // 已截断：丢弃本行，但循环继续（继续抽干管道，防写阻塞）
            diag.output_truncated.store(true, Ordering::Relaxed);
            continue;
        }
        if let Some(cb) = &on_partial {
            cb(&line);
        }
    }
}

/// 生成「作业尚未结束」的续取指引（单一来源，避免提示语散落）。
///
/// 语义已随重构更新：指向 `wait_command`（一次调用覆盖整段等待，只在终态/超时返回），
/// 不再要求模型维护 `since_offset` 游标，也不再需要点名"每 2 秒"的短轮询禁令——
/// 因为工具本身已经不可能退化成短轮询。
pub fn background_hint(job: &CommandJob, tail: &str) -> String {
    format!(
        "{tail}\n\
         [作业尚未结束] job_id={} 状态={} 已运行={}ms\n\
         该命令已转入后台继续执行（输出不会丢失，进程未被终止）。\n\
         取结果方式：调用 wait_command(job_id=\"{}\")，它会阻塞等待直到命令结束才返回\
         （默认最多等 {DEFAULT_WAIT_SECS} 秒），一次调用即可覆盖整段等待，无需反复轮询。\n\
         若要中止该作业，调用 kill_command(job_id=\"{}\")。",
        job.id,
        job.status().label(),
        job.elapsed_ms(),
        job.id,
        job.id
    )
}

/// 生成「输出完整性诊断」尾注（单一来源，避免提示语散落）。
///
/// 这条尾注存在的意义是**诚实**：当等待被兜底收敛（PID 存活探测确认进程已消失
/// 但管道滞留）或输出已被截断时，必须明确告知调用方「你看到的输出可能不完整」，
/// 而不是让它以为这份输出就是全部。正常情况下返回空串，不污染返回体。
pub fn diagnostic_note(job: &CommandJob, resolved_by_pid_probe: bool) -> String {
    let mut notes: Vec<&str> = Vec::new();
    if resolved_by_pid_probe || job.pipe_stalled() {
        notes.push(
            "⚠ 该命令的子进程已退出，但它派生的孙进程仍持有输出管道，\
输出流未正常关闭。本次等待已被主动收敛（不再阻塞），\
但末尾输出**可能不完整**（若确有孙进程在后台运行，属正常现象）。",
        );
    }
    if job.output_truncated() {
        notes.push(
            "⚠ 该命令输出已超过 512KB 上限，超出部分被读取后丢弃（管道已抽干，不影响命令正常退出）。\
需要完整日志请重定向到文件后读取。",
        );
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("\n[输出完整性提示]\n{}", notes.join("\n"))
    }
}

/// 生成「停滞诊断」尾注（停滞时为完整证据段，否则空串）。
///
/// 与 [`diagnostic_note`] 的分工：那个讲「输出可能不完整」，这个讲「进程为什么不动了」。
pub fn stall_note(stall: &Option<StallReport>) -> String {
    match stall {
        Some(s) => format!("\n\n{}", s.describe()),
        None => String::new(),
    }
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
    fn wait_timeout_is_clamped_to_floor_and_ceiling() {
        // 下限 5s（对齐 wait_subagents），上限 3600s；缺省 600s。
        assert_eq!(resolve_wait_timeout(&json!({"timeout_secs": 1})), MIN_WAIT_SECS);
        assert_eq!(resolve_wait_timeout(&json!({"timeout_secs": 0})), MIN_WAIT_SECS);
        assert_eq!(resolve_wait_timeout(&json!({})), DEFAULT_WAIT_SECS);
        assert_eq!(resolve_wait_timeout(&json!({"timeout_secs": 99999})), MAX_WAIT_SECS);
        assert_eq!(resolve_wait_timeout(&json!({"timeout_secs": 60})), 60);
        // 兼容旧参数名 wait_secs
        assert_eq!(resolve_wait_timeout(&json!({"wait_secs": 30})), 30);
        assert_eq!(parse_wait_secs(&json!({"wait_secs": 30})), Some(30));
        assert_eq!(parse_wait_secs(&json!({})), None);
    }

    #[test]
    fn background_hint_points_to_wait_command() {
        // 提示语必须指向 wait_command（终态返回语义），且不再出现「轮询/since_offset」这类旧概念
        let job = fake_job_for_hint();
        let hint = background_hint(&job, "(tail)");
        assert!(hint.contains("wait_command"));
        assert!(hint.contains("job_id"));
        assert!(hint.contains("kill_command"));
        assert!(!hint.contains("since_offset"), "不应再要求模型维护增量游标");
        assert!(!hint.contains("每 2 秒"), "不再需要点名短轮询：工具本身只在终态返回");
    }

    /// 构造一个仅用于文案断言的最小作业句柄（不启动真实进程）。
    fn fake_job_for_hint() -> CommandJob {
        let (_tx, rx) = watch::channel(JobStatus::Running);
        CommandJob {
            id: "job-test".to_string(),
            session_id: "s-test".to_string(),
            command: "cargo build".to_string(),
            pid: None,
            output: Arc::new(Mutex::new(String::new())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(Instant::now())),
            started_at: Instant::now(),
            created_seq: 1,
        }
    }

    #[test]
    fn stop_kind_distinguishes_timeout_from_user_kill() {
        // 这是"超时伪装成正常退出"的根治点：必须能区分两种终止意图
        assert_ne!(StopKind::User, StopKind::Timeout);
        assert_eq!(JobStatus::TimedOut.label(), "等待超时（已转后台）");
        assert!(JobStatus::TimedOut.is_terminal());
    }

    #[test]
    fn wait_until_terminal_reports_timeout_flag() {
        // 已处于终态的作业：立即返回且 timed_out=false
        let (tx, rx) = watch::channel(JobStatus::Exited(0));
        let job = CommandJob {
            id: "j".into(),
            session_id: "s".into(),
            command: "echo".into(),
            pid: None,
            output: Arc::new(Mutex::new("hello\n".to_string())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(Instant::now())),
            started_at: Instant::now(),
            created_seq: 0,
        };
        let _ = tx;
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let out = rt.block_on(job.wait_until_terminal(Duration::from_secs(5)));
        assert!(!out.timed_out);
        assert_eq!(out.status, JobStatus::Exited(0));
        assert_eq!(out.output_len, 6);
        assert!(!out.resolved_by_pid_probe, "已处于终态的作业不应走 PID 兜底");
        assert!(out.stall.is_none(), "已结束的作业不应报停滞");
    }

    #[test]
    fn diagnostic_note_is_empty_when_everything_normal() {
        // 正常作业：诊断尾注必须为空串，不得污染返回体
        let job = fake_job_for_hint();
        assert_eq!(diagnostic_note(&job, false), "");
        assert!(!job.output_truncated());
        assert!(!job.pipe_stalled());
    }

    #[test]
    fn diagnostic_note_reports_pipe_stall_and_truncation() {
        // 两种降级都必须如实告知，且互不覆盖
        let job = fake_job_for_hint();
        job.diag.pipe_stalled.store(true, Ordering::Relaxed);
        job.diag.output_truncated.store(true, Ordering::Relaxed);
        let note = diagnostic_note(&job, false);
        assert!(note.contains("输出完整性提示"));
        assert!(note.contains("孙进程"), "必须说明管道滞留的成因");
        assert!(note.contains("512KB"), "必须说明截断上限");
        assert!(job.pipe_stalled() && job.output_truncated());

        // 仅由 PID 探测兜底收敛（diag 未置位）时也应给出滞留提示
        let job2 = fake_job_for_hint();
        assert!(diagnostic_note(&job2, true).contains("孙进程"));
    }

    #[test]
    fn pid_probe_resolves_stalled_job_instead_of_looping_to_deadline() {
        // 核心回归：进程早已退出（用一个必然不存在的 PID 模拟）但终态迟迟不到时，
        // wait_until_terminal 必须在 PID_VANISH_CONFIRM_TICKS 次探测后主动收敛，
        // 而不是傻等到 max_wait 到期（这正是「进程已结束却仍在等」的兜底防线）。
        let (_tx, rx) = watch::channel(JobStatus::Running);
        let job = CommandJob {
            id: "j-stall".into(),
            session_id: "s".into(),
            command: "start something".into(),
            // u32::MAX 不可能是任何存活进程的 PID（Windows PID 远小于此）
            pid: Some(u32::MAX),
            output: Arc::new(Mutex::new("partial\n".to_string())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(Instant::now())),
            started_at: Instant::now(),
            created_seq: 0,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        let out = rt.block_on(job.wait_until_terminal(Duration::from_secs(30)));
        let elapsed = started.elapsed();
        assert!(out.resolved_by_pid_probe, "应由 PID 探测兜底收敛");
        assert!(!out.timed_out, "不应耗尽等待预算");
        assert!(job.pipe_stalled(), "应收敛并置管道滞留标志");
        assert!(
            elapsed < Duration::from_secs(10),
            "必须远早于 30s 预算返回，实际 {elapsed:?}"
        );
    }

    /// 构造一个「进程活着但已静默很久」的作业（PID 用自身进程，保证 alive=true）。
    fn fake_stalled_job() -> CommandJob {
        let (_tx, rx) = watch::channel(JobStatus::Running);
        let mut job = CommandJob {
            id: "j-silent".into(),
            session_id: "s".into(),
            command: "cargo test".into(),
            // 用当前进程 PID：必然存活，且 CPU 采样能成功
            pid: Some(std::process::id()),
            output: Arc::new(Mutex::new("running...\n".to_string())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(Instant::now())),
            started_at: Instant::now(),
            created_seq: 0,
        };
        // 把「最后输出时刻」推回到远超阈值之前，模拟长时间无输出
        *job.last_output_at.lock() =
            Instant::now() - Duration::from_secs(OUTPUT_STALL_THRESHOLD_SECS + 10);
        job
    }

    #[test]
    fn output_stall_is_detected_for_alive_process() {
        // 核心：进程存活 + 长时间无输出 ⇒ 必须判定为停滞
        let job = fake_stalled_job();
        assert!(job.output_stalled(), "存活但静默超阈值应判定停滞");
        assert!(job.silence_ms() >= OUTPUT_STALL_THRESHOLD_SECS * 1000);
    }

    #[test]
    fn output_stall_is_not_reported_when_recent_output() {
        // 刚有输出（静默很短）⇒ 绝不能误报停滞
        let mut job = fake_stalled_job();
        *job.last_output_at.lock() = Instant::now();
        assert!(!job.output_stalled(), "刚有输出不应误报停滞");
        assert!(job.silence_ms() < 1000);
    }

    #[test]
    fn output_stall_is_not_reported_for_terminal_job() {
        // 已结束的作业即便静默很久也不是「卡死」
        let (tx, rx) = watch::channel(JobStatus::Exited(0));
        let job = CommandJob {
            id: "j-done".into(),
            session_id: "s".into(),
            command: "echo".into(),
            pid: Some(std::process::id()),
            output: Arc::new(Mutex::new(String::new())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(
                Instant::now() - Duration::from_secs(OUTPUT_STALL_THRESHOLD_SECS + 10),
            )),
            started_at: Instant::now(),
            created_seq: 0,
        };
        let _ = tx;
        assert!(!job.output_stalled(), "终态作业不应判定停滞");
    }

    #[test]
    fn stall_report_describes_actionable_evidence() {
        // 报告必须给出「可排查的证据」而非一句「卡住了」：
        // 含 PID、静默时长、CPU 说明，以及可执行的处置建议
        let r = StallReport {
            pid: 1234,
            silence_ms: 180_000,
            threshold_ms: OUTPUT_STALL_THRESHOLD_SECS * 1000,
            cpu_ms: Some(29_843),
            cpu_usage_percent: Some(0),
        };
        let d = r.describe();
        assert!(d.contains("pid=1234"), "缺 PID");
        assert!(d.contains("180000"), "缺静默时长");
        assert!(d.contains("29843"), "缺 CPU 累积值");
        assert!(d.contains("0%"), "缺 CPU 使用率");
        assert!(d.contains("kill_command"), "缺可执行处置建议");
        assert!(d.contains("test-threads=1"), "缺并发卡死的对比手法");
    }

    #[test]
    fn stall_note_is_empty_when_no_stall() {
        // 无停滞时不得污染返回体
        assert_eq!(stall_note(&None), "");
        let note = stall_note(&Some(StallReport {
            pid: 1,
            silence_ms: 1,
            threshold_ms: 1,
            cpu_ms: None,
            cpu_usage_percent: None,
        }));
        assert!(note.contains("命令停滞诊断"));
    }

    #[test]
    fn cpu_sampling_works_for_self_process() {
        // CPU 采样是「真计算 vs 死等」的唯一直接证据，必须对本进程可用
        let me = std::process::id();
        assert!(super::super::command::is_process_alive(me));
        let cpu = super::super::command::sample_process_cpu_ms(me);
        assert!(cpu.is_some(), "必须能采样到自身 CPU 时间");
    }

    #[test]
    fn cpu_sampling_returns_none_for_dead_pid() {
        // u32::MAX 不可能是存活进程，必须返回 None 而不是 panic 或 0
        assert!(super::super::command::sample_process_cpu_ms(u32::MAX).is_none());
    }

    #[test]
    fn stall_cpu_usage_threshold_is_sane() {
        // 判据合理性（纯逻辑，不受系统负载影响）：
        // - 阈值必须是「几乎不干活」的量级，否则真死锁会漏报
        // - 又不能是 0，否则心跳/定时器类微小活动会让判据永远不成立
        assert!(
            STALL_CPU_USAGE_PERCENT >= 1 && STALL_CPU_USAGE_PERCENT <= 5,
            "使用率阈值应在 1~5% 之间（当前 {}），0 会漏报、过高会误报",
            STALL_CPU_USAGE_PERCENT
        );
        // 采样窗口必须显著大于等待 tick（500ms），否则取整误差主导结果
        assert!(
            STALL_CPU_SAMPLE_WINDOW_MS >= 4 * 500,
            "采样窗口应 >= 4 个等待 tick（当前 {}ms），否则 Δcpu/Δwall 不可信",
            STALL_CPU_SAMPLE_WINDOW_MS
        );
        // 停滞阈值必须远大于采样窗口，否则刚判定完就没意义
        assert!(OUTPUT_STALL_THRESHOLD_SECS * 1000 > STALL_CPU_SAMPLE_WINDOW_MS * 10);
    }

    #[test]
    fn usage_rate_formula_matches_real_meaning() {
        // 用率换算的可证伪性：满载 ≈ 100%，完全空闲 ≈ 0%
        let calc = |delta_cpu_ms: u64, wall_ms: u64| -> u64 {
            if wall_ms == 0 { 100 } else { (delta_cpu_ms * 100 / wall_ms).min(100) }
        };
        // 2000ms 内用了 2000ms CPU = 满载（单核）
        assert_eq!(calc(2000, 2000), 100);
        // 2000ms 内用了 20ms CPU = 1%（临界）
        assert_eq!(calc(20, 2000), 1);
        // 2000ms 内用了 1999ms CPU ≈ 99%
        assert_eq!(calc(1999, 2000), 99);
        // 真实死等：2000ms 内只用了 1ms
        assert!(calc(1, 2000) < STALL_CPU_USAGE_PERCENT);
    }

    #[test]
    fn demo_real_stall_report_output() {
        // 演示：真实进程 + 真实采样，打印出用户下次会遇到的那段诊断文本
        use std::process::{Command, Stdio};
        let child = Command::new("cmd")
            .args(["/c", "ping -n 20 127.0.0.1 >nul"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("启动演示进程");
        let pid = child.id();

        let (_tx, rx) = watch::channel(JobStatus::Running);
        let job = CommandJob {
            id: "job-demo-1234".into(),
            session_id: "s".into(),
            command: "cargo test --lib".into(),
            pid: Some(pid),
            output: Arc::new(Mutex::new("running 750 tests\n".to_string())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(
                Instant::now() - Duration::from_secs(OUTPUT_STALL_THRESHOLD_SECS + 60),
            )),
            started_at: Instant::now(),
            created_seq: 0,
        };

        // 真实采样 CPU 并算出使用率
        let c1 = super::super::command::sample_process_cpu_ms(pid).unwrap();
        std::thread::sleep(Duration::from_millis(STALL_CPU_SAMPLE_WINDOW_MS));
        let c2 = super::super::command::sample_process_cpu_ms(pid).unwrap();
        let pct = (c2.saturating_sub(c1) * 100 / STALL_CPU_SAMPLE_WINDOW_MS).min(100);

        let report = job.build_stall_report_with(true, Some(pct)).unwrap();
        println!("\n===== 下次命令卡死时，用户将看到 =====\n{}\n=====================================\n", report.describe());

        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 端到端实证：真实启动一个「活着但什么都不做」的进程，
    /// 验证停滞检测能把「进程存活 + 无输出 + CPU 零增长」三者合成一条可用结论。
    ///
    /// 这是对 §「命令卡死也要能排查」的直接验收——不是 mock，是真的起进程。
    #[test]
    fn e2e_real_silent_process_is_detected_as_stalled() {
        use std::process::{Command, Stdio};

        // 起一个永不退出、永不输出的进程。
        // 用 `ping -n 300` 而非 timeout/pause：它有极微小但稳定的内核活动，
        // 恰好能验证判据不会因「绝对零增长」的苛刻要求而漏报。
        let child = Command::new("cmd")
            .args(["/c", "ping -n 300 127.0.0.1 >nul"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("应能启动测试进程");
        let pid = child.id();

        // 构造作业句柄，把「最后输出时刻」推回到远超阈值之前，模拟长时间无输出
        let (_tx, rx) = watch::channel(JobStatus::Running);
        let job = CommandJob {
            id: "e2e-silent".into(),
            session_id: "s".into(),
            command: "ping -n 60 127.0.0.1".into(),
            pid: Some(pid),
            output: Arc::new(Mutex::new(String::new())),
            status: rx,
            stop: Arc::new(Mutex::new(None)),
            stop_kind: Arc::new(Mutex::new(None)),
            diag: Arc::new(JobDiagnostics::default()),
            last_output_at: Arc::new(Mutex::new(
                Instant::now() - Duration::from_secs(OUTPUT_STALL_THRESHOLD_SECS + 5),
            )),
            started_at: Instant::now(),
            created_seq: 0,
        };

        // 1) 进程确实活着
        assert!(super::super::command::is_process_alive(pid), "测试进程应存活");
        // 2) 确实判定为停滞
        assert!(job.output_stalled(), "存活且静默超阈值应判定停滞");

        // 3) CPU 采样必须能真实取得（这是「真计算 vs 死等」判据的数据来源）。
        //    注意：此处**不断言**具体使用率——并行跑测试时系统负载会让 ping 的
        //    占用率波动，断言具体百分比会让测试变脆。判据本身的正确性由
        //    `stall_cpu_usage_threshold_is_sane` 等纯逻辑单测覆盖。
        let c1 = super::super::command::sample_process_cpu_ms(pid).expect("应能采样 CPU");
        std::thread::sleep(Duration::from_millis(300));
        let c2 = super::super::command::sample_process_cpu_ms(pid).expect("应能采样 CPU");
        assert!(c2 >= c1, "CPU 累积时间必须单调不减");

        // 4) 报告能给出完整可排查证据（使用率用注入值，避免时序波动影响断言）
        let report = job.build_stall_report_with(true, Some(0)).expect("应产出停滞报告");
        let desc = report.describe();
        assert!(desc.contains(&pid.to_string()), "报告须含真实 PID");
        assert!(desc.contains("命令停滞诊断"));
        assert!(desc.contains("kill_command"), "须给可执行建议");
        assert!(desc.contains("0%"), "报告须含 CPU 使用率");
        assert_eq!(report.pid, pid, "报告 PID 必须是被观测进程");
        assert!(report.silence_ms >= OUTPUT_STALL_THRESHOLD_SECS * 1000);

        // 清理：精确 PID 终止
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn powershell_encoded_command_is_ascii_and_roundtrips() {
        // 核心：编码结果必须只含 ASCII（不含 $ 等元字符），否则外层 bash 仍会展开
        let script = "Write-Output 'A'; exit 3";
        let enc = encode_powershell_command(script);
        assert!(enc.is_ascii(), "编码结果必须是纯 ASCII");
        assert!(!enc.contains('$'), "编码结果不得含 $（这是被外层 shell 展开的元字符）");
        assert!(!enc.contains('-'), "标准 base64 不含 '-'（不是 urlsafe 变体）");
        assert!(!enc.contains(' '));

        // base64 基本正确性：长度必须是 4 的倍数，且能解码回 UTF-16LE
        assert_eq!(enc.len() % 4, 0);
        // 用已知答案校验：UTF-16LE 的 "A" = 0x41 0x00 -> base64 "QQA="
        assert_eq!(encode_powershell_command("A"), "QQA=");
        // 空脚本 -> 空串
        assert_eq!(encode_powershell_command(""), "");
    }

    #[test]
    fn base64_encode_matches_known_vectors() {
        // RFC 4648 标准向量，证明自实现编码器正确
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn powershell_script_suppresses_clixml_and_forbids_dollar_question() {
        let script = build_powershell_script("Get-Item 'missing'");
        // ① 必须把命令块输出并入管道并降级为纯文本（这是抑制 CLIXML 的唯一可靠手段）
        assert!(script.contains("2>&1"), "必须把 stderr 并入管道，否则会被序列化成 CLIXML");
        assert!(script.contains("ToString()"), "必须把错误对象降级为纯文本");
        assert!(script.contains("ConciseView"), "错误视图必须是单行简洁模式");
        // ② 绝不能用 $? 判断失败：它只反映最后一条语句
        assert!(
            !script.contains("-not $?"),
            "严禁使用 $? 判断失败：末尾是 Write-Output 时会漏判中间的错误"
        );
        // ③ 用 $Error 计数差值判断失败
        assert!(script.contains("$Error.Count"), "必须用 $Error.Count 差值判断失败");
        assert!(script.contains("$LASTEXITCODE"), "外部 exe 退出码必须透传");
        // 用户命令必须原样注入
        assert!(script.contains("Get-Item 'missing'"));
    }

    #[test]
    fn powershell_script_puts_stderr_through_pipeline_before_exit() {
        // 顺序约束：重定向必须在 exit 判定之前，否则错误输出会先被序列化
        let script = build_powershell_script("Write-Output 'hi'");
        let redir_pos = script.find("2>&1").expect("缺少 2>&1 重定向");
        let exit0_pos = script.rfind("exit 0").expect("缺少最终 exit 0");
        assert!(redir_pos < exit0_pos, "2>&1 重定向必须发生在退出码判定之前");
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
