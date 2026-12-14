use super::detector::detect_chromium_path;
use super::dom_script::{build_interact_script, build_scroll_script, EXTRACT_TREE_SCRIPT};
use super::transport::CdpClient;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveElement {
    pub ref_id: String,
    pub tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// 是否位于「可见弹窗」容器内
    ///
    /// 实测痛点（2026-11-24）：弹窗内与外层页面常有同 placeholder 的输入框，
    /// 指纹相同只能靠 `_2`/`_3` 后缀区分，Agent 无法判断该填哪一个。
    #[serde(default, skip_serializing_if = "is_false")]
    pub in_dialog: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 渲染单个可交互元素为一行 markdown
fn fmt_element_line(el: &InteractiveElement) -> String {
    let mut desc = format!("- `{}` `<{}`", el.ref_id, el.tag);
    if let Some(ref t) = el.r#type {
        desc.push_str(&format!(" type=\"{t}\""));
    }
    if let Some(ref n) = el.name {
        desc.push_str(&format!(" name=\"{n}\""));
    }
    if let Some(ref p) = el.placeholder {
        desc.push_str(&format!(" placeholder=\"{p}\""));
    }
    if let Some(ref v) = el.value {
        if !v.is_empty() {
            desc.push_str(&format!(" value=\"{v}\""));
        }
    }
    desc.push('>');
    if let Some(ref txt) = el.text {
        if !txt.is_empty() {
            desc.push_str(&format!(" \"{txt}\""));
        }
    }
    desc
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ViewportInfo {
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub total_width: f64,
    pub total_height: f64,
    pub current_page: u32,
    pub total_pages: u32,
    pub has_more_down: bool,
    pub has_more_up: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserDebugState {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub viewport: ViewportInfo,
    pub elements: Vec<InteractiveElement>,
    #[serde(default)]
    pub hidden_elements_count: usize,
    pub console_errors: Vec<String>,
    pub network_errors: Vec<String>,
    #[serde(default)]
    pub tables: Vec<String>,
    #[serde(default)]
    pub notices: Vec<String>,
    #[serde(default)]
    pub dom_overlays: Vec<String>,
    #[serde(default)]
    pub page_state: super::evaluator::PageHealthState,
    /// 【2026-12-14 新增】本次读取周期内被自动取消的 JS 原生弹窗
    ///
    /// 与 `notices` 分开的原因：notices 是页面内 DOM 提示（可点可查），
    /// 而这里记录的是**浏览器级模态框**，页面自身完全感知不到它被挡过。
    /// Agent 必须知道「你上一次操作可能因为弹窗被取消而被静默跳过」。
    #[serde(default)]
    pub js_dialogs: Vec<String>,
}

impl BrowserDebugState {
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("### 当前网页状态\n- **URL**: {}\n- **标题**: {}\n", self.url, self.title));

        let has_critical_error = !self.dom_overlays.is_empty()
            || self.console_errors.iter().any(|e| e.contains("[Uncaught Exception]") || e.contains("[Console.error]"));
        if has_critical_error {
            md.push_str("> 🚨 **【前端运行时异常感知告警】**: 检测到页面渲染异常或未捕获错误，请优先排查下方错误详情！\n\n");
        }

        let vp = &self.viewport;
        if vp.total_height > 0.0 {
            let start_y = vp.scroll_y.round() as u64;
            let end_y = (vp.scroll_y + vp.viewport_height).min(vp.total_height).round() as u64;
            let total_y = vp.total_height.round() as u64;
            md.push_str(&format!(
                "- **视口范围**: Y: {start_y}px ~ {end_y}px / 总高: {total_y}px (第 {}/{} 屏)\n",
                vp.current_page, vp.total_pages
            ));
            if vp.has_more_down {
                md.push_str(&format!(
                    "> 💡 **长页面提示**: 当前视口下方仍有未展示内容（视口外折叠约 {} 个交互元素）。如需继续向下探索，可调用 `browser_batch` 并传入 `{{\"op\":\"scroll\",\"value\":\"900\"}}`。\n",
                    self.hidden_elements_count
                ));
            } else if vp.current_page > 1 {
                md.push_str("> ℹ️ **视口状态**: 当前已滑至页面最底部。\n");
            }
        }
        md.push('\n');

        match &self.page_state {
            super::evaluator::PageHealthState::Unauthenticated { current_url, reason } => {
                md.push_str(&format!("> ⚠️ **鉴权拦截提示**: 页面处于未登录或鉴权已失效状态 (原因: `{reason}`, 当前URL: `{current_url}`)\n\n"));
            }
            super::evaluator::PageHealthState::ActionBlocked { title, description } => {
                md.push_str(&format!("> ⏸️ **全局阻断提示**: 检测到全局前置弹窗【{title}】({description})\n\n"));
            }
            super::evaluator::PageHealthState::Error { code, message } => {
                md.push_str(&format!("> ❌ **页面异常**: HTTP {:?} - {}\n\n", code, message));
            }
            _ => {}
        }

        if !self.dom_overlays.is_empty() {
            md.push_str("#### 💥 页面报错遮罩/构建异常 (Error Overlays):\n```text\n");
            for overlay in &self.dom_overlays {
                md.push_str(overlay);
                md.push('\n');
            }
            md.push_str("```\n\n");
        }

        // 【2026-12-14 新增】JS 原生弹窗回执 —— 放在页面状态之后、正文之前，
        // 因为它会直接影响 Agent 对「上一步操作到底成没成」的判断，必须显眼。
        if !self.js_dialogs.is_empty() {
            md.push_str("> 🔔 **浏览器弹窗拦截记录**（已自动取消，不会误确认）:\n");
            for d in &self.js_dialogs {
                md.push_str(&format!("> - {d}\n"));
            }
            md.push_str(
                "> \n> ⚠️ 若上一步操作本该触发确认（如「确认删除」），它**已被本系统按取消处理**，\
                 实际并未执行。需要真正确认时请改用页面内的自定义按钮，或明确告知用户人工处理。\n\n",
            );
        }

        if !self.notices.is_empty() {
            md.push_str("#### 页面提示与通知 (Alerts & Notices):\n");
            for notice in &self.notices {
                md.push_str(&format!("- ℹ️ {notice}\n"));
            }
            md.push('\n');
        }

        if !self.tables.is_empty() {
            md.push_str("#### 页面数据表格概览 (Data Tables):\n");
            for (idx, tbl) in self.tables.iter().enumerate() {
                if self.tables.len() > 1 {
                    md.push_str(&format!("**表格 {}**:\n", idx + 1));
                }
                md.push_str(tbl);
                md.push_str("\n\n");
            }
        }

        // 元素清单按「弹窗内 / 页面」分组展示
        //
        // 实测痛点（2026-11-24）：弹窗里与外层页面同 placeholder 的 input 指纹相同，
        // 列表只靠 `_2`/`_3` 后缀区分，Agent 无法判断该填哪一个，只能截图。
        // 分组后归属一目了然。
        let in_dialog_els: Vec<&InteractiveElement> = self.elements.iter().filter(|e| e.in_dialog).collect();
        let page_els: Vec<&InteractiveElement> = self.elements.iter().filter(|e| !e.in_dialog).collect();

        if self.elements.is_empty() {
            md.push_str("#### 可交互元素清单 (可通过 @eX 进行操作):\n");
            md.push_str("(当前视口内未检测到可交互元素)\n\n");
        } else if in_dialog_els.is_empty() {
            md.push_str("#### 可交互元素清单 (可通过 @eX 进行操作):\n");
            for el in &page_els {
                md.push_str(&fmt_element_line(el));
                md.push('\n');
            }
            md.push('\n');
        } else {
            md.push_str(&format!(
                "#### 可交互元素清单 (可通过 @eX 进行操作) — 共 {} 个，其中弹窗内 {} 个:\n",
                self.elements.len(),
                in_dialog_els.len()
            ));
            md.push_str("\n**弹窗内元素**（当前弹窗提示/表单优先操作这些）:\n");
            for el in &in_dialog_els {
                md.push_str(&fmt_element_line(el));
                md.push('\n');
            }
            md.push_str("\n**页面元素**（弹窗之外）:\n");
            if page_els.is_empty() {
                md.push_str("(无)\n");
            } else {
                for el in &page_els {
                    md.push_str(&fmt_element_line(el));
                    md.push('\n');
                }
            }
            md.push('\n');
        }

        if !self.console_errors.is_empty() {
            md.push_str("#### 控制台错误日志 (Console Errors):\n```\n");
            for err in self.console_errors.iter().rev().take(5) {
                md.push_str(err);
                md.push('\n');
            }
            md.push_str("```\n\n");
        }

        if !self.network_errors.is_empty() {
            md.push_str("#### 网络请求异常 (Failed Network Requests):\n```\n");
            for net in self.network_errors.iter().rev().take(8) {
                md.push_str(net);
                md.push('\n');
            }
            md.push_str("```\n\n");
        }

        md
    }
}

/// 归一化 op 类别（2026-11-30 十三期，配合失败熔断计数）
///
/// 目的：让「换汤不换药的重复试探」也命中同一个计数桶。
/// 实测痛点：模型在日期控件上依次试 fill → type → fill+enter，
/// 若按 op 原文计数会被当成三次不同的尝试，熔断失效。
fn normalize_op_class(op: &str) -> &'static str {
    op_class_of(op)
}

/// 对外暴露的 op 类别（供 batch 生成针对性劝阻文案）
pub fn op_class_of(op: &str) -> &'static str {
    match op {
        "fill" | "type" | "press_enter" | "press_key" => "input",
        "click" | "pick_first" | "pick_by_index" | "pick_by_text" => "click",
        "set_datetime" | "close_picker" => "datetime",
        _ => "other",
    }
}

/// 把 `@eXXXX` 形式的 ref 或裸 CSS 选择器规范化为 CSS 选择器
fn selector_for(target: &str) -> String {
    let t = target.trim();
    if t.starts_with('@') {
        format!("[data-harness-ref=\"{t}\"]")
    } else {
        t.to_string()
    }
}

pub struct BrowserSession {
    _child: Arc<Mutex<Option<Child>>>,
    profile_dir: Option<PathBuf>,
    context_id: Option<String>,
    workspace: Arc<Mutex<Option<PathBuf>>>,
    cdp: Arc<CdpClient>,
    target_id: String,
    target_session_id: String,
    ws_url: String,
    /// 每会话操作互斥锁：防止 Agent 并发批次与人工接管交错操作同一 CDP target
    op_lock: Arc<tokio::sync::Mutex<()>>,
    /// 上一次页面快照游标（供 diff 增量返回使用）
    last_snapshot: Arc<tokio::sync::Mutex<Option<super::snapshot::PageSnapshot>>>,
    /// console / network 日志读取游标（只回新增，不反复回吐陈旧日志）
    log_cursor: Arc<tokio::sync::Mutex<(usize, usize)>>,
    /// 同字段连续失败计数（2026-11-30 十三期新增，P0-3 失败熔断）
    ///
    /// key = "归一化 op 类|target"，value = 连续失败次数。
    /// 用途：阻断「同一个字段被反复用同样方式试探」的无限循环。
    /// 实测（会话 6e9127f0）：模型在日期控件上连续试探 18 轮才換路，
    /// 有了它能提前在 2 次失败时就被明确劝阻。
    field_fail_counts: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u32>>>,
    /// 存活探测结果缓存（2026-12-14 根因⑤）
    ///
    /// 为什么需要：一次前端轮询会调 `manager.get()` **两次**（命令入口一次、
    /// get_or_create 内部一次），每次都探测 CDP 就等于每次轮询打两次探测包，
    /// 在 CDP 繁忙时雪上加霜。缓存 1s 可把重复探测合并掉。
    alive_cache: tokio::sync::Mutex<Option<(std::time::Instant, bool)>>,
}

impl BrowserSession {
    /// 获取操作互斥锁（带超时，避免长批次饿死人工操作）
    pub async fn acquire_op_lock(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        let lock = self.op_lock.clone();
        match tokio::time::timeout(Duration::from_secs(30), lock.lock_owned()).await {
            Ok(guard) => Ok(guard),
            Err(_) => Err("浏览器操作繁忙：等待操作锁超时（30s），请稍后重试".to_string()),
        }
    }

    pub fn snapshot_cursor(&self) -> Arc<tokio::sync::Mutex<Option<super::snapshot::PageSnapshot>>> {
        self.last_snapshot.clone()
    }

    /// 记录一次同字段失败，返回累计次数（2026-11-30 十三期，P0-3 失败熔断）
    ///
    /// key 用「归一化 op 类 + target」构造，使 fill/type 视为同一类（都是填值），
    /// click/pick_* 视为同一类（都是选择/点击），从而让「换汤不换药的重复试探」也能被识别。
    pub async fn bump_field_fail(&self, op: &str, target: &str) -> u32 {
        let key = format!("{}|{}", normalize_op_class(op), target.trim());
        let mut map = self.field_fail_counts.lock().await;
        let cnt = map.entry(key).or_insert(0);
        *cnt += 1;
        *cnt
    }

    /// 字段操作成功时清零计数
    pub async fn clear_field_fail(&self, op: &str, target: &str) {
        let key = format!("{}|{}", normalize_op_class(op), target.trim());
        let mut map = self.field_fail_counts.lock().await;
        map.remove(&key);
    }

    pub fn log_cursor(&self) -> Arc<tokio::sync::Mutex<(usize, usize)>> {
        self.log_cursor.clone()
    }

    pub async fn launch(headless: bool, workspace: Option<PathBuf>) -> Result<Self, String> {
        // 1. 默认无头模式：走全局常驻 BrowserDaemon + BrowserContext 毫秒级轻量沙箱隔离
        if headless {
            super::diag::log("session.launch", "无头模式启动：ensure_running 开始");
            let daemon = super::transport::global_browser_daemon();
            let cdp = match daemon.ensure_running().await {
                Ok(c) => {
                    super::diag::log("session.launch", "ensure_running 成功");
                    c
                }
                Err(e) => {
                    super::diag::log("session.launch", format!("ensure_running 失败: {e}"));
                    return Err(e);
                }
            };
            super::diag::log("session.launch", "create_context 开始");
            let context_id = match daemon.create_context().await {
                Ok(c) => {
                    super::diag::log("session.launch", format!("create_context 成功: {c}"));
                    c
                }
                Err(e) => {
                    super::diag::log("session.launch", format!("create_context 失败: {e}"));
                    return Err(e);
                }
            };

            // 在该隔离上下文创建 Target 页面
            super::diag::log("session.launch", "create_target_in_context 开始");
            let target_id = daemon.create_target_in_context(Some(&context_id), "about:blank").await?;
            super::diag::log("session.launch", format!("target 创建成功: {target_id}"));
            let target_session_id = daemon.attach_to_target(&target_id).await?;
            super::diag::log("session.launch", format!("attach 成功: {target_session_id}"));

            // 激活所需领域
            let sid = Some(target_session_id.as_str());
            let _ = cdp.send("Page.enable", None, sid, Duration::from_secs(5)).await;
            let _ = cdp.send("Runtime.enable", None, sid, Duration::from_secs(5)).await;
            let _ = cdp.send("Network.enable", None, sid, Duration::from_secs(5)).await;
            let _ = cdp.send("DOM.enable", None, sid, Duration::from_secs(5)).await;
            let _ = cdp.send("Log.enable", None, sid, Duration::from_secs(5)).await;

            // 激活当前标签页并设置视口，开启焦点模拟，防止后台节流与 0x0 渲染
            let _ = cdp.send("Target.activateTarget", Some(json!({ "targetId": target_id })), None, Duration::from_secs(5)).await;
            let _ = cdp.send("Page.bringToFront", None, sid, Duration::from_secs(5)).await;
            let _ = cdp.send("Emulation.setFocusEmulationEnabled", Some(json!({ "enabled": true })), sid, Duration::from_secs(5)).await;
            let _ = cdp.send(
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": 1440,
                    "height": 960,
                    "deviceScaleFactor": 1,
                    "mobile": false
                })),
                sid,
                Duration::from_secs(5),
            ).await;

            let ws_url = daemon.get_ws_url().await.unwrap_or_default();

            return Ok(Self {
                _child: Arc::new(Mutex::new(None)),
                profile_dir: None,
                context_id: Some(context_id),
                workspace: Arc::new(Mutex::new(workspace)),
                cdp,
                target_id,
                target_session_id,
                ws_url,
                op_lock: Arc::new(tokio::sync::Mutex::new(())),
                last_snapshot: Arc::new(tokio::sync::Mutex::new(None)),
                log_cursor: Arc::new(tokio::sync::Mutex::new((0, 0))),
                field_fail_counts: Arc::new(tokio::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                alive_cache: tokio::sync::Mutex::new(None),
            });
        }

        // 2. 有头调试模式 (headless = false)：启动独立实体窗口实例
        let browser_bin = detect_chromium_path()?;
        // 【2026-12-02 决策】取消 token 缓存流程：有头窗口也一律使用**一次性临时 profile**。
        //
        // 演进说明：
        // - 最初用 temp/harness_browser_gui_{uuid} 每次新建；
        // - 曾一度改为工作区固定 `.harness/browser_profile` 以复用 Cookie/LocalStorage/IndexedDB，
        //   实现「登录未过期则免登」；
        // - 现按用户要求**取消该缓存流程**：浏览器不再承担任何登录态保留职责，
        //   每次启动都是全新干净 profile，关闭即清理，不存在跨会话残留的 token。
        //
        // 注意：目录必须实际可写，否则 Chromium 会因 SingletonLock 创建失败
        // 而以 ExitCode 21 退出（低完整性级别进程写不了 LOCALAPPDATA 的同类问题）。
        let profile_dir = super::fs_probe::resolve_writable_dir(None, "harness_browser_gui")
            .join(format!("gui_{}", uuid::Uuid::new_v4().simple()));
        let _ = tokio::fs::create_dir_all(&profile_dir).await;

        let mut cmd = tokio::process::Command::new(browser_bin);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile_dir.to_string_lossy()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-sync")
            .arg("--proxy-bypass-list=<-loopback>")
            .arg("--window-size=1440,960")
            .arg("about:blank");

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            // 剥离 Windows 兼容层并注入跳过重启哨兵，防止 Edge 脱壳重启导致句柄脱钩
            cmd.env_remove("__COMPAT_LAYER");
            cmd.arg("--edge-skip-compat-layer-relaunch");
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动浏览器窗口实例失败: {e}"))?;

        #[cfg(windows)]
        if let Some(pid) = child.id() {
            crate::tools::assign_pid_to_job(pid);
        }

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法获取浏览器 stderr".to_string())?;

        let mut reader = BufReader::new(stderr).lines();
        let mut ws_url = None;
        let mut accumulated_stderr = Vec::new();
        let timeout = Duration::from_secs(12);
        let start = std::time::Instant::now();

        while start.elapsed() < timeout {
            if let Ok(Some(status)) = child.try_wait() {
                let err_detail = accumulated_stderr.join("\n");
                return Err(format!(
                    "浏览器进程异常退出 (ExitCode: {:?})，启动失败！\n输出日志:\n{}",
                    status.code(),
                    if err_detail.is_empty() { "无 stderr 输出" } else { &err_detail }
                ));
            }

            let active_port_file = profile_dir.join("DevToolsActivePort");
            if active_port_file.exists() {
                if let Ok(content) = std::fs::read_to_string(&active_port_file) {
                    let lines: Vec<&str> = content.lines().collect();
                    if lines.len() >= 2 {
                        let port = lines[0].trim();
                        let path = lines[1].trim();
                        if !port.is_empty() && !path.is_empty() {
                            ws_url = Some(format!("ws://127.0.0.1:{port}{path}"));
                            break;
                        }
                    }
                }
            }

            if let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_millis(100), reader.next_line()).await {
                if let Some(idx) = l.find("DevTools listening on ws://") {
                    let ws = l[idx + "DevTools listening on ".len()..].trim().to_string();
                    ws_url = Some(ws);
                    break;
                }
                accumulated_stderr.push(l);
            }
        }

        let ws_url = ws_url.ok_or_else(|| {
            let err_detail = accumulated_stderr.join("\n");
            format!(
                "等待浏览器 DevTools WebSocket 地址超时！\n详情:\n{}",
                if err_detail.is_empty() { "无 stderr 输出" } else { &err_detail }
            )
        })?;

        tokio::spawn(async move {
            while let Ok(Some(_)) = reader.next_line().await {}
        });

        let cdp = Arc::new(CdpClient::connect(&ws_url).await?);

        // 查找或创建 Page Target
        let targets_res = cdp
            .send("Target.getTargets", None, None, Duration::from_secs(5))
            .await?;

        let existing_target_id = targets_res
            .get("targetInfos")
            .and_then(|t| t.as_array())
            .and_then(|arr| {
                arr.iter().find(|info| {
                    info.get("type").and_then(|tp| tp.as_str()) == Some("page")
                })
            })
            .and_then(|info| info.get("targetId").and_then(|id| id.as_str()))
            .map(|s| s.to_string());

        let target_id = if let Some(tid) = existing_target_id {
            tid
        } else {
            let create_res = cdp
                .send("Target.createTarget", Some(json!({ "url": "about:blank" })), None, Duration::from_secs(10))
                .await?;
            create_res
                .get("targetId")
                .and_then(|t| t.as_str())
                .ok_or_else(|| "Target.createTarget 未返回 targetId".to_string())?
                .to_string()
        };

        let attach_res = cdp
            .send(
                "Target.attachToTarget",
                Some(json!({ "targetId": target_id, "flatten": true })),
                None,
                Duration::from_secs(10),
            )
            .await?;
        let target_session_id = attach_res
            .get("sessionId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| "Target.attachToTarget 未返回 sessionId".to_string())?
            .to_string();

        let sid = Some(target_session_id.as_str());
        let _ = cdp.send("Page.enable", None, sid, Duration::from_secs(5)).await;
        let _ = cdp.send("Runtime.enable", None, sid, Duration::from_secs(5)).await;
        let _ = cdp.send("Network.enable", None, sid, Duration::from_secs(5)).await;
        let _ = cdp.send("DOM.enable", None, sid, Duration::from_secs(5)).await;
        let _ = cdp.send("Log.enable", None, sid, Duration::from_secs(5)).await;

        let _ = cdp.send("Target.activateTarget", Some(json!({ "targetId": target_id })), None, Duration::from_secs(5)).await;
        let _ = cdp.send("Page.bringToFront", None, sid, Duration::from_secs(5)).await;
        let _ = cdp.send("Emulation.setFocusEmulationEnabled", Some(json!({ "enabled": true })), sid, Duration::from_secs(5)).await;
        let _ = cdp.send(
            "Emulation.setDeviceMetricsOverride",
            Some(json!({
                "width": 1440,
                "height": 960,
                "deviceScaleFactor": 1,
                "mobile": false
            })),
            sid,
            Duration::from_secs(5),
        ).await;

        Ok(Self {
            _child: Arc::new(Mutex::new(Some(child))),
            profile_dir: Some(profile_dir),
            context_id: None,
            workspace: Arc::new(Mutex::new(workspace)),
            cdp,
            target_id,
            target_session_id,
            ws_url,
            op_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_snapshot: Arc::new(tokio::sync::Mutex::new(None)),
            log_cursor: Arc::new(tokio::sync::Mutex::new((0, 0))),
            field_fail_counts: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            alive_cache: tokio::sync::Mutex::new(None),
        })
    }

    pub async fn set_workspace(&self, ws: PathBuf) {
        let mut lock = self.workspace.lock().await;
        *lock = Some(ws);
    }

    pub async fn get_workspace(&self) -> Option<PathBuf> {
        self.workspace.lock().await.clone()
    }

    pub fn cdp(&self) -> &Arc<CdpClient> {
        &self.cdp
    }

    pub fn target_session_id(&self) -> &str {
        &self.target_session_id
    }

    /// 会话存活判定（2026-12-14 根因⑤重写：从「探测成功」改为「无确定性死亡证据即存活」）
    ///
    /// 【历史缺陷】原实现对无头会话发一次 `Target.getTargetInfo`，超时 **500ms**，
    /// 直接 `return check.is_ok()`。Agent 跑大批次 / CDP 事件洪水时，一次探测慢于 500ms
    /// 就会被判定「会话已死」：
    ///   · `manager.get()` 返回 None → 前端收到「暂无活动的浏览器调试实例」→ **面板定格**
    ///   · `get_or_create()` 认为旧会话已死 → close 掉 → **正在用的页面被强杀重建**
    /// 后者尤其恶劣：用户看着页面好好的，却被一次探测超时清掉。
    ///
    /// 【新语义】只有拿到**确定性死亡证据**才返回 false：
    ///   ① `write_tx` 已关闭 —— 通道真断了，这是唯一可靠的死信号
    ///   ② 有头实例的子进程已退出（try_wait 拿到退出码）
    ///   ③ 无头实例探测**明确被拒绝**（CDP 返回 error，说明 target 真的不存在了）
    /// 探测**超时 / 网络抖动一律视为存活** —— 宁可让一次操作自己失败并带上真实错误，
    /// 也不要凭一次探测超时就把健康会话判死。真死了的会话由操作失败路径显式清理（见 mod.rs）。
    pub async fn is_alive(&self) -> bool {
        // ① 确定性死亡证据：写通道已关闭（CDP WebSocket 断开）
        if !self.cdp.is_alive() {
            *self.alive_cache.lock().await = Some((std::time::Instant::now(), false));
            return false;
        }

        // 缓存命中：1s 内重复调用不再探测（一次轮询会调 get() 两次）
        {
            let cache = self.alive_cache.lock().await;
            if let Some((at, val)) = *cache {
                if at.elapsed() < Duration::from_secs(1) {
                    return val;
                }
            }
        }

        let alive = if self.context_id.is_some() {
            // ② 无头实例：探测超时放宽到 2s，且**探不通不判死**
            match self
                .cdp
                .send(
                    "Target.getTargetInfo",
                    Some(json!({ "targetId": self.target_id })),
                    None,
                    Duration::from_secs(2),
                )
                .await
            {
                Ok(_) => true,
                // CDP 明确回错误（如 "No target with given id"）→ target 真的没了
                Err(e) => {
                    let msg = e.to_lowercase();
                    let really_gone = msg.contains("no target")
                        || msg.contains("target closed")
                        || msg.contains("not found")
                        || msg.contains("连接已断开")
                        || msg.contains("channel closed");
                    if really_gone {
                        super::diag::log(
                            "session.is_alive",
                            format!("探测确认 target 已消失，判定会话死亡: {e}"),
                        );
                    } else {
                        // 超时 / 队列繁忙 / 其它抖动 → 视为存活（不误杀）
                        super::diag::log(
                            "session.is_alive",
                            format!("探测未成功但非确定性死亡，暂判存活: {e}"),
                        );
                    }
                    !really_gone
                }
            }
        } else {
            // ③ 有头实例：子进程退出码是最强证据
            let mut child = self._child.lock().await;
            match child.as_mut() {
                Some(c) => !matches!(c.try_wait(), Ok(Some(_))),
                // 没有子进程句柄但通道仍在 → 宽松判活
                None => true,
            }
        };

        *self.alive_cache.lock().await = Some((std::time::Instant::now(), alive));
        alive
    }

    pub async fn start_screencast(&self) -> Result<(), String> {
        let sid = Some(self.target_session_id.as_str());
        let screencast_params = json!({
            "format": "jpeg",
            "quality": 70,
            "maxWidth": 1280,
            "maxHeight": 800,
            "everyNthFrame": 1
        });
        self.cdp.send("Page.startScreencast", Some(screencast_params), sid, Duration::from_secs(5)).await?;
        Ok(())
    }

    pub async fn stop_screencast(&self) -> Result<(), String> {
        let sid = Some(self.target_session_id.as_str());
        self.cdp.send("Page.stopScreencast", None, sid, Duration::from_secs(5)).await?;
        Ok(())
    }

    /// 等待页面就绪（document.readyState === 'complete' + 额外缓冲等 SPA 初次挂载）
    ///
    /// 【2026-12-02】从 `navigate()` 原样抽出，供 `reload_page()` 复用。
    /// max_wait 内轮询，命中 complete 后再缓冲 300ms 让 Vue/React 完成初次 mount。
    async fn wait_document_ready(&self) {
        let sid = Some(self.target_session_id.as_str());
        let wait_start = std::time::Instant::now();
        let max_wait = Duration::from_millis(3500);
        let min_wait = Duration::from_millis(500);

        while wait_start.elapsed() < max_wait {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if wait_start.elapsed() < min_wait {
                continue;
            }

            let check_res = self.cdp.send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": "document.readyState === 'complete'",
                    "returnByValue": true
                })),
                sid,
                Duration::from_millis(500),
            ).await;

            if let Ok(val) = check_res {
                if val.get("result").and_then(|r| r.get("value")).and_then(|v| v.as_bool()) == Some(true) {
                    // readyState 已是 complete，再缓冲 300ms 等 Vue/React 组件树完成初次 mount
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    return;
                }
            }
        }
    }

    /// 真正重新加载当前页面（等价用户按 F5 / Ctrl+R）
    ///
    /// 【2026-12-02 为什么新增】
    /// 前端顶栏的「刷新」按钮此前只调 `get_browser_debug_state` + `capture_screenshot`，
    /// 即「重新读一遍 DOM、重新截一张图」——**页面本身从未 reload**，
    /// 所以用户在页面输入框里敲的字会一直留着，表现为「点了刷新但内容没变」。
    /// 本方法是「刷新」语义的正确实现；查快照语义仍走 get_debug_state。
    pub async fn reload_page(&self) -> Result<BrowserDebugState, String> {
        let sid = Some(self.target_session_id.as_str());

        // 1. 触发页面重载（Page.reload 期间 CDP 可能持续吐旧帧，故不在此处取快照）
        self.cdp
            .send(
                "Page.reload",
                Some(json!({ "ignoreCache": false })),
                sid,
                Duration::from_secs(30),
            )
            .await?;

        // 2. 等待新文档就绪（reload 会创建新 document，旧的 readyState 判断必须重跑一遍）
        self.wait_document_ready().await;

        // 3. 重新激活窗口与焦点模拟（reload 后部分站点会丢失焦点态）
        let _ = self.cdp.send("Page.bringToFront", None, sid, Duration::from_secs(2)).await;
        let _ = self
            .cdp
            .send(
                "Emulation.setFocusEmulationEnabled",
                Some(json!({ "enabled": true })),
                sid,
                Duration::from_secs(2),
            )
            .await;

        self.get_debug_state().await
    }

    pub async fn navigate(&self, url: &str) -> Result<BrowserDebugState, String> {
        let normalized_url = if !url.contains("://") && !url.starts_with("about:") {
            format!("http://{url}")
        } else {
            url.to_string()
        };

        let sid = Some(self.target_session_id.as_str());

        // 1. 发起页面导航
        //
        // 【2026-12-02 决策】此处曾无条件 `restore_storage_state()` 预注入 Cookies + Web Storage，
        // 属于用户明确要求取消的「自动登录」行为，已彻底移除。
        // 同时浏览器 profile 缓存免登方案也已取消：每次启动都是全新临时 profile，
        // 因此本函数只做纯导航，不承担任何登录态相关职责。
        self.cdp
            .send("Page.navigate", Some(json!({ "url": normalized_url })), sid, Duration::from_secs(30))
            .await?;

        // 3. 智能就绪等待 (Smart Readiness Wait)：
        // 轮询等待 document.readyState === 'complete'，并确保 SPA 框架完成挂载
        // 【2026-12-02】原内联实现已抽为 wait_document_ready()，与 reload_page 共用。
        self.wait_document_ready().await;

        // 4. 确保窗口激活与焦点模拟
        let _ = self.cdp.send("Page.bringToFront", None, sid, Duration::from_secs(2)).await;
        let _ = self.cdp.send("Emulation.setFocusEmulationEnabled", Some(json!({ "enabled": true })), sid, Duration::from_secs(2)).await;

        let state = self.get_debug_state().await?;

        // 【2026-12-02 决策】此处原为「过期凭据自愈」：登录类 URL 且零可交互元素时，
        // 清 Cookies + WebStorage + IndexedDB/Cache、删落盘快照，再做三级重导航。
        // 用户要求取消自动登录后，这段自愈会主动破坏正常缓存免登，且会误伤真空页面，
        // 因此整体删除。现在页面渲染异常由 Agent/用户在视窗中人工判断处理。
        Ok(state)
    }

    /// 派发一次真实按键事件（2026-11-30 十三期：由 dispatch_escape 泛化）
    ///
    /// 为什么需要：`press_key` op 的旧实现只有 Enter 一条真实路径，其他键一律被降级为
    /// Enter 的合成事件（`dispatchEvent(new KeyboardEvent(...))`），既不是 isTrusted，
    /// 也完全不产生对应的默认行为（Tab 不移动焦点、Escape 不收起浮层）。
    ///
    /// 实测痛点（会话 6e9127f0 seq=51）模型原话：「schema 里只有 press_enter」——
    /// 它想用 Tab 触发 blur 提交日期值都做不到，只能绕道去点标题栏。
    ///
    /// 支持键：Tab / Escape / Enter / Backspace / Delete / Arrow{Up,Down,Left,Right} / Space
    /// 返回：true 表示键名被识别并已派发；false 表示不支持的键名。
    pub async fn dispatch_key(&self, key: &str) -> bool {
        let sid = Some(self.target_session_id.as_str());

        // (CDP key, CDP code, windowsVirtualKeyCode)
        let (cdp_key, cdp_code, vk) = match key.trim() {
            "Tab" | "tab" => ("Tab", "Tab", 9),
            "Escape" | "Esc" | "escape" => ("Escape", "Escape", 27),
            "Enter" | "enter" | "Return" => ("Enter", "Enter", 13),
            "Backspace" | "backspace" => ("Backspace", "Backspace", 8),
            "Delete" | "delete" => ("Delete", "Delete", 46),
            "ArrowUp" | "Up" | "up" => ("ArrowUp", "ArrowUp", 38),
            "ArrowDown" | "Down" | "down" => ("ArrowDown", "ArrowDown", 40),
            "ArrowLeft" | "Left" | "left" => ("ArrowLeft", "ArrowLeft", 37),
            "ArrowRight" | "Right" | "right" => ("ArrowRight", "ArrowRight", 39),
            " " | "Space" | "space" => (" ", "Space", 32),
            _ => return false,
        };

        // keyDown：text 字段对可打印字符有效；Tab/Escape 等控制键留空
        let text = if cdp_key == " " { Some(" ") } else { None };
        let mut down = json!({
            "type": "keyDown",
            "key": cdp_key,
            "code": cdp_code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk
        });
        if let Some(t) = text {
            if let Some(obj) = down.as_object_mut() {
                obj.insert("text".to_string(), json!(t));
            }
        }

        let _ = self
            .cdp
            .send("Input.dispatchKeyEvent", Some(down), sid, Duration::from_secs(3))
            .await;

        // 极短间隔，更贴近真实键入节奏（部分组件在两个事件间做状态机）
        tokio::time::sleep(Duration::from_millis(15)).await;

        let _ = self
            .cdp
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "key": cdp_key,
                    "code": cdp_code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk
                })),
                sid,
                Duration::from_secs(3),
            )
            .await;

        true
    }

    /// 派发一次真实 Escape 键事件（2026-11-30 五期新增）
    ///
    /// 用途：关闭日期/时间选择器面板、下拉浮层等「按 Esc 收起」的组件。
    /// 注意：既有的 `press_key` op 实际上只有 Enter 一个真实实现（Escape 被降级为 Enter），
    /// 无法用于关闭浮层，因此这里补一个真正派发 Escape 的底层方法。
    pub async fn dispatch_escape(&self) {
        // 十三期：改为复用通用 dispatch_key，避免两套重复实现漂移
        let _ = self.dispatch_key("Escape").await;
    }

    /// 通过 CDP Input 域派发真实鼠标点击（isTrusted = true）
    ///
    /// 为什么必须走真实事件：`Runtime.evaluate` 里调 `el.click()` 产生的是合成事件，
    /// `isTrusted === false`，多数风控与表单校验库会直接忽略 —— 这正是「人工点能过、
    /// Agent 点不过」的原因。
    ///
    /// 2026-11-24 实测定案（保存按钮点两次都不生效）：
    /// 旧实现取 getBoundingClientRect 中心坐标后直接发事件，**不校验该坐标实际命中了谁**：
    /// 弹窗动画未结束 / 遮罩覆盖时，点击落在遮罩层上，目标元素收不到事件却静默返回 Ok。
    /// 现改为：命中检测 → 三次重试（等动画/重滚/偏移点）→ 完整事件序列 → 点击后复核。
    pub async fn real_click_by_selector(&self, target: &str) -> Result<Option<String>, String> {
        let sid = Some(self.target_session_id.as_str());
        let sel_escaped = selector_for(target).replace('"', "\\\"");

        // 三次尝试：(等待毫秒, 是否使用偏移点)
        let attempts: [(u64, bool); 3] = [(0, false), (300, false), (200, true)];
        let mut last_hit: String = String::new();

        // 点击前采集页面结构指纹，供点击后比对「交互是否真的产生了可观测变化」。
        // 不使用哈希：只需低成本区分「基本没动」与「明显变了」。
        let pre_fingerprint = self.dom_fingerprint().await;

        for (idx, (wait_ms, use_offset)) in attempts.iter().enumerate() {
            if *wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(*wait_ms)).await;
            }

            // ---- 1. 解析坐标 + 命中检测 ----
            let coord_script = format!(
                r#"(() => {{
                    {find}
                    const desc = (n) => n ? (n.tagName.toLowerCase() + (typeof n.className === 'string' && n.className
                        ? '.' + n.className.trim().split(/\s+/)[0] : '')) : null;

                    // ===== 坐标诊断采集（2026-11-30 十四期新增）=====
                    // 目的：把「坐标为什么错」的过程量落盘，而不是只记结果。
                    // 实测痛点（会话 e330d865）：probe_page 报「请选择姓名 被 th 遮挡」，
                    // 但 th 是表格元素，不可能在弹窗内 —— 说明坐标真的落到了弹窗下方。
                    // 然而旧日志只有这个结果，没有过程量，无法判断是「滚动失准」还是「实例选错」。
                    const diag = {{}};

                    // ===== 候选集语义枚举器（2026-11-30 十五期新增）=====
                    //
                    // 缺陷实证（会话 896a1fa0）：旧实现用 document.querySelectorAll(sel) 统计候选，
                    // 而 `:has-text('确定')` 不是合法 CSS 伪类 → 必然抛 SyntaxError → matched_count 恒为 -2，
                    // chosen_index 恒为 -1。于是「页面上一共有几个确定、选中了第几个」永远查不到。
                    // 而 :has-text 恰是命中漂移高发区（同一次会话三次「确定」选中 3 个不同元素，横移 280px）。
                    //
                    // 本枚举器复刻 FIND_TARGET_JS 的定位口径（ref / #N / :has-text / CSS 四路），
                    // 只做「统计与定位」，不参与决策，因此不会改变任何点击行为。
                    const countCandidates = (sel, chosen) => {{
                        const s = (sel || '').trim();
                        if (!s) return {{ total: 0, index: -1, mode: 'empty', sample: [] }};

                        // ① 稳定 ref
                        if (s.indexOf('[data-harness-ref=') === 0) {{
                            let n = null;
                            try {{ n = document.querySelector(s); }} catch (_) {{}}
                            return {{ total: n ? 1 : 0, index: (n && chosen && n === chosen) ? 0 : (n ? 0 : -1),
                                     mode: 'ref', sample: n ? [desc(n)] : [] }};
                        }}

                        // ② 卡片编号 #N
                        const mCard = /^#(\d{{1,3}})$/.exec(s);
                        if (mCard) {{
                            let n = null;
                            try {{ n = document.querySelector('[data-harness-card-idx="' + mCard[1] + '"]'); }} catch (_) {{}}
                            return {{ total: n ? 1 : 0, index: n ? 0 : -1, mode: 'card_idx',
                                     sample: n ? [desc(n)] : [] }};
                        }}

                        // ③ 语义选择器 :has-text / :contains
                        if (s.indexOf(':has-text(') >= 0 || s.indexOf(':contains(') >= 0) {{
                            const m = s.match(/^(.*?):(has-text|contains)\(['"](.*)['"]\)$/);
                            if (m) {{
                                const baseTag = m[1].trim() || '*';
                                const want = (m[3] || '').trim();
                                const norm2 = (x) => (x || '').replace(/\s+/g, ' ').trim();
                                let list = [];
                                try {{
                                    list = Array.prototype.slice.call(document.querySelectorAll(baseTag));
                                }} catch (_) {{ list = []; }}
                                const hits = list.filter((n) => {{
                                    const t = norm2(n.innerText || n.textContent || '');
                                    if (!t || t.indexOf(norm2(want)) < 0) return false;
                                    try {{
                                        const rr = n.getBoundingClientRect();
                                        if (!(rr.width > 0 && rr.height > 0)) return false;
                                        const st = window.getComputedStyle(n);
                                        if (st.display === 'none' || st.visibility === 'hidden') return false;
                                        if (parseFloat(st.opacity) === 0) return false;
                                    }} catch (_) {{ return false; }}
                                    return true;
                                }});
                                const idx = (chosen && hits.indexOf(chosen) >= 0) ? hits.indexOf(chosen) : -1;
                                const sample = hits.slice(0, 6).map((n) => {{
                                    let pos = '?';
                                    try {{
                                        const rr = n.getBoundingClientRect();
                                        pos = Math.round(rr.left) + ',' + Math.round(rr.top);
                                    }} catch (_) {{}}
                                    const tx = ((n.innerText || n.textContent || '') + '')
                                        .replace(/\s+/g, ' ').trim().slice(0, 12);
                                    return desc(n) + '@' + pos + ' 「' + tx + '」';
                                }});
                                return {{ total: hits.length, index: idx, mode: 'has_text', sample: sample }};
                            }}
                        }}

                        // ④ 普通 CSS
                        try {{
                            const list = Array.prototype.slice.call(document.querySelectorAll(s));
                            const idx = (chosen && list.indexOf(chosen) >= 0) ? list.indexOf(chosen) : -1;
                            const sample = list.slice(0, 6).map((n) => {{
                                let pos = '?';
                                try {{
                                    const rr = n.getBoundingClientRect();
                                    pos = Math.round(rr.left) + ',' + Math.round(rr.top);
                                }} catch (_) {{}}
                                return desc(n) + '@' + pos;
                            }});
                            return {{ total: list.length, index: idx, mode: 'css', sample: sample }};
                        }} catch (_) {{
                            return {{ total: -2, index: -1, mode: 'invalid', sample: [] }};
                        }}
                    }};

                    const el = findTarget("{sel}");
                    if (!el) {{
                        // 即使没找到元素，也统计一下候选，便于判断「选择器本身有问题」还是「元素还没渲染」
                        try {{
                            const empty = countCandidates("{sel_diag}", null);
                            diag.matched_count = empty.total;
                            diag.chosen_index = -1;
                            diag.matched_mode = empty.mode;
                            diag.candidates_sample = empty.sample;
                        }} catch (_) {{}}
                        return {{ ok: false, err: "未找到目标元素", diag: diag }};
                    }}
                    diag.chosen = desc(el);
                    diag.chosen_tag = el.tagName.toLowerCase();
                    diag.chosen_cls = (typeof el.className === 'string') ? el.className.trim().slice(0, 80) : '';
                    diag.chosen_text = ((el.innerText || el.textContent || '') + '').trim().replace(/\s+/g, ' ').slice(0, 40);

                    // 候选统计（替代旧 querySelectorAll 方案，:has-text 也能正确统计）
                    try {{
                        const cc = countCandidates("{sel_diag}", el);
                        diag.matched_count = cc.total;
                        diag.chosen_index = cc.index;
                        diag.matched_mode = cc.mode;
                        diag.candidates_sample = cc.sample;
                    }} catch (_) {{
                        diag.matched_count = -3;
                        diag.chosen_index = -1;
                    }}

                    // ② 滚动前的 rect（关键：与滚动后对比，可直接确诊 scrollIntoView 是否生效）
                    let rBefore = null;
                    try {{ rBefore = el.getBoundingClientRect(); }} catch (_) {{}}
                    diag.rect_before_scroll = rBefore
                        ? [Math.round(rBefore.left), Math.round(rBefore.top), Math.round(rBefore.width), Math.round(rBefore.height)]
                        : null;

                    el.scrollIntoView({{ behavior: 'instant', block: 'center' }});

                    // ③ 滚动后的 rect
                    const r = el.getBoundingClientRect();
                    diag.rect_after_scroll = [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)];
                    // 判断滚动是否真的产生了位移（0 = 没动过；若元素本应在视口外则需要怀疑）
                    if (rBefore) {{
                        diag.scroll_delta = [Math.round(r.left - rBefore.left), Math.round(r.top - rBefore.top)];
                    }}

                    if (!(r.width > 0 && r.height > 0)) return {{ ok: false, err: "元素不可见（尺寸为零）", diag: diag }};
                    if (el.disabled || el.getAttribute('aria-disabled') === 'true') {{
                        return {{ ok: false, err: "元素处于 disabled 状态", diag: diag }};
                    }}

                    // ④ 视口与是否在视口内
                    diag.viewport = [window.innerWidth || 0, window.innerHeight || 0];
                    diag.in_viewport = !(r.bottom < 0 || r.right < 0
                        || r.top > window.innerHeight || r.left > window.innerWidth);

                    // ⑤ 滚动祖先链（滚动失准的常见来源：嵌套滚动容器）
                    try {{
                        const chain = [];
                        let cur = el.parentElement;
                        let d = 0;
                        while (cur && d < 8) {{
                            const st = window.getComputedStyle(cur);
                            const oy = (st.overflowY || '');
                            if (/auto|scroll|overlay/i.test(oy)) {{
                                chain.push(desc(cur) + '(scrollTop=' + Math.round(cur.scrollTop) + ')');
                            }}
                            cur = cur.parentElement; d++;
                        }}
                        diag.scroll_parents = chain;
                    }} catch (_) {{ diag.scroll_parents = []; }}

                    // ⑥ 元素所在弹窗/容器（判断是否落在模态层内）
                    //
                    // 缺陷实证（会话 896a1fa0）：旧实现用 el.closest(...) 取第一个命中，
                    // 结果取到「高度为 0 的包装层」或 footer：
                    //   "dialog_rect": [872, 439, 116, 0]   ← 高度 0，且 y=439 晚于按钮自身 y=420
                    //   "rect_after_scroll": [872, 420, 54, 28]
                    // 这会让 click.blocked 的「命中者在弹窗内/外」判定基准失真，
                    // 无法区分「弹窗内遮挡」与「坐标越界」这两个本质不同的问题。
                    //
                    // 现改为：优先从祖先链取「面积最大的合法弹窗」，找不到再全页扫描。
                    const DIALOG_SEL = '.yh-dialog,.el-dialog,.ant-modal,[role="dialog"]';
                    let pickedDialogEl = null;
                    const pickDialog = (node) => {{
                        // ① 祖先链：取面积最大的（排除高度为 0 的包装层）
                        let best = null, bestArea = -1;
                        let cur2 = node, depth2 = 0;
                        while (cur2 && cur2.nodeType === 1 && depth2 < 12) {{
                            try {{
                                if (cur2.matches && cur2.matches(DIALOG_SEL)) {{
                                    const rr = cur2.getBoundingClientRect();
                                    const area = rr.width * rr.height;
                                    if (rr.width > 0 && rr.height > 0 && area > bestArea) {{
                                        bestArea = area; best = cur2;
                                    }}
                                }}
                            }} catch (_) {{}}
                            cur2 = cur2.parentElement; depth2++;
                        }}
                        if (best) return {{ el: best, source: 'ancestor' }};

                        // ② 兜底：页面级扫描（弹窗可能 teleport 到 body，不在祖先链上）
                        let pageBest = null, pageArea = -1;
                        try {{
                            for (const n of document.querySelectorAll(DIALOG_SEL)) {{
                                const rr = n.getBoundingClientRect();
                                if (rr.width < 120 || rr.height < 80) continue;  // 过滤碎片
                                const st = window.getComputedStyle(n);
                                if (st.display === 'none' || st.visibility === 'hidden') continue;
                                const area = rr.width * rr.height;
                                if (area > pageArea) {{ pageArea = area; pageBest = n; }}
                            }}
                        }} catch (_) {{}}
                        if (pageBest) return {{ el: pageBest, source: 'page_scan' }};
                        return {{ el: null, source: 'none' }};
                    }};

                    try {{
                        // 保留旧 closest 结果做对照，便于发现采集口径回归
                        const oldDlg = el.closest('.yh-dialog,.el-dialog,[role="dialog"],[class*="dialog"]');
                        if (oldDlg) {{
                            const odr = oldDlg.getBoundingClientRect();
                            diag.dialog_via_closest = [Math.round(odr.left), Math.round(odr.top),
                                                       Math.round(odr.width), Math.round(odr.height)];
                        }} else {{
                            diag.dialog_via_closest = null;
                        }}

                        const picked = pickDialog(el);
                        pickedDialogEl = picked.el;
                        diag.dialog_source = picked.source;
                        if (picked.el) {{
                            const dr = picked.el.getBoundingClientRect();
                            diag.dialog_rect = [Math.round(dr.left), Math.round(dr.top),
                                                Math.round(dr.width), Math.round(dr.height)];
                        }} else {{
                            diag.dialog_rect = null;
                        }}
                    }} catch (_) {{ diag.dialog_rect = null; diag.dialog_source = 'error'; pickedDialogEl = null; }}

                    // 偏移模式下取元素内部左上一点，绕开中心被遮挡的情况
                    const useOffset = {use_offset};
                    diag.use_offset = useOffset;
                    const x = useOffset ? (r.left + Math.min(6, r.width / 3)) : (r.left + r.width / 2);
                    const y = useOffset ? (r.top + Math.min(6, r.height / 3)) : (r.top + r.height / 2);
                    diag.point = [Math.round(x), Math.round(y)];

                    // 命中检测：该坐标上最顶层的元素是不是目标（或其后代）
                    const hit = document.elementFromPoint(x, y);
                    const hitSelf = !!(hit && (hit === el || el.contains(hit)));
                    diag.hit_desc = desc(hit);
                    diag.hit_tag = hit ? hit.tagName.toLowerCase() : null;
                    // 与 dialog_rect 取同一个弹窗容器比对，保证两个字段口径一致
                    // （旧实现用 closest 独立判断，可能与 dialog_rect 指向不同元素）
                    diag.hit_inside_dialog = (function () {{
                        try {{
                            if (!hit) return null;
                            if (pickedDialogEl) return !!(pickedDialogEl.contains(hit));
                            return !!(hit.closest && hit.closest('.yh-dialog,.el-dialog,[role="dialog"],[class*="dialog"]'));
                        }} catch (_) {{ return null; }}
                    }})();
                    diag.attempt = {attempt_index};

                    // 2026-11-30 十二期新增（P0-2 兜底）：超大容器中心命中自家后代 → 语义不可控
                    //
                    // 实测定案（会话 266a61fe）：机构选择页 `.bs-angency-wrapper` 是 1440x960 整页容器，
                    // 点它的中心会落在「布局水平居中」的第 3 张机构卡片上。
                    // 由于 `el.contains(hit)` 判为 true，hitSelf 检查放行 → click 静默成功但选错机构。
                    // 命中检测在这里无能为力，必须显式识别并拒绝。
                    let containerTrap = null;
                    try {{
                        const vw2 = window.innerWidth || 1440;
                        const vh2 = window.innerHeight || 960;
                        const vpArea = Math.max(1, vw2 * vh2);
                        const areaRatio = (r.width * r.height) / vpArea;
                        if (areaRatio > 0.55 && hit && hit !== el && el.contains(hit)) {{
                            const hr = hit.getBoundingClientRect();
                            // 命中的后代显著小于容器 → 说明真正被点的是某个子元素，语义不可控
                            if (hr.width * hr.height < r.width * r.height * 0.5) {{
                                containerTrap = desc(hit);
                            }}
                        }}
                    }} catch (_) {{}}

                    return {{
                        ok: true, x: x, y: y, hitSelf: hitSelf,
                        hitDesc: desc(hit),
                        containerTrap: containerTrap,
                        diag: diag
                    }};
                }})()"#,
                find = super::dom_script::FIND_TARGET_JS,
                sel = sel_escaped,
                sel_diag = selector_for(target).replace('\\', "\\\\").replace('"', "\\\""),
                use_offset = use_offset,
                attempt_index = idx + 1
            );

            let res = self
                .cdp
                .send(
                    "Runtime.evaluate",
                    Some(json!({ "expression": coord_script, "returnByValue": true })),
                    sid,
                    Duration::from_secs(5),
                )
                .await?;

            let val = res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(json!({}));

            // 2026-11-30 十四期：坐标诊断落盘（click.coord）
            //
            // 设计原则与十一期一致：只落盘不进对话（避免浪费 token）。
            // 每次尝试都记一条，三次重试的横向对比能直接看出「滚动是否生效」「每轮坐标是否漂移」。
            if let Some(diag) = val.get("diag") {
                let (dx, dy) = {
                    let p = diag.get("point").and_then(|v| v.as_array());
                    match p {
                        Some(a) if a.len() == 2 => (
                            a[0].as_f64().unwrap_or(0.0),
                            a[1].as_f64().unwrap_or(0.0),
                        ),
                        _ => (0.0, 0.0),
                    }
                };
                let scroll_delta = diag.get("scroll_delta").cloned().unwrap_or(json!(null));
                let scroll_moved = scroll_delta
                    .as_array()
                    .map(|a| {
                        a.iter().any(|v| v.as_f64().unwrap_or(0.0).abs() > 0.5)
                    })
                    .unwrap_or(false);
                super::diag::log(
                    "click.coord",
                    format!(
                        "target={:?}\n{}",
                        target,
                        serde_json::to_string_pretty(&json!({
                            "attempt": diag.get("attempt"),
                            "use_offset": diag.get("use_offset"),
                            "matched_count": diag.get("matched_count"),
                            "chosen_index": diag.get("chosen_index"),
                            "matched_mode": diag.get("matched_mode"),
                            "candidates_sample": diag.get("candidates_sample"),
                            "chosen": diag.get("chosen"),
                            "chosen_text": diag.get("chosen_text"),
                            "rect_before_scroll": diag.get("rect_before_scroll"),
                            "rect_after_scroll": diag.get("rect_after_scroll"),
                            "scroll_delta": scroll_delta,
                            "scroll_moved": scroll_moved,
                            "viewport": diag.get("viewport"),
                            "in_viewport": diag.get("in_viewport"),
                            "scroll_parents": diag.get("scroll_parents"),
                            "dialog_rect": diag.get("dialog_rect"),
                            "dialog_source": diag.get("dialog_source"),
                            "dialog_via_closest": diag.get("dialog_via_closest"),
                            "point": [dx, dy],
                            "hit": diag.get("hit_desc"),
                            "hit_inside_dialog": diag.get("hit_inside_dialog"),
                            "hit_self": val.get("hitSelf"),
                            "ok": val.get("ok"),
                            "err": val.get("err"),
                        }))
                        .unwrap_or_default()
                    ),
                );

                // 强信号：元素的滚动祖先链非空 + scroll_delta 为 0 → 极可能是嵌套滚动容器导致的
                // 「scrollIntoView 未把元素真正带进视口」，坐标仍指向旧位置。
                if !scroll_moved && diag.get("in_viewport").and_then(|v| v.as_bool()) == Some(false) {
                    super::diag::log(
                        "click.coord.anomaly",
                        format!(
                            "target={:?} 元素仍在视口外且滚动无位移：scrollIntoView 可能未生效\
                             （嵌套滚动容器 / 布局尚未完成）。rect_after={:?}",
                            target,
                            diag.get("rect_after_scroll")
                        ),
                    );
                }
            }

            if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let msg = val
                    .get("err")
                    .and_then(|e| e.as_str())
                    .unwrap_or("元素坐标解析失败")
                    .to_string();
                // disabled / 不可见属于确定性失败，无需重试
                if msg.contains("disabled") || msg.contains("不可见") || msg.contains("未找到") {
                    return Err(msg);
                }
                last_hit = msg;
                continue;
            }

            let hit_self = val.get("hitSelf").and_then(|v| v.as_bool()).unwrap_or(false);
            if !hit_self {
                // 被遮挡：记录命中者，继续下一次重试
                let hit_desc_now = val
                    .get("hitDesc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("未知元素")
                    .to_string();

                // 2026-11-30 十四期：遮挡归因（这是「坐标落到弹窗外」的核心判据）
                //
                // 实测定案（会话 e330d865）：`请选择姓名` 被 `th` 遮挡、`请选择结束时间` 被
                // `td.available` 遮挡。而 th/td 是表格元素，不可能出现在弹窗内部
                // → 证明坐标确实落到了弹窗下方的列表页查询区。
                //
                // 这里把「命中者是否在同一个 dialog 内」这个关键区分记下来：
                //   · 命中者在 dialog 外 + 目标在 dialog 内 = **坐标越界**（真正的病）
                //   · 命中者在 dialog 内 = 普通遮挡（如被面板盖住）
                if let Some(diag) = val.get("diag") {
                    let hit_in_dialog = diag.get("hit_inside_dialog").and_then(|v| v.as_bool());
                    let target_in_dialog = diag.get("dialog_rect").map(|v| !v.is_null()).unwrap_or(false);
                    let verdict = match (hit_in_dialog, target_in_dialog) {
                        (Some(false), true) => {
                            "坐标越界：目标在弹窗内，但命中的元素在弹窗【外】——点击会打到弹窗下方内容"
                        }
                        (Some(true), true) => "弹窗内遮挡：命中者仍在同一弹窗内（疑似面板/浮层覆盖）",
                        _ => "无法判定（缺少弹窗信息）",
                    };
                    super::diag::log(
                        "click.blocked",
                        format!(
                            "target={:?}\nattempt={:?} point={:?}\nhit={}\nhit_inside_dialog={:?} target_in_dialog={}\nverdict={}\nscroll_delta={:?} in_viewport={:?}\nmatched_count={:?} chosen_index={:?} matched_mode={:?}\nchosen={:?}\ncandidates_sample={:?}\ndialog_rect={:?} dialog_source={:?} dialog_via_closest={:?}",
                            target,
                            diag.get("attempt"),
                            diag.get("point"),
                            hit_desc_now,
                            hit_in_dialog,
                            target_in_dialog,
                            verdict,
                            diag.get("scroll_delta"),
                            diag.get("in_viewport"),
                            diag.get("matched_count"),
                            diag.get("chosen_index"),
                            diag.get("matched_mode"),
                            diag.get("chosen"),
                            diag.get("candidates_sample"),
                            diag.get("dialog_rect"),
                            diag.get("dialog_source"),
                            diag.get("dialog_via_closest"),
                        ),
                    );
                }

                last_hit = hit_desc_now;
                continue;
            }

            // 2026-11-30 十二期新增（P0-2 兜底）：超大容器陷阱直接拒点
            //
            // 实测（会话 266a61fe）：点 `.bs-angency-wrapper`（1440x960 整页容器）中心，
            // 实际命中第 3 张机构卡片。由于 el.contains(hit) 为真，旧逻辑判定「点中自己」并放行，
            // 结果是「操作成功」但机构选错——比失败更糟，模型完全无法察觉。
            if let Some(trap) = val.get("containerTrap").and_then(|v| v.as_str()) {
                return Err(format!(
                    "目标是大面积布局容器（占视口 >55%），点击其中心会命中内部元素 `{trap}`，\
                     语义不可控，已拒绝执行。请改用更精确的 target：\
                     ① 该容器内的具体卡片/条目（probe_page 输出的 #N 或 @eX ref）；\
                     ② 或用 :has-text('目标文字') 直接定位到文字所在的叶子元素"
                ));
            }

            let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);

            // 2026-12-01 十八期：撤回十七期的 teleport 越界拦截
            //
            // 十七期曾在此处用「dialog_via_closest 为 null」判定「目标在弹窗外」并拒绝点击，
            // 但实测证明这个判据是错的（会话 38af3e9e 18:36:32）：
            //   target=".yh-select-dropdown__item:has-text('病假')" point=(620,503)
            //   dialog_rect=[428,144,584,320]（底边 464）→ 被拒绝
            // 而这次点击**完全合法**：scroll_delta=[0,-46]、hit_self=true、matched_count=1。
            //
            // 根因：**所有 teleport 浮层（下拉面板、日期面板）天然不在弹窗祖先链上**，
            // dialog_via_closest 恒为 null，因此它们全被当成可疑对象。
            // 更糟的是位置相关：默认科室(y=261)、帅帅帅(y=357) 在弹窗内不拦，
            // 只有靠下的 病假(y=503) 超出 464 才被拦 —— 同页面行为不稳定。
            //
            // 结论：该拦截收益不明（从未真正拦住外部时间条件点击），误伤风险却确实存在。
            // 现改为**仅记录不拦截**：保留诊断线索，但绝不阻断点击。
            if let Some(diag) = val.get("diag") {
                let dlg_rect = diag.get("dialog_rect").and_then(|v| v.as_array()).cloned();
                let target_in_dialog = diag
                    .get("dialog_via_closest")
                    .map(|v| !v.is_null())
                    .unwrap_or(false);
                if let Some(dr) = dlg_rect {
                    if dr.len() == 4 && !target_in_dialog {
                        let (dl, dt, dw, dh) = (
                            dr[0].as_f64().unwrap_or(0.0),
                            dr[1].as_f64().unwrap_or(0.0),
                            dr[2].as_f64().unwrap_or(0.0),
                            dr[3].as_f64().unwrap_or(0.0),
                        );
                        if dw > 0.0 && dh > 0.0 {
                            const TOL: f64 = 16.0;
                            let outside = x < dl - TOL
                                || x > dl + dw + TOL
                                || y < dt - TOL
                                || y > dt + dh + TOL;
                            if outside {
                                // 仅落盘，不阻断。供事后分析「哪些点击发生在弹窗矩形之外」。
                                super::diag::log(
                                    "click.oob_note",
                                    format!(
                                        "target={:?} point=({:.0},{:.0}) dialog_rect={:?} dialog_source={:?}\n\
                                         note=点击点位于弹窗矩形之外（已照常执行）。\
                                         若目标属于下拉/日期面板等 teleport 浮层，这是正常现象。",
                                        target, x, y, dr, diag.get("dialog_source")
                                    ),
                                );
                            }
                        }
                    }
                }
            }

            // ---- 2. 完整事件序列：移动 → 按下 → 微延迟 → 抬起 ----
            let _ = self
                .cdp
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0 })),
                    sid,
                    Duration::from_secs(3),
                )
                .await;
            self.cdp
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mousePressed", "x": x, "y": y,
                        "button": "left", "buttons": 1, "clickCount": 1
                    })),
                    sid,
                    Duration::from_secs(5),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            // mouseReleased 必须带 clickCount，否则部分 Chromium 版本不合成 click 事件
            self.cdp
                .send(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseReleased", "x": x, "y": y,
                        "button": "left", "buttons": 0, "clickCount": 1
                    })),
                    sid,
                    Duration::from_secs(5),
                )
                .await?;

            // ---- 3. 点击后复核：确认事件确实落在目标上，并检测页面是否产生可观测变化 ----
            tokio::time::sleep(Duration::from_millis(120)).await;
            let verify_script = format!(
                r#"(() => {{
                    {find}
                    const el = findTarget("{sel}");
                    if (!el) return {{ gone: true }};
                    return {{ gone: false }};
                }})()"#,
                find = super::dom_script::FIND_TARGET_JS,
                sel = sel_escaped
            );
            let _ = self
                .cdp
                .send(
                    "Runtime.evaluate",
                    Some(json!({ "expression": verify_script, "returnByValue": true })),
                    sid,
                    Duration::from_secs(3),
                )
                .await;

            // 状态变化验证：比对点击前后的页面结构指纹。
            //
            // 动机（2026-11-25 定案）：原实现只要坐标命中即返回 Ok，导致「点了没反应」的按钮
            // 被当作成功，错误只能在后续步骤暴露且无法归因 —— 这是「感觉点不准」的主因。
            //
            // 2026-11-30 误报修复：此前固定 sleep 120ms 后只采样一次指纹，导致 SPA 路由跳转
            //（如点击机构卡片后 Vue Router 切换页面）在 120ms 内尚未完成 → 指纹未变 → 误报
            //「未检测到页面可观测变化」。实测日志中出现 12 次此类误报。
            // 现改为轮询等待：最多 800ms，每 100ms 采样一次，任一次出现变化即判定生效。
            //
            // 取舍：**未变化时仍只告警、不判失败**。原因：纯点击完全可能只触发 DOM 无法观测的
            // 副作用（Canvas 绘制、WebGL 渲染、视频播放、仅 focus 无文本变化的交互）。
            // 硬判 Err 会造成大量误报并破坏可用性，因此返回警告让 Agent 自行复核。
            let mut changed = false;
            if !pre_fingerprint.is_empty() {
                for _ in 0..8 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let post_fingerprint = self.dom_fingerprint().await;
                    if !post_fingerprint.is_empty() && post_fingerprint != pre_fingerprint {
                        changed = true;
                        break;
                    }
                }
            } else {
                // 点击前未取到指纹（页面异常），无法比对，按成功处理避免噪声告警
                changed = true;
            }

            let _ = idx;
            if changed {
                return Ok(None);
            }
            return Ok(Some(
                "⚠️ 点击已派发，但在 800ms 内未检测到页面可观测变化（href / 元素数量 / 文本长度均未变）。\
                 可能原因：① 该交互仅触发 DOM 以外副作用（Canvas/WebGL/视频），属正常；\
                 ② 按钮未真正生效或事件被组件拦截；\
                 ③ 命中元素可能不是预期的那个（用文本选择器时尤其要警惕点中了外层容器）。\
                 请勿直接判定成功，务必用 probe_page / assert_text 复核实际结果。"
                    .to_string(),
            ));
        }

        // 三次都被遮挡：明确失败，绝不静默返回成功
        Err(format!(
            "CLICK_BLOCKED: 元素被遮挡无法真实点击（3 次重试后坐标仍命中的是 {last_hit}）。\
             常见原因：弹窗遮罩未关闭、元素正在动画中、或按钮被其它浮层覆盖。",
        ))
    }

    /// 采集当前页面的轻量结构指纹，用于判定交互是否产生了可观测的页面变化。
    ///
    /// 设计取舍：只用 `href` / 元素数量 / 可见文本长度三者拼接，**不做加密哈希**——
    /// 目的是低成本区分「页面基本没动」与「页面明显变了」，而非精确 diff。
    /// 注意：该指纹无法观测 Canvas/WebGL/视频等像素级副作用，也无法感知文本长度不变的内容替换，
    /// 因此调用方**只能把「未变化」当作提示而非失败依据**。
    pub async fn dom_fingerprint(&self) -> String {
        let sid = Some(self.target_session_id.as_str());
        let script = r#"(() => {
            try {
                const elCount = document.querySelectorAll('*').length;
                const textLen = (document.body && document.body.innerText || '').length;
                return location.href + '|' + elCount + '|' + textLen;
            } catch (e) { return ''; }
        })()"#;
        let res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({ "expression": script, "returnByValue": true })),
                sid,
                Duration::from_secs(3),
            )
            .await;
        match res {
            Ok(v) => v
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            Err(_) => String::new(),
        }
    }

    /// 通过 CDP 真实键盘事件输入文本（聚焦 + insertText），isTrusted = true
    pub async fn real_fill_by_selector(&self, target: &str, text: &str) -> Result<(), String> {
        let sid = Some(self.target_session_id.as_str());

        // 1. 聚焦元素并清空
        let focus_script = format!(
            r#"(() => {{
                {find}
                const el = findTarget("{sel}");
                if (!el) return {{ ok: false, err: "未找到目标元素" }};
                if (el.disabled) return {{ ok: false, err: "元素处于 disabled 状态" }};
                if (el.readOnly) return {{ ok: false, err: "元素处于 readonly 状态" }};
                el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                el.focus();
                try {{ el.select && el.select(); }} catch (_) {{}}
                return {{ ok: true }};
            }})()"#,
            find = super::dom_script::FIND_TARGET_JS,
            sel = selector_for(target).replace('"', "\\\"")
        );
        let res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({ "expression": focus_script, "returnByValue": true })),
                sid,
                Duration::from_secs(5),
            )
            .await?;
        let val = res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(json!({}));
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(val
                .get("err")
                .and_then(|e| e.as_str())
                .unwrap_or("元素聚焦失败")
                .to_string());
        }

        // 2. 真实文本输入
        self.cdp
            .send("Input.insertText", Some(json!({ "text": text })), sid, Duration::from_secs(5))
            .await?;

        // 3. 同步派发 input/change/blur，兜住 Vue v-model 与 Element UI 校验
        let sync_script = r#"(() => {
            const a = document.activeElement;
            if (a && (a.tagName === 'INPUT' || a.tagName === 'TEXTAREA' || a.isContentEditable)) {
                a.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
                a.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
                a.dispatchEvent(new Event('blur', { bubbles: true, composed: true }));
            }
        })()"#;
        let _ = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({ "expression": sync_script, "returnByValue": false })),
                sid,
                Duration::from_secs(3),
            )
            .await;

        // 4. 回读校验（2026-11-30 十三期新增，P0-1）
        //
        // 实测缺陷（会话 6e9127f0 seq=29）：fill 报 ✅，但随即 probe_page 显示 value 仍为空。
        // 受控组件（日期/时间/只读选择框）会丢弃任何非面板来源的赋值，
        // 真实键盘输入同样无效 —— 因为组件根本不监听这个 input 的输入，只认面板回调。
        //
        // 这里做一次回读：值没进去就把「实际值」返回给上层，由上层转成 ⚠️ 提醒而非假成功。
        let verify_script = format!(
            r#"(() => {{
                {find}
                const el = findTarget("{sel}");
                if (!el) return {{ found: false }};
                let v = null;
                try {{
                    v = (el.value !== undefined && el.value !== null)
                        ? String(el.value)
                        : String((el.innerText || el.textContent) || '');
                }} catch (_) {{ v = null; }}
                const ph = (el.getAttribute && el.getAttribute('placeholder')) || '';
                const inPicker = !!(el.closest && el.closest(
                    '.yh-date-picker,.yh-picker-panel,.yh-time-picker,[class*="date-picker"],[class*="picker-panel"]'));
                const dateLike = inPicker || /日期|时间|date|time/i.test(ph);
                return {{ found: true, value: v, date_like: dateLike, placeholder: ph }};
            }})()"#,
            find = super::dom_script::FIND_TARGET_JS,
            sel = selector_for(target).replace('"', "\\\"")
        );
        let vres = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({ "expression": verify_script, "returnByValue": true })),
                sid,
                Duration::from_secs(5),
            )
            .await;

        if let Ok(res) = vres {
            let val = res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(json!({}));
            if val.get("found").and_then(|v| v.as_bool()) == Some(true) {
                let actual = val.get("value").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let date_like = val.get("date_like").and_then(|v| v.as_bool()).unwrap_or(false);
                let norm = |s: &str| s.replace(['\u{00a0}'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
                let want = norm(text);
                let got = norm(&actual);
                let applied = got == want || (!want.is_empty() && got.contains(&want));
                if !applied {
                    let detail = if date_like {
                        format!(
                            "该控件是日期/时间选择器（受控组件），键盘输入与合成赋值都会被组件丢弃（回读实际为 `{}`）。\
                             请改用 set_datetime（target 传本输入框选择器，value 传期望值）。",
                            if actual.is_empty() { "空" } else { actual.as_str() }
                        )
                    } else {
                        format!(
                            "期望 `{}`，回读实际为 `{}`。该控件可能是受控组件（只读选择框/树形/富文本），\
                             请改用 pick_* / set_datetime，或先 probe_page 确认控件类型。",
                            text,
                            if actual.is_empty() { "空" } else { actual.as_str() }
                        )
                    };
                    // 用特殊前缀让上层识别为「降级提醒」而非硬失败
                    return Err(format!("__VALUE_NOT_APPLIED__{detail}"));
                }
            }
        }

        Ok(())
    }

    /// 轮询单次判定脚本，直到返回 success=true 或超时
    ///
    /// 替代固定 sleep：慢的时候不误判失败，快的时候不无谓空等。
    pub async fn poll_until(
        &self,
        script: &str,
        timeout_ms: u64,
        poll_interval_ms: u64,
    ) -> Result<(bool, String, String), String> {
        let sid = Some(self.target_session_id.as_str());
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_err = String::new();

        loop {
            let res = self
                .cdp
                .send(
                    "Runtime.evaluate",
                    Some(json!({ "expression": script, "returnByValue": true })),
                    sid,
                    Duration::from_secs(10),
                )
                .await;

            match res {
                Ok(eval_res) => {
                    let val = eval_res
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .cloned()
                        .unwrap_or(json!({}));
                    let ok = val.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
                    if ok {
                        let extra = val.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
                        return Ok((true, extra, String::new()));
                    }
                    if let Some(e) = val.get("error").and_then(|e| e.as_str()) {
                        last_err = e.to_string();
                    }
                }
                Err(e) => {
                    last_err = e;
                }
            }

            if std::time::Instant::now() >= deadline {
                let waited = timeout_ms;
                return Ok((
                    false,
                    String::new(),
                    if last_err.is_empty() {
                        format!("等待超时（{waited}ms）")
                    } else {
                        format!("等待超时（{waited}ms）：{last_err}")
                    },
                ));
            }
            tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
        }
    }

    /// 在途网络请求数快照（总数 + 前几条 "METHOD URL" 样本）
    ///
    /// 用于 `wait_for_network_idle` 做真实「网络静默」判定：
    /// 只看 `document.readyState` 无法反映 SPA 的 XHR/fetch 在途状态。
    pub async fn inflight_requests(&self, sample: usize) -> (usize, Vec<String>) {
        self.cdp.inflight_requests(sample).await
    }

    pub async fn interact(&self, action: &str, target: &str, value: Option<&str>) -> Result<BrowserDebugState, String> {
        let sid = Some(self.target_session_id.as_str());
        let script = build_interact_script(action, target, value);

        let eval_res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "returnByValue": true,
                    "awaitPromise": true
                })),
                sid,
                Duration::from_secs(10),
            )
            .await?;

        // 检查执行结果
        if let Some(err) = eval_res
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.get("error"))
            .and_then(|e| e.as_str())
        {
            return Err(format!("操作失败: {err}"));
        }

        // 若是点击或按回车操作，等待单页应用路由跳转与网络请求响应（1000ms 智能防抖）
        let wait_ms = if action == "click" || action == "press_enter" {
            1000
        } else {
            300
        };
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;

        self.get_debug_state().await
    }

    /// 轻量读取当前页面 URL（不触发完整 DOM 抽取，供流程库派生 host 用）
    ///
    /// 历史教训：`get_debug_state` 会跑 `EXTRACT_TREE_SCRIPT` 遍历整棵 DOM，
    /// 仅为拿一个 host 就付这份代价会让 save/load 流程工具变得和 probe_page 一样慢，
    /// 反而失去了「省步数」的意义。
    pub async fn current_url(&self) -> Result<String, String> {
        let sid = Some(self.target_session_id.as_str());
        let eval_res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": "window.location.href || ''",
                    "returnByValue": true
                })),
                sid,
                Duration::from_secs(5),
            )
            .await?;
        Ok(eval_res
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn get_debug_state(&self) -> Result<BrowserDebugState, String> {
        let sid = Some(self.target_session_id.as_str());
        let eval_res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": EXTRACT_TREE_SCRIPT,
                    "returnByValue": true
                })),
                sid,
                Duration::from_secs(10),
            )
            .await?;

        let val = eval_res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null);

        let url = val.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
        let title = val.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();

        let mut elements = Vec::new();
        if let Some(arr) = val.get("elements").and_then(|e| e.as_array()) {
            for item in arr {
                elements.push(InteractiveElement {
                    ref_id: item.get("ref").and_then(|r| r.as_str()).unwrap_or("").to_string(),
                    tag: item.get("tag").and_then(|t| t.as_str()).unwrap_or("").to_string(),
                    r#type: item.get("type").and_then(|t| t.as_str()).map(|s| s.to_string()),
                    name: item.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()),
                    placeholder: item.get("placeholder").and_then(|p| p.as_str()).map(|s| s.to_string()),
                    text: item.get("text").and_then(|t| t.as_str()).map(|s| s.to_string()),
                    value: item.get("value").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    href: item.get("href").and_then(|h| h.as_str()).map(|s| s.to_string()),
                    in_dialog: item.get("inDialog").and_then(|d| d.as_bool()).unwrap_or(false),
                });
            }
        }

        let mut notices = Vec::new();
        if let Some(arr) = val.get("notices").and_then(|n| n.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    notices.push(s.to_string());
                }
            }
        }

        let mut dom_overlays = Vec::new();
        if let Some(arr) = val.get("dom_overlays").and_then(|o| o.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    dom_overlays.push(s.to_string());
                }
            }
        }

        let mut tables = Vec::new();
        if let Some(arr) = val.get("tables").and_then(|t| t.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    tables.push(s.to_string());
                }
            }
        }

        let console_errors = {
            let logs = self.cdp.console_logs.lock().await;
            logs.iter()
                .filter(|l| l.contains("[Console.error]") || l.contains("[Uncaught Exception]") || l.contains("[Log.error]"))
                .cloned()
                .collect()
        };

        let network_errors = {
            let net = self.cdp.network_errors.lock().await;
            net.clone()
        };

        // 【2026-12-14 新增】取走近期弹窗记录（**取后即清**）。
        //
        // 为什么取后即清：这是一条「一次性告知」通道，不是历史查询。
        // 若不清空，Agent 每次 get_debug_state 都会看到同一个老弹窗，
        // 误以为页面还在被它挡着，反复尝试处理。
        // 面板轮询也一样 —— 弹窗已被自动 dismiss，提示只需出现一轮。
        let js_dialogs = {
            let mut dialogs = self.cdp.dialog_events.lock().await;
            if dialogs.is_empty() {
                Vec::new()
            } else {
                let taken = std::mem::take(&mut *dialogs);
                taken
                    .into_iter()
                    .map(|d| {
                        let extra = if d.dialog_type == "prompt" && !d.default_prompt.is_empty() {
                            format!("，默认输入值: {:?}", d.default_prompt)
                        } else {
                            String::new()
                        };
                        format!(
                            "【已被自动取消】类型={}，内容={:?}{}。页面曾因此阻塞，请判断是否需重新触发该操作。",
                            d.dialog_type, d.message, extra
                        )
                    })
                    .collect()
            }
        };

        let page_state = super::evaluator::evaluate_page_state(self).await;

        let viewport = val
            .get("viewport")
            .and_then(|vp| serde_json::from_value::<ViewportInfo>(vp.clone()).ok())
            .unwrap_or_default();

        let hidden_elements_count = val
            .get("hidden_elements_count")
            .and_then(|h| h.as_u64())
            .unwrap_or(0) as usize;

        Ok(BrowserDebugState {
            url,
            title,
            viewport,
            elements,
            hidden_elements_count,
            console_errors,
            network_errors,
            tables,
            notices,
            dom_overlays,
            page_state,
            js_dialogs,
        })
    }

    pub async fn capture_screenshot(&self, full_page: bool) -> Result<String, String> {
        let sid = Some(self.target_session_id.as_str());
        let mut params = json!({ "format": "jpeg", "quality": 85 });
        if full_page {
            params["captureBeyondViewport"] = json!(true);
        }
        // 【2026-12-14 超时对齐】超时必须按「视口 / 全页」分档，不能一刀切。
        //
        // 背景（定格根因 L1）：前端轮询一次调用本函数时给的是 **8s** 超时，
        // 而这里统一要 20s —— 后端永远晚于前端返回，于是**每次轮询都留下一个悬空请求**，
        // 与 Agent 的 browser_batch 抢同一条 WebSocket 读循环，越轮询越堵直到界面定格。
        //
        // 但压成 7s 会连带打死全页长截图：前端给长图的是 **30s**（BrowserInspector.tsx 全页长图按钮），
        // 长图本身就慢得多，7s 必然失败。因此必须分档：
        //   · 视口截图 7s — 必须**小于**前端 8s，保证后端先返回、前端永不悬空；
        //   · 全页长图 28s — 必须**小于**前端 30s，同理。
        // 两档都留了 1~2s 余量给 IPC 序列化与跨进程传输。
        let timeout = if full_page {
            Duration::from_secs(28)
        } else {
            Duration::from_secs(7)
        };
        let res = self
            .cdp
            .send(
                "Page.captureScreenshot",
                Some(params),
                sid,
                timeout,
            )
            .await?;

        res.get("data")
            .and_then(|d| d.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "截图失败: 未返回图像数据".to_string())
    }

    pub async fn scroll(
        &self,
        direction: Option<&str>,
        distance: Option<f64>,
        target: Option<&str>,
    ) -> Result<BrowserDebugState, String> {
        let sid = Some(self.target_session_id.as_str());
        let script = build_scroll_script(direction.unwrap_or("down"), distance, target);

        let eval_res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "returnByValue": true,
                    "awaitPromise": true
                })),
                sid,
                Duration::from_secs(10),
            )
            .await?;

        if let Some(err) = eval_res
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.get("error"))
            .and_then(|e| e.as_str())
        {
            return Err(format!("滚动操作失败: {err}"));
        }

        tokio::time::sleep(Duration::from_millis(400)).await;
        self.get_debug_state().await
    }

    pub async fn user_wheel(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<(), String> {
        let sid = Some(self.target_session_id.as_str());
        let params = json!({
            "type": "mouseWheel",
            "x": x,
            "y": y,
            "deltaX": delta_x,
            "deltaY": delta_y
        });
        self.cdp.send("Input.dispatchMouseEvent", Some(params), sid, Duration::from_secs(5)).await?;
        Ok(())
    }

    pub async fn open_devtools_window(&self) -> Result<(), String> {
        let clean_ws = self.ws_url.trim_start_matches("ws://").trim_start_matches("http://");
        let host_port = clean_ws.split('/').next().unwrap_or("127.0.0.1");

        let inspector_url = format!(
            "http://{host_port}/devtools/inspector.html?ws={host_port}/devtools/page/{}",
            self.target_id
        );

        #[cfg(windows)]
        {
            let res = std::process::Command::new("cmd")
                .args(["/c", "start", "", &inspector_url])
                .spawn();
            if let Err(e) = res {
                return Err(format!("唤起独立调试窗口失败: {e}"));
            }
        }

        #[cfg(not(windows))]
        {
            let res = std::process::Command::new("xdg-open")
                .arg(&inspector_url)
                .spawn();
            if let Err(e) = res {
                return Err(format!("唤起独立调试窗口失败: {e}"));
            }
        }

        Ok(())
    }

    /// 在坐标处派发一次真实鼠标点击。
    ///
    /// # 聚焦语义（2026-12-02 重构）
    ///
    /// 本函数**不再**用启发式去猜「点中了哪个输入框并强制聚焦」。
    /// 真实点击输入框时，浏览器本身就会聚焦（HTML 规范行为）。
    ///
    /// 旧的「智能聚焦双重兜底」包含 `el.querySelector('input…')` 无限深度后代搜索，
    /// 导致点击 body / #app 等任何容器都会命中其内部第一个输入框并 `focus()`，
    /// 进而让 `query_focused_element` 如实报告 `editable=true`、前端误判用户点了输入框。
    ///
    /// 现在只保留**精确兜底**（见 `focus::FocusScripts::build_precise_fallback_script`）：
    /// 仅在「点击确实无法让浏览器聚焦」的客观条件（`pointer-events: none`）下才修正。
    ///
    /// 返回值：是否执行了精确兜底聚焦，供 `query_focused_element` 标记 `source`。
    pub async fn user_click(&self, x: f64, y: f64) -> Result<bool, String> {
        let sid = Some(self.target_session_id.as_str());

        // 1. 确保页面获得窗口前台焦点 (Focus Emulation)
        let _ = self.cdp.send("Emulation.setFocusEmulationEnabled", Some(json!({ "enabled": true })), sid, Duration::from_secs(2)).await;

        // 2. 模拟真实光标移动 (mouseMoved) 触发 hover / active 态
        let move_evt = json!({
            "type": "mouseMoved",
            "x": x,
            "y": y
        });
        let _ = self.cdp.send("Input.dispatchMouseEvent", Some(move_evt), sid, Duration::from_secs(3)).await;

        // 3. 模拟鼠标左键按下 (mousePressed)
        let press = json!({
            "type": "mousePressed",
            "x": x,
            "y": y,
            "button": "left",
            "clickCount": 1
        });
        self.cdp.send("Input.dispatchMouseEvent", Some(press), sid, Duration::from_secs(5)).await?;

        // 真实人类物理按压微延迟 35ms，确保框架事件监听器可靠捕获完整点击动作
        tokio::time::sleep(Duration::from_millis(35)).await;

        // 4. 模拟鼠标左键抬起 (mouseReleased)
        let release = json!({
            "type": "mouseReleased",
            "x": x,
            "y": y,
            "button": "left"
        });
        self.cdp.send("Input.dispatchMouseEvent", Some(release), sid, Duration::from_secs(5)).await?;

        // 5. 精确兜底：仅在点击确实无法抵达（pointer-events:none）且落在已知 UI 库包装层时修正
        let fallback_script = super::focus::FocusScripts::build_precise_fallback_script(x, y);
        let fallback_applied = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": fallback_script,
                    "returnByValue": true
                })),
                sid,
                Duration::from_secs(2),
            )
            .await
            .ok()
            .and_then(|res| res.get("result").and_then(|r| r.get("value")).cloned())
            .and_then(|v| v.get("applied").and_then(|a| a.as_bool()))
            .unwrap_or(false);

        Ok(fallback_applied)
    }

    /// 查询当前页面焦点元素及其**来源**（2026-12-02 重构）。
    ///
    /// 返回结构见 [`super::focus::FocusScripts::build_query_script`]：
    /// `{ editable, source, tag, type, placeholder, value, readOnly, name, hitEditable }`
    ///
    /// `source` 用于让前端区分：
    /// - `native`：浏览器原生聚焦（可信，可自动聚焦面板输入框）
    /// - `fallback`：精确兜底聚焦（pointer-events:none 场景，可信）
    /// - `none`：无可用输入焦点（前端应释放面板输入框焦点）
    ///
    /// 已知限制：跨 iframe 场景下 `activeElement` 只能拿到 IFRAME 元素本身，会被判为不可输入。
    pub async fn query_focused_element(
        &self,
        x: Option<f64>,
        y: Option<f64>,
        fallback_applied: bool,
    ) -> Option<serde_json::Value> {
        let sid = Some(self.target_session_id.as_str());
        let script = super::focus::FocusScripts::build_query_script(x, y, fallback_applied);

        let res = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "returnByValue": true
                })),
                sid,
                Duration::from_secs(3),
            )
            .await
            .ok()?;

        res.get("result")
            .and_then(|r| r.get("value"))
            .cloned()
    }

    /// 向当前聚焦元素插入文本。
    ///
    /// # 聚焦语义（2026-12-02 重构）
    ///
    /// 旧实现会在「当前无输入焦点」时自动猜一个「视口内首个可见输入框」并聚焦，
    /// 这会把文字**静默送进错误字段**——比明确报错危害大得多。
    ///
    /// 现在改为：先校验 `activeElement` 是否可接受文本输入（规则与
    /// [`super::focus::FocusScripts`] 同源，杜绝规则漂移），
    /// 不可输入则明确返回错误，由用户在面板上重新点击目标输入框。
    pub async fn user_type_text(&self, text: &str) -> Result<(), String> {
        let sid = Some(self.target_session_id.as_str());

        // 1. 确保页面获得焦点
        let _ = self.cdp.send("Emulation.setFocusEmulationEnabled", Some(json!({ "enabled": true })), sid, Duration::from_secs(2)).await;

        // 2. 输入前校验：当前 activeElement 必须是可接受文本输入的元素
        let precheck = super::focus::FocusScripts::build_type_precheck_script();
        let focused_ok = self
            .cdp
            .send(
                "Runtime.evaluate",
                Some(json!({ "expression": precheck, "returnByValue": true })),
                sid,
                Duration::from_secs(2),
            )
            .await
            .ok()
            .and_then(|res| res.get("result").and_then(|r| r.get("value")).cloned())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !focused_ok {
            return Err(
                "当前没有聚焦的输入框，请先点击目标输入框再输入（已不再自动猜测页面上的第一个输入框）".to_string()
            );
        }

        // 3. 调用 CDP 输入文字
        let params = json!({ "text": text });
        self.cdp.send("Input.insertText", Some(params), sid, Duration::from_secs(5)).await?;

        // 4. 派发 input 与 change 事件，确保 Vue 3 / React 的响应式受控表单 (v-model) 彻底同步
        let sync_script = r#"(() => {
            const active = document.activeElement;
            if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA')) {
                active.dispatchEvent(new Event('input', { bubbles: true }));
                active.dispatchEvent(new Event('change', { bubbles: true }));
            }
        })()"#;
        let _ = self.cdp.send(
            "Runtime.evaluate",
            Some(json!({ "expression": sync_script, "returnByValue": false })),
            sid,
            Duration::from_secs(2),
        ).await;

        Ok(())
    }

    pub async fn close(&self) {
        // 【2026-12-02 决策】此处原有 `save_storage_state()` 自动固化快照，已随快照机制整体删除。

        // 若是通过全局 BrowserDaemon 运行的隔离上下文
        if let Some(ref cid) = self.context_id {
            let daemon = super::transport::global_browser_daemon();
            let _ = daemon.close_target(&self.target_id).await;
            let _ = daemon.dispose_context(cid).await;
            return;
        }

        // 若是独立实体窗口进程
        let mut child_guard = self._child.lock().await;
        if let Some(mut child) = child_guard.take() {
            #[cfg(windows)]
            if let Some(pid) = child.id() {
                crate::tools::kill_process_tree(pid);
            }
            let _ = child.kill().await;
        }

        // 【2026-12-02 决策】取消 token 缓存流程后，profile 全部为一次性临时目录
        // （`gui_{uuid}`），因此关闭时必须无条件清理，避免磁盘垃圾堆积。
        // 浏览器不再保留任何登录态：Cookies / LocalStorage / IndexedDB / 磁盘缓存
        // 随目录删除一并消失，下次启动必为全新干净环境。
        if let Some(ref p) = self.profile_dir {
            let _ = tokio::fs::remove_dir_all(p).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(ref_id: &str, placeholder: &str, in_dialog: bool) -> InteractiveElement {
        InteractiveElement {
            ref_id: ref_id.to_string(),
            tag: "input".to_string(),
            r#type: Some("text".to_string()),
            name: None,
            placeholder: Some(placeholder.to_string()),
            text: None,
            value: None,
            href: None,
            in_dialog,
        }
    }

    fn state_with(elements: Vec<InteractiveElement>) -> BrowserDebugState {
        BrowserDebugState {
            url: "http://a".to_string(),
            title: "T".to_string(),
            viewport: ViewportInfo::default(),
            elements,
            hidden_elements_count: 0,
            console_errors: Vec::new(),
            network_errors: Vec::new(),
            tables: Vec::new(),
            notices: Vec::new(),
            dom_overlays: Vec::new(),
            page_state: Default::default(),
            js_dialogs: Vec::new(),
        }
    }

    /// 复现实测痛点：弹窗内与外层页面存在同 placeholder 的 input（指纹仅差 _2/_3 后缀），
    /// 必须分组展示，否则 Agent 无法判断该填哪个。
    #[test]
    fn test_elements_grouped_by_dialog_membership() {
        let st = state_with(vec![
            el("@eaaa", "请输入", false),
            el("@eaaa_2", "请输入", true),
            el("@eaaa_3", "请输入", true),
        ]);
        let md = st.to_markdown();
        assert!(md.contains("**弹窗内元素**"), "应有弹窗内元素分组: {md}");
        assert!(md.contains("**页面元素**"), "应有页面元素分组: {md}");
        assert!(md.contains("其中弹窗内 2 个"), "应统计弹窗内元素数: {md}");
        // 弹窗内分组必须出现在页面元素分组之前
        let dlg_pos = md.find("**弹窗内元素**").unwrap();
        let page_pos = md.find("**页面元素**").unwrap();
        assert!(dlg_pos < page_pos, "弹窗内元素应优先展示");
    }

    /// 【2026-12-14】JS 原生弹窗回执必须出现在 markdown 里，且措辞要让 Agent
    /// 明白「操作被取消了、并未执行」。这是防止 Agent 误判「删除成功」的关键。
    #[test]
    fn test_js_dialogs_surface_in_markdown() {
        let mut st = state_with(Vec::new());
        assert!(!st.to_markdown().contains("浏览器弹窗拦截记录"), "无弹窗时不应出现该区块");

        st.js_dialogs = vec![
            "【已被自动取消】类型=confirm，内容=\"确认删除该条记录？\"。页面曾因此阻塞，请判断是否需重新触发该操作。".to_string(),
        ];
        let md = st.to_markdown();
        assert!(md.contains("浏览器弹窗拦截记录"), "应出现弹窗拦截区块: {md}");
        assert!(md.contains("确认删除该条记录？"), "应回显弹窗正文: {md}");
        // 必须明确告知「实际并未执行」，否则 Agent 会以为操作成功了
        assert!(md.contains("实际并未执行"), "必须说明操作未执行: {md}");
        // 不能误导 Agent 去「点确认」
        assert!(md.contains("已自动取消"), "必须说明已被取消: {md}");
    }

    #[test]
    fn test_elements_ungrouped_when_no_dialog() {
        let st = state_with(vec![el("@eaaa", "请输入", false)]);
        let md = st.to_markdown();
        assert!(!md.contains("**弹窗内元素**"), "无弹窗内元素时不应出现空分组: {md}");
        assert!(md.contains("@eaaa"), "普通元素仍须列出: {md}");
    }

    #[test]
    fn test_in_dialog_omitted_from_json_when_false() {
        // inDialog=false 不应污染既有 JSON 契约
        let v = serde_json::to_value(el("@e1", "请输入", false)).unwrap();
        assert!(v.get("in_dialog").is_none(), "false 时不应序列化 in_dialog: {v}");
        let v2 = serde_json::to_value(el("@e2", "请输入", true)).unwrap();
        assert_eq!(v2.get("in_dialog").and_then(|x| x.as_bool()), Some(true));
    }
}
