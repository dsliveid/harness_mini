//! # 最小 CDP（Chrome DevTools Protocol）客户端 —— 键盘注入的唯一可行通道
//!
//! ## 为什么必须有这个文件（P0-A 实测结论，硬约束）
//! 在隐藏桌面上对 Chromium 系应用做**键盘注入**，原生 Win32 的 6 条通道**全部无效**：
//!
//! | 原生通道 | API 返回值 | 实际语义 |
//! |---|---|---|
//! | `PostMessage(WM_CHAR/WM_KEYDOWN)` | True | 无效（消息被渲染进程的 IPC 层丢弃） |
//! | `SendMessageTimeoutW` | 成功 | 无效 |
//! | `SetKeyboardState` + `PostMessage` | True | 无效 |
//! | `AttachThreadInput` + `SetFocus` + 按键 | 成功 | 无效 |
//! | 发给子窗口（渲染表面 HWND） | True | 无效 |
//! | 字符直发（WM_CHAR 逐字） | True | 无效 |
//!
//! 唯一有效的是 **CDP**：`--remote-debugging-port=<port>` → `GET /json/list` →
//! `webSocketDebuggerUrl` → `Input.dispatchKeyEvent` / `Input.insertText`。
//! P0-A 已实测通过：`Ctrl+Shift+P` 能弹出命令面板、`insertText "abc"` 后输入框内容为 `>abc`。
//!
//! ## 两个必须记住的实测踩坑
//! 1. **`--remote-debugging-port` 必须在进程启动时就加上**：进程跑起来之后无法事后挂载。
//!    因此「键盘是否可用」这件事的判定必须**前移到启动策略**（见 `probe::ProbeOpts::cdp_port`）。
//! 2. **DevTools 的 JSON 输出是 `"key": "value"`（冒号后有空格）**。P0 探针曾用字符串
//!    `IndexOf("\"key\":\"")` 匹配，因空格而误判「找不到 webSocketDebuggerUrl」→ 假 FAIL。
//!    本文件一律走 `serde_json` 结构化解析，从根上避免空白敏感问题。
//!
//! ## 为什么不复用 `browser/transport/cdp.rs`
//! 那是浏览器域的长连接会话客户端（带事件订阅、pending map、target 级 sessionId 路由）。
//! 桌面注入只需「一次性连接 → 发 1~2 条 Input.* 命令 → 关闭」，是极短命同步语义。
//! 复用会把 desktop 域和 browser 域的生命周期绑在一起（browser 会话被回收就会牵连注入），
//! 因此这里刻意写一个**独立、无状态、零事件订阅**的精简客户端。
//! 代理环境变量的规避逻辑则照抄 browser 域的结论（见 `connect_without_proxy`）。

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// 单条 CDP 命令的默认超时。
///
/// 取 5s：`Input.*` 是纯本地渲染进程调用，正常在毫秒级返回；
/// 5s 都没回说明 WebSocket 半死（进程卡住/端口被别的进程占用），
/// 再等只会把上层工具调用一起拖死。
pub const DEFAULT_CDP_TIMEOUT: Duration = Duration::from_secs(5);

/// DevTools HTTP 端点探测超时。localhost 握手正常在 10ms 内完成，1.5s 已是极宽松上限。
pub const DEVTOOLS_HTTP_TIMEOUT: Duration = Duration::from_millis(1500);

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 在无代理干扰的连接上下文中执行 WebSocket 连接。
///
/// 与 `browser/transport/cdp.rs::connect_without_proxy` 同源结论（2026-11-24 定位）：
/// `tokio-tungstenite` 会读取进程级代理环境变量且**不认 `NO_PROXY`**，
/// 导致本机 `ws://127.0.0.1:<port>` 被送去代理中转 → 握手等代理超时（6~7s）或帧不透传。
/// 这里在连接期间临时移除代理变量，连接完成立即恢复。
async fn connect_without_proxy(
    ws_url: &str,
) -> Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    const PROXY_VARS: [&str; 6] = [
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
    ];
    let saved: Vec<(String, String)> = PROXY_VARS
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_string(), v)))
        .collect();
    for (k, _) in &saved {
        std::env::remove_var(k);
    }
    let result = tokio_tungstenite::connect_async(ws_url).await;
    for (k, v) in saved {
        std::env::set_var(k, v);
    }
    result
}

/// 从 `http://127.0.0.1:<port>/json/list` 取页面级 `webSocketDebuggerUrl`。
///
/// 为什么取 **page**（`type == "page"`）而不是 browser 级端点：
/// `Input.insertText` / `Input.dispatchKeyEvent` 是 **target 级**命令，
/// 必须打到页面 target 的 WebSocket 上；打 browser 端点会返回
/// `'Input.insertText' wasn't found`（P0 阶段的真实报错）。
///
/// 解析一律走 `serde_json::Value`，**不做字符串匹配**（DevTools 输出 `"key": "value"` 带空格）。
pub async fn discover_ws_url(port: u16) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{port}/json/list");
    // `.no_proxy()`：同 WebSocket 的坑，回环地址绝不能走代理
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(DEVTOOLS_HTTP_TIMEOUT)
        .build()
        .map_err(|e| format!("构造 DevTools HTTP 客户端失败: {e}"))?;

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("请求 {url} 失败（目标进程可能未开启 --remote-debugging-port）: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "DevTools 端点 {url} 返回 HTTP {}（端口可能被其它服务占用）",
            resp.status().as_u16()
        ));
    }

    let body = resp
        .text()
        .await
        .map_err(|e| format!("读取 {url} 响应失败: {e}"))?;

    pick_page_ws_url(&body)
}

/// 从 `/json/list` 的 JSON 文本里挑出 page 级 `webSocketDebuggerUrl`（纯逻辑，可单测）。
///
/// 挑选优先级：
/// 1. `type == "page"` 且 `webSocketDebuggerUrl` 非空 → 直接返回（最常见）；
/// 2. 若一个 page 都没有（如仅有 service worker / iframe），退化为「任意带 ws url 的条目」，
///    并在错误文案里说明退化原因 —— 绝不静默返回空串让上层收到莫名的连接失败。
pub fn pick_page_ws_url(body: &str) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|e| format!("解析 /json/list 失败（响应不是合法 JSON）: {e}"))?;
    let arr = parsed
        .as_array()
        .ok_or_else(|| "解析 /json/list 失败：顶层不是数组".to_string())?;

    let ws_of = |v: &Value| -> Option<String> {
        v.get("webSocketDebuggerUrl")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    for item in arr {
        let is_page = item
            .get("type")
            .and_then(|t| t.as_str())
            .map(|t| t.eq_ignore_ascii_case("page"))
            .unwrap_or(false);
        if is_page {
            if let Some(ws) = ws_of(item) {
                return Ok(ws);
            }
        }
    }
    for item in arr {
        if let Some(ws) = ws_of(item) {
            return Ok(ws);
        }
    }
    Err("DevTools /json/list 中没有任何带 webSocketDebuggerUrl 的 target\
         （页面可能全部处于非 200 状态，或该端口不是 Chromium DevTools）"
        .to_string())
}

/// 一条按键（含修饰符）的 CDP 描述。
///
/// `modifiers` 沿用 CDP 的位掩码：Alt=1、Ctrl=2、Meta=4、Shift=8。
/// 这个位序是**反直觉的**（不是 Win32 的 CTRL=2/SHIFT=4 顺序），必须照 CDP 规范写，
/// 否则 `Ctrl+Shift+P` 会变成「Ctrl+Meta+P」而静默无效。
#[derive(Clone, Debug, PartialEq)]
pub struct KeyStroke {
    /// CDP `key` 字段：可打印字符用小写字母（如 `"p"`），功能键用规范名（如 `"Enter"`）
    pub key: String,
    /// CDP `code` 字段：物理键位（如 `"KeyP"`、`"F5"`、`"Enter"`）
    pub code: String,
    /// Windows 虚拟键码（`windowsVirtualKeyCode` / `nativeVirtualKeyCode` 共用）
    pub windows_vk: i32,
    /// CDP modifiers 位掩码
    pub modifiers: i32,
    /// 需要真正输入字符时附带的文本（`keyDown` 分支专用；快捷键为 None）
    pub text: Option<String>,
}

const MOD_ALT: i32 = 1;
const MOD_CTRL: i32 = 2;
const MOD_META: i32 = 4;
const MOD_SHIFT: i32 = 8;

/// 解析 `"Ctrl+Shift+P"` 这类快捷键描述（纯逻辑，可单测）。
///
/// 支持的修饰符写法（大小写不敏感）：`Ctrl`/`Control`、`Shift`、`Alt`、`Win`/`Meta`/`Super`。
/// 主键支持：A-Z、0-9、F1-F12、Enter、Escape/Esc、Tab、Backspace、Delete、Space、
/// Insert、Home、End、PageUp/PageDown、方向键。
///
/// 设计取舍：**不支持就不猜**。未知主键直接返回 Err 而不是映射成某个默认键 ——
/// 静默映射会说出「成功」但按错键，是本项目明确禁止的失败模式。
pub fn parse_key_combo(spec: &str) -> Result<KeyStroke, String> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err("按键描述为空".to_string());
    }
    let parts: Vec<&str> = raw.split('+').map(|s| s.trim()).collect();
    let key_part = *parts
        .last()
        .ok_or_else(|| format!("按键描述无法解析: {spec}"))?;
    if key_part.is_empty() {
        return Err(format!("按键描述缺少主键（形如 Ctrl+Shift+P）: {spec}"));
    }

    let mut modifiers = 0i32;
    for m in &parts[..parts.len() - 1] {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "shift" => modifiers |= MOD_SHIFT,
            "alt" => modifiers |= MOD_ALT,
            "win" | "meta" | "super" | "cmd" => modifiers |= MOD_META,
            other => {
                return Err(format!(
                    "不认识的修饰键 `{other}`（支持 Ctrl/Shift/Alt/Win）: {spec}"
                ))
            }
        }
    }

    let lower = key_part.to_ascii_lowercase();
    let (key, code, vk, text): (String, String, i32, Option<String>) = match lower.as_str() {
        // ── 字母：单按（无修饰符）才携带 text，让 keyDown 真正输入字符 ──
        s if s.len() == 1 && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) => {
            let upper = s.to_ascii_uppercase();
            (
                s.to_string(),
                format!("Key{upper}"),
                upper.as_bytes()[0] as i32,
                Some(s.to_string()),
            )
        }
        s if s.len() == 1 && s.chars().next().is_some_and(|c| c.is_ascii_digit()) => (
            s.to_string(),
            format!("Digit{s}"),
            s.as_bytes()[0] as i32,
            Some(s.to_string()),
        ),
        s if s.starts_with('f') && s.len() <= 3 => {
            // 用 strip_prefix 而非 `s[1..]`：项目有跨 crate 静态扫描禁止字面量字节切片
            // （中文/emoji 上会 panic）。此处前缀已确认为 ASCII 'f'，语义完全等价。
            let digits = s.strip_prefix('f').unwrap_or_default();
            let n: i32 = digits
                .parse()
                .map_err(|_| format!("无法解析功能键编号: {key_part}"))?;
            if !(1..=12).contains(&n) {
                return Err(format!("功能键超出 F1~F12 范围: {key_part}"));
            }
            (format!("F{n}"), format!("F{n}"), 111 + n, None)
        }
        "enter" | "return" => ("Enter".into(), "Enter".into(), 13, Some("\r".into())),
        "escape" | "esc" => ("Escape".into(), "Escape".into(), 27, None),
        "tab" => ("Tab".into(), "Tab".into(), 9, Some("\t".into())),
        "backspace" => ("Backspace".into(), "Backspace".into(), 8, None),
        "delete" | "del" => ("Delete".into(), "Delete".into(), 46, None),
        "space" | "spacebar" => (" ".into(), "Space".into(), 32, Some(" ".into())),
        "insert" | "ins" => ("Insert".into(), "Insert".into(), 45, None),
        "home" => ("Home".into(), "Home".into(), 36, None),
        "end" => ("End".into(), "End".into(), 35, None),
        "pageup" | "pgup" => ("PageUp".into(), "PageUp".into(), 33, None),
        "pagedown" | "pgdn" => ("PageDown".into(), "PageDown".into(), 34, None),
        "arrowup" | "up" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "arrowdown" | "down" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "arrowleft" | "left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "arrowright" | "right" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        other => {
            return Err(format!(
                "不支持的主键 `{other}`（支持 A-Z / 0-9 / F1-F12 / Enter / Escape / Tab / \
                 Backspace / Delete / Space / Insert / Home / End / PageUp / PageDown / 方向键）"
            ))
        }
    };

    // 有修饰符时**不能**带 text：CDP 会把 text 直接插入文档，
    // 那样 Ctrl+P 会在页面里插入一个 "p"，是典型的「看起来生效其实污染了输入框」。
    let text = if modifiers == 0 { text } else { None };

    Ok(KeyStroke {
        key: if modifiers != 0 {
            // 带修饰符时 CDP 期望 key 为大写字母（如 Ctrl+Shift+P 的 key 是 "P"）
            if key.len() == 1 {
                key.to_ascii_uppercase()
            } else {
                key
            }
        } else {
            key
        },
        code,
        windows_vk: vk,
        modifiers,
        text,
    })
}

/// 极简 CDP 会话：一次连接内串行发命令，**不订阅任何事件**。
///
/// 串行而非并发的原因：桌面注入天然是「打一下、等一下、再看画面」的串行语义，
/// 引入 pending map 只会增加「响应错配」这一类的排查成本。
pub struct CdpClient {
    ws: WsStream,
    next_id: u64,
    timeout: Duration,
}

impl CdpClient {
    /// 连接页面级 WebSocket 端点。
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _resp) = tokio::time::timeout(DEFAULT_CDP_TIMEOUT, connect_without_proxy(ws_url))
            .await
            .map_err(|_| format!("连接 CDP WebSocket 超时（{}s）: {ws_url}", DEFAULT_CDP_TIMEOUT.as_secs()))?
            .map_err(|e| format!("连接 CDP WebSocket 失败 ({ws_url}): {e}"))?;
        Ok(Self {
            ws,
            next_id: 0,
            timeout: DEFAULT_CDP_TIMEOUT,
        })
    }

    /// 走一遍「端口发现 → 连接」，是上层最常用的入口。
    pub async fn connect_port(port: u16) -> Result<Self, String> {
        let ws_url = discover_ws_url(port).await?;
        Self::connect(&ws_url).await
    }

    /// 发送一条命令并等待同 id 的响应。
    ///
    /// 读循环会**跳过所有无 id 的事件消息**（`Page.*` / `Runtime.*` 事件随时可能插进来，
    /// 不跳过就会把事件当成响应，得到「方法返回空 result 却无报错」的诡异结果）。
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let payload = json!({ "id": id, "method": method, "params": params });
        self.ws
            .send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|e| format!("发送 CDP 命令 {method} 失败: {e}"))?;

        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "等待 CDP 响应超时（{}ms）: {method}",
                    self.timeout.as_millis()
                ));
            }
            let next = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| {
                    format!(
                        "等待 CDP 响应超时（{}ms）: {method}",
                        self.timeout.as_millis()
                    )
                })?;
            let msg = match next {
                Some(Ok(m)) => m,
                Some(Err(e)) => return Err(format!("读取 CDP 消息失败（{method}）: {e}")),
                None => {
                    return Err(format!(
                        "CDP WebSocket 被对端关闭（{method}）——目标页面可能已关闭或崩溃"
                    ))
                }
            };
            let text = match msg {
                Message::Text(t) => t.as_str().to_string(),
                Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                Message::Close(_) => {
                    return Err(format!("CDP WebSocket 收到 Close 帧（{method}）"));
                }
                _ => continue, // Ping/Pong 等控制帧
            };
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                // 非 JSON 帧不应导致整条链路失败，跳过继续等（CDP 偶发会插入非 JSON 日志帧）
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_u64()) != Some(id) {
                continue; // 事件消息或其它命令的响应
            }
            if let Some(err) = v.get("error") {
                return Err(format!("CDP {method} 返回错误: {err}"));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// `Input.insertText` —— **纯文本注入的唯一正确姿势**。
    ///
    /// 为什么不用逐字符 `dispatchKeyEvent`：insertText 一次性把整串文本交给渲染进程，
    /// 不经过键盘布局/IME 状态机，对中文与特殊字符同样有效（P0-A 实测 `'abc'` → 输入框 `>abc`）。
    pub async fn insert_text(&mut self, text: &str) -> Result<(), String> {
        self.call("Input.insertText", json!({ "text": text }))
            .await
            .map(|_| ())
    }

    /// `Input.dispatchKeyEvent` 一次完整按键（按下 + 抬起）。
    ///
    /// type 的选择：
    /// - 带修饰符（快捷键）→ `rawKeyDown`：不注入 text，只触发快捷键语义；
    /// - 单按可打印键 → `keyDown` 且带 text：真正把字符打进输入框；
    /// - 功能键 → `rawKeyDown`。
    pub async fn dispatch_key(&mut self, ks: &KeyStroke) -> Result<(), String> {
        let base = json!({
            "key": ks.key,
            "code": ks.code,
            "windowsVirtualKeyCode": ks.windows_vk,
            "nativeVirtualKeyCode": ks.windows_vk,
            "modifiers": ks.modifiers,
        });
        let down_type = if ks.text.is_some() && ks.modifiers == 0 {
            "keyDown"
        } else {
            "rawKeyDown"
        };
        let mut down = base.clone();
        down["type"] = json!(down_type);
        if let Some(t) = &ks.text {
            down["text"] = json!(t);
            down["unmodifiedText"] = json!(t);
        }
        self.call("Input.dispatchKeyEvent", down).await?;

        let mut up = base;
        up["type"] = json!("keyUp");
        self.call("Input.dispatchKeyEvent", up).await?;
        Ok(())
    }
}

/// 便捷函数：一次性把文本插入当前焦点元素的输入框。
pub async fn insert_text_once(port: u16, text: &str) -> Result<(), String> {
    let mut c = CdpClient::connect_port(port).await?;
    c.insert_text(text).await
}

/// 便捷函数：一次性敲一个快捷键（如 `Ctrl+Shift+P`）。
pub async fn dispatch_key_combo_once(port: u16, combo: &str) -> Result<(), String> {
    let ks = parse_key_combo(combo)?;
    let mut c = CdpClient::connect_port(port).await?;
    c.dispatch_key(&ks).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 纯逻辑：/json/list 解析（P0 踩坑回归） ─────────────────────────

    #[test]
    fn test_pick_ws_url_tolerates_space_after_colon() {
        // P0 真实采样格式：`"key": "value"`（冒号后有空格）。
        // 历史缺陷用 IndexOf("\"key\":\"") 匹配不到而误报 FAIL，此用例锁死该回归。
        let body = r#"[
            {
               "description": "",
               "devtoolsFrontendUrl": "/devtools/inspector.html?ws=127.0.0.1:9222/devtools/page/ABC",
               "id": "ABC",
               "title": "Playground",
               "type": "page",
               "url": "http://localhost:3000/",
               "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/ABC"
            }
        ]"#;
        assert_eq!(
            pick_page_ws_url(body).unwrap(),
            "ws://127.0.0.1:9222/devtools/page/ABC"
        );
    }

    #[test]
    fn test_pick_ws_url_prefers_page_type() {
        // 第一个条目是 worker（无 ws url），第二个才是 page → 必须取 page
        let body = r#"[
            {"type": "service_worker"},
            {"type": "page", "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/P1"}
        ]"#;
        assert_eq!(
            pick_page_ws_url(body).unwrap(),
            "ws://127.0.0.1:1/devtools/page/P1"
        );
    }

    #[test]
    fn test_pick_ws_url_falls_back_to_any_target() {
        let body = r#"[{"type": "iframe", "webSocketDebuggerUrl": "ws://127.0.0.1:1/x"}]"#;
        assert_eq!(pick_page_ws_url(body).unwrap(), "ws://127.0.0.1:1/x");
    }

    #[test]
    fn test_pick_ws_url_empty_list_errors() {
        assert!(pick_page_ws_url("[]").is_err());
        assert!(pick_page_ws_url("not json").is_err());
        assert!(pick_page_ws_url("{}").is_err());
    }

    // ── 纯逻辑：快捷键解析 ────────────────────────────────────────────

    #[test]
    fn test_parse_ctrl_shift_p_matches_p0_verified_shape() {
        // P0-A 实测可用的组合：Ctrl+Shift+P → modifiers = Ctrl(2) | Shift(8) = 10
        let ks = parse_key_combo("Ctrl+Shift+P").unwrap();
        assert_eq!(ks.modifiers, 10);
        assert_eq!(ks.key, "P");
        assert_eq!(ks.code, "KeyP");
        assert_eq!(ks.windows_vk, 'P' as i32);
        assert!(ks.text.is_none(), "带修饰符的快捷键绝不能携带 text");
    }

    #[test]
    fn test_parse_single_letter_carries_text() {
        let ks = parse_key_combo("a").unwrap();
        assert_eq!(ks.key, "a");
        assert_eq!(ks.modifiers, 0);
        assert_eq!(ks.text.as_deref(), Some("a"));
    }

    #[test]
    fn test_parse_modifiers_are_cdp_bitmask_not_win32_order() {
        // CDP: Alt=1 Ctrl=2 Meta=4 Shift=8（与 Win32 的 SHIFT=4/CTRL=2 顺序相反）
        assert_eq!(parse_key_combo("Alt+X").unwrap().modifiers, 1);
        assert_eq!(parse_key_combo("Ctrl+X").unwrap().modifiers, 2);
        assert_eq!(parse_key_combo("Win+X").unwrap().modifiers, 4);
        assert_eq!(parse_key_combo("Shift+X").unwrap().modifiers, 8);
    }

    #[test]
    fn test_parse_function_and_special_keys() {
        assert_eq!(parse_key_combo("F5").unwrap().windows_vk, 116);
        assert_eq!(parse_key_combo("f12").unwrap().windows_vk, 123);
        assert_eq!(parse_key_combo("Enter").unwrap().windows_vk, 13);
        assert_eq!(parse_key_combo("esc").unwrap().key, "Escape");
        assert_eq!(parse_key_combo("PageDown").unwrap().windows_vk, 34);
    }

    #[test]
    fn test_parse_rejects_unknown_key_and_empty() {
        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("Ctrl+").is_err());
        assert!(parse_key_combo("Hyper+X").is_err(), "未知修饰键必须报错而非忽略");
        assert!(parse_key_combo("F13").is_err());
        assert!(parse_key_combo("Ctrl+Numpad5").is_err());
    }

    #[test]
    fn test_parse_lowercase_modifier_names() {
        assert_eq!(parse_key_combo("ctrl+shift+p").unwrap().modifiers, 10);
        assert_eq!(parse_key_combo("control+alt+x").unwrap().modifiers, 3);
    }
}
