//! DOM 域节点树采集器（P0：只读，与旧方案并行运行）
//!
//! # 为什么需要这一层
//!
//! 现有元素采集走 `EXTRACT_TREE_SCRIPT`（`dom_script.rs`，2690 行内联 JS），存在三个结构性缺陷：
//!
//! 1. **元素标识不稳定**：ref 由 `hash(tag:type:placeholder:text:href)` 生成，
//!    文本改一个字符、placeholder 一变，ref 全失效。
//! 2. **可交互判定靠 class 正则**：`/btn|card|item|row|.../i.test(cls)`，
//!    `.yh-row`（含 4 张机构卡片的行容器）因命中 `row` 被误判为可点元素
//!    → 点其中心 (720,423) 恰好落在第 3 张卡片上 → 「让选第一个，进了第三个」。
//! 3. **无法穿透 shadow DOM / iframe**：`querySelectorAll` 到边界即止。
//!
//! 本模块改用 **CDP `DOM` 域**做采集：节点带 `backendNodeId`（CDP 分配的稳定整数，
//! 与文本内容无关），可交互判定改用**结构事实**（标签/ARIA/事件属性 + 子节点结构），
//! 不再依赖 class 命名习惯。
//!
//! # P0 阶段的定位：**纯只读旁路**
//!
//! - 不修改任何现有 op 的实现，不参与任何动作决策；
//! - 仅在 `probe_page` 时额外跑一次，产出与旧方案的**对比数据**；
//! - 任何异常都被静默吞掉，绝不影响 probe_page 正常返回。
//!
//! 目的是用客观数据回答一个问题：**新方案是否真的比旧方案更准？**
//! 数据支持后再推进 P1（切换数据源）。

use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

use super::model::{ElementState, Rect};

/// 可交互类型判定结果
///
/// 记录「为什么认为它可交互」，便于对比分析时定位分歧原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveKind {
    /// 原生可交互标签：input / textarea / select / button / a[href]
    Native,
    /// ARIA role 指明可交互：button / link / option / menuitem / tab ...
    AriaRole,
    /// 绑定了 onclick 之类的事件属性
    EventAttr,
    /// 有 tabindex 且非 -1，可聚焦
    Focusable,
    /// 计算样式 `cursor: pointer`（UI 库的 div 类可点元素最可靠信号）
    CursorPointer,
    /// 可交互容器（内部含可交互子节点，但自身也是语义上的整体，如整张卡片）
    Container,
    /// 判定为纯布局容器（内部含 >= 2 个可交互子节点，点它等于随便点一个子节点）
    LayoutContainer,
    /// 不可交互
    None,
}

impl Default for InteractiveKind {
    fn default() -> Self {
        Self::None
    }
}

impl InteractiveKind {
    /// 是否应作为「可操作目标」下发给 Agent
    pub fn is_target(self) -> bool {
        matches!(
            self,
            Self::Native | Self::AriaRole | Self::EventAttr | Self::Focusable | Self::CursorPointer
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::AriaRole => "aria_role",
            Self::EventAttr => "event_attr",
            Self::Focusable => "focusable",
            Self::CursorPointer => "cursor_pointer",
            Self::Container => "container",
            Self::LayoutContainer => "layout_container",
            Self::None => "none",
        }
    }
}

/// DOM 域采集到的单个节点
///
/// 与 `model::ElementDescriptor` 的关系：本结构是**采集中间态**，
/// 保留了 CDP 侧的 `backend_node_id` 与树结构信息（parent_idx / 子节点计数），
/// 这些是判定「容器 vs 叶子」所必需的，而 `ElementDescriptor` 面向对外输出、不含这些。
/// P1 阶段会把本结构映射为 `ElementDescriptor`。
#[derive(Debug, Clone, Default, Serialize)]
pub struct DomNodeSnapshot {
    /// CDP 分配的稳定节点 ID（核心：与文本内容无关，DOM 重渲染后仍可通过
    /// `DOM.pushNodesByBackendIdsToFrontend` 或 `DOM.querySelector` 重新定位）
    pub backend_node_id: i64,
    /// 前端节点 ID（会话内有效，用于 getBoxModel / getComputedStyleForNode）
    pub node_id: i64,
    /// 标签名，小写
    pub tag: String,
    /// role 属性（ARIA）
    pub role: String,
    /// 归一化文本，截断
    pub text: String,
    /// 关键属性（只保留有诊断价值的）
    pub attrs: BTreeMap<String, String>,
    /// 视口矩形（可能为空，取决于是否取到 box model）
    pub rect: Rect,
    /// 状态位
    pub state: ElementState,
    /// 可交互类型
    pub interactive: InteractiveKind,
    /// 相对文档根的深度（#document 为 0）
    pub depth: u32,
    /// 在扁平化列表中的父节点索引
    pub parent_idx: Option<usize>,
    /// 直接子节点总数
    pub child_count: usize,
    /// 直接子节点中「可交互」的数量（判定容器用）
    pub interactive_child_count: usize,
    /// 是否位于当前可见的 dialog 容器内
    pub in_dialog: bool,
}

impl DomNodeSnapshot {
    /// 简短描述，用于日志对比（形如 `div.yh-row`）
    pub fn short_desc(&self) -> String {
        let cls = self
            .attrs
            .get("class")
            .and_then(|c| c.split_whitespace().next())
            .unwrap_or("");
        if cls.is_empty() {
            self.tag.clone()
        } else {
            format!("{}.{}", self.tag, cls)
        }
    }

    /// 位置描述（形如 `@110,293 1220x260`）
    pub fn rect_desc(&self) -> String {
        format!(
            "@{:.0},{:.0} {:.0}x{:.0}",
            self.rect.x, self.rect.y, self.rect.w, self.rect.h
        )
    }
}

/// 采集结果
#[derive(Debug, Clone, Default, Serialize)]
pub struct DomTreeSnapshot {
    pub url: String,
    /// 扁平化的节点列表（按文档顺序）
    pub nodes: Vec<DomNodeSnapshot>,
    /// 采集耗时（毫秒）
    pub elapsed_ms: u64,
    /// 采集过程中的非致命错误（用于诊断为何数据不全）
    pub warnings: Vec<String>,
}

impl DomTreeSnapshot {
    /// 判定为可交互目标的节点
    pub fn interactive_nodes(&self) -> Vec<&DomNodeSnapshot> {
        self.nodes
            .iter()
            .filter(|n| n.interactive.is_target())
            .collect()
    }

    /// 被判定为「布局容器」的节点（这些是旧方案最容易误判的）
    pub fn layout_containers(&self) -> Vec<&DomNodeSnapshot> {
        self.nodes
            .iter()
            .filter(|n| n.interactive == InteractiveKind::LayoutContainer)
            .collect()
    }
}

/// 从 CDP `DOM.getDocument` 返回的 Node 树中，扁平化提取节点
///
/// CDP 的 Node 结构：
/// ```json
/// {
///   "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
///   "children": [ { "nodeId": 2, "backendNodeId": 2, "nodeType": 1, "nodeName": "HTML", ... } ]
/// }
/// ```
pub fn flatten_document(root: &Value) -> Vec<RawNode> {
    let mut out = Vec::new();
    if let Some(node) = root.get("root") {
        walk(node, 0, None, &mut out);
    }
    out
}

/// 扁平化过程中的原始节点记录
#[derive(Debug, Clone, Default)]
pub struct RawNode {
    pub backend_node_id: i64,
    pub node_id: i64,
    pub node_type: i64,
    pub node_name: String,
    pub attributes: BTreeMap<String, String>,
    pub child_count: usize,
    pub depth: u32,
    pub parent_idx: Option<usize>,
    /// 在父节点 children 中的序号（1-based），用于构建与 JS 侧一致的结构路径
    pub sibling_index: usize,
}

fn walk(node: &Value, depth: u32, parent_idx: Option<usize>, out: &mut Vec<RawNode>) {
    walk_with_index(node, depth, parent_idx, 1, out)
}

fn walk_with_index(
    node: &Value,
    depth: u32,
    parent_idx: Option<usize>,
    sibling_index: usize,
    out: &mut Vec<RawNode>,
) {
    // 安全阀：防止异常 DOM 撑爆内存
    if out.len() >= 20000 {
        return;
    }

    let node_id = node.get("nodeId").and_then(|v| v.as_i64()).unwrap_or(0);
    let backend_node_id = node.get("backendNodeId").and_then(|v| v.as_i64()).unwrap_or(0);
    let node_type = node.get("nodeType").and_then(|v| v.as_i64()).unwrap_or(0);
    let node_name = node
        .get("nodeName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // CDP 的 attributes 是扁平数组：["class","a b","id","x"]
    let mut attributes = BTreeMap::new();
    if let Some(arr) = node.get("attributes").and_then(|v| v.as_array()) {
        let mut i = 0;
        while i + 1 < arr.len() {
            if let (Some(k), Some(v)) = (arr[i].as_str(), arr[i + 1].as_str()) {
                attributes.insert(k.to_string(), v.to_string());
            }
            i += 2;
        }
    }

    let children = node.get("children").and_then(|v| v.as_array());
    let child_count = children.map(|c| c.len()).unwrap_or(0);

    let idx = out.len();
    out.push(RawNode {
        backend_node_id,
        node_id,
        node_type,
        node_name: node_name.clone(),
        attributes,
        child_count,
        depth,
        parent_idx,
        sibling_index,
    });

    // 穿透 shadow DOM / contentDocument（getDocument 已带 pierce:true）
    //
    // ⚠️ 关键：sibling_index 必须与 JS 侧 `parent.children` 的口径完全一致。
    // `parent.children` 只包含**元素节点**（nodeType === 1），不含文本/注释。
    // 而 CDP 的 `children` 包含全部子节点（含 #text），若直接用 enumerate 下标，
    // 一旦遇到文本节点就会与 JS 侧错位 —— 这是 P0.1 首轮路径匹配失败的直接原因。
    let recurse = |kids: &Vec<Value>, out: &mut Vec<RawNode>| {
        let mut elem_seq = 0usize;
        for c in kids.iter() {
            let nt = c.get("nodeType").and_then(|v| v.as_i64()).unwrap_or(0);
            if nt == 1 {
                // 只有元素节点才递增序号，与 parent.children 对齐
                elem_seq += 1;
                walk_with_index(c, depth + 1, Some(idx), elem_seq, out);
            } else {
                // 非元素节点仍需遍历（其内部可能挂有元素，如 shadowRoot），但不占序号
                walk_with_index(c, depth + 1, Some(idx), 0, out);
            }
        }
    };
    if let Some(kids) = children {
        recurse(kids, out);
    }
    if let Some(kids) = node.get("shadowRoots").and_then(|v| v.as_array()) {
        recurse(kids, out);
    }
    if let Some(doc) = node.get("contentDocument") {
        if doc.is_object() {
            let kids = vec![doc.clone()];
            recurse(&kids, out);
        }
    }
}

/// 从扁平化列表中重建某个节点的结构路径
///
/// 格式与 JS 侧 `buildPointerPaths` 完全一致：`html>body:1>div:2>...`
/// 用于把「JS 侧算出的 cursor:pointer 元素」与「CDP 侧的 RawNode」对应起来。
///
/// 说明：不通过临时 DOM 属性传递信息，因此**全程只读，不污染页面**。
///
/// # 与 JS 侧的三个对齐点（任何一处不一致都会导致匹配失败）
/// 1. 只保留 `nodeType === 1` 的元素节点（跳过 #document / #text）
/// 2. 兄弟序号只统计元素节点（`parent.children` 不含文本节点）
/// 3. 最顶层元素（无 parentElement）的序号固定为 1
pub fn build_struct_path(raws: &[RawNode], mut idx: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut depth_guard = 0;
    while depth_guard < 24 {
        depth_guard += 1;
        let Some(n) = raws.get(idx) else { break };
        // 跳过文档/文本/注释节点，只保留元素节点，与 JS 侧 parentElement 链对齐
        if n.node_type == 1 {
            // 最顶层元素（html）父级不是元素 → 序号固定 1，与 JS 侧一致
            let seq = if n.parent_idx.is_none() { 1 } else { n.sibling_index };
            parts.push(format!("{}:{}", n.node_name.to_ascii_lowercase(), seq));
        }
        match n.parent_idx {
            Some(p) => idx = p,
            None => break,
        }
    }
    parts.reverse();
    parts.join(">")
}

/// 结构化可交互判定（**不使用 class 正则**）
///
/// 这是与旧方案最本质的区别。旧方案靠 `/btn|card|item|row/i.test(className)` 猜测，
/// 而 class 名只是命名习惯，不代表真实语义。
///
/// 判定顺序（短路）：
/// 1. 原生可交互标签
/// 2. ARIA role
/// 3. 事件属性（onclick 等）
/// 4. tabindex 可聚焦
/// 5. 计算样式 `cursor: pointer`（UI 库的 div 类可点元素的核心信号）
/// 6. 容器排除：内部含 >= 2 个可交互子节点 → 布局容器
///
/// 第 6 条是关键：`.yh-row` 内含 4 个 `.bs-angency-list`（每个都可交互），
/// 因此自动被判为布局容器，**无需知道它叫 row**。
///
/// 第 5 条是本次补上的缺口：机构卡片 `.bs-angency-list` 和登录按钮 `.login-tips`
/// 都是普通 div，没有 role/onclick/tabindex，**唯一凭据就是 cursor:pointer**。
/// 缺了它会导致整页只识别出 1 个可交互元素（实测 `dom_interactive=1`）。
pub fn classify_interactive(
    raw: &RawNode,
    interactive_child_count: usize,
    cursor_pointer: bool,
) -> InteractiveKind {
    // 只处理元素节点（nodeType 1）；文本/注释等直接跳过
    if raw.node_type != 1 {
        return InteractiveKind::None;
    }

    let tag = raw.node_name.to_ascii_lowercase();

    // ① 原生可交互标签
    match tag.as_str() {
        "input" | "textarea" | "select" | "button" => return InteractiveKind::Native,
        "a" if raw.attributes.contains_key("href") => return InteractiveKind::Native,
        _ => {}
    }

    // ② ARIA role
    if let Some(role) = raw.attributes.get("role") {
        let r = role.trim().to_ascii_lowercase();
        if matches!(
            r.as_str(),
            "button"
                | "link"
                | "menuitem"
                | "menuitemcheckbox"
                | "menuitemradio"
                | "option"
                | "tab"
                | "checkbox"
                | "radio"
                | "switch"
                | "treeitem"
                | "gridcell"
        ) {
            return InteractiveKind::AriaRole;
        }
    }

    // ③ 事件属性
    for k in raw.attributes.keys() {
        if k.starts_with("on") && k.len() > 2 {
            return InteractiveKind::EventAttr;
        }
    }

    // ④ tabindex 可聚焦（-1 表示只能被脚本聚焦，不算交互入口）
    if let Some(ti) = raw.attributes.get("tabindex") {
        if ti.trim() != "-1" {
            return InteractiveKind::Focusable;
        }
    }

    // ⑤ 计算样式 cursor:pointer
    //
    // 但要注意：容器通常也会被设置 cursor:pointer（整个卡片可点），
    // 若容器内部还有多个可交互子元素，仍需按容器处理 —— 否则会重现
    // 「点卡片中心落到某个子按钮」的不确定行为。
    //
    // 因此顺序是：先判「是否容器」，是容器就不再当独立目标；
    // 只有当它不是容器时，cursor:pointer 才算作它本身可交互的凭据。
    let is_layout_container = interactive_child_count >= 2;
    if is_layout_container {
        // 容器优先级高于 cursor：内部有多个交互点，点中心不可控
        return InteractiveKind::LayoutContainer;
    }

    if cursor_pointer {
        return InteractiveKind::CursorPointer;
    }

    if interactive_child_count == 1 {
        // 内部仅 1 个交互点：可能是「一个标题 + 一个按钮」的复合卡片，
        // 记为 Container 但不作为独立目标下发（避免与内部按钮重复）
        return InteractiveKind::Container;
    }

    InteractiveKind::None
}

/// 一次性采集「所有 `cursor:pointer` 元素的结构路径」（P0 只读）
///
/// # 为什么用「路径」而不是逐个查样式
///
/// 直接在 CDP 侧对每个节点调 `CSS.getComputedStyleForNode`：
/// - 4000 个节点 = 4000 次往返，实测会把 probe_page 拖到数秒级
///
/// 而一次 `Runtime.evaluate` 遍历全页算 `getComputedStyle` 只需几十毫秒。
///
/// # 为什么用「路径」而不是「临时 DOM 属性」
///
/// 给元素打 `data-xxx` 标记虽然更简单，但：
/// - **会污染页面 DOM**，可能与业务代码的属性选择器冲突
/// - 违背感知层「只读」的定位
///
/// 路径方案全程只读，零副作用。
///
/// # 路径格式
///
/// `html:1>body:1>div:2>span:1` —— `tagName:nthOfParent`
/// 与 Rust 侧 `build_struct_path` 完全一致。
pub const CURSOR_POINTER_PATHS_SCRIPT: &str = r#"(() => {
    const out = [];
    const MAX = 3000;
    try {
        const all = document.querySelectorAll('*');
        for (const el of all) {
            if (out.length >= MAX) break;
            try {
                const st = window.getComputedStyle(el);
                if (!st || st.cursor !== 'pointer') continue;
                // 组装与 Rust 侧一致的结构路径
                const parts = [];
                let node = el;
                let depth = 0;
                while (node && node.nodeType === 1 && depth < 24) {
                    const parent = node.parentElement;
                    if (!parent) {
                        parts.unshift(node.tagName.toLowerCase() + ':1');
                        break;
                    }
                    let idx = 0;
                    for (let i = 0; i < parent.children.length; i++) {
                        if (parent.children[i] === node) { idx = i + 1; break; }
                    }
                    parts.unshift(node.tagName.toLowerCase() + ':' + idx);
                    node = parent;
                    depth++;
                }
                out.push(parts.join('>'));
            } catch (_) {}
        }
    } catch (_) {}
    return out;
})()"#;

/// 通过 CDP DOM 域采集节点树（P0 只读旁路）
///
/// # 做三件事
/// 1. `DOM.getDocument(depth:-1, pierce:true)` 取完整树（穿透 shadow / iframe）
/// 2. 扁平化，统计每个节点的「直接子节点中可交互数量」
/// 3. 对候选节点取 box model 得到 rect
///
/// # 安全约束
/// - 只调用只读方法，绝不调用任何 setter
/// - 任何错误都降级为 `warnings`，**绝不向上传播**（P0 必须零影响现有流程）
/// - 节点数上限 20000，box model 查询上限 300（避免长任务卡顿）
pub async fn collect_via_cdp(
    cdp: &super::super::transport::cdp::CdpClient,
    session_id: &str,
) -> DomTreeSnapshot {
    let started = std::time::Instant::now();
    let mut snapshot = DomTreeSnapshot::default();
    let sid = Some(session_id);

    // ---- 1. 确保 DOM 域启用 ----
    if let Err(e) = cdp
        .send("DOM.enable", None, sid, std::time::Duration::from_secs(5))
        .await
    {
        snapshot
            .warnings
            .push(format!("DOM.enable 失败: {e}"));
        snapshot.elapsed_ms = started.elapsed().as_millis() as u64;
        return snapshot;
    }

    // ---- 2. 取完整文档树 ----
    let doc_res = cdp
        .send(
            "DOM.getDocument",
            Some(serde_json::json!({ "depth": -1, "pierce": true })),
            sid,
            std::time::Duration::from_secs(15),
        )
        .await;

    let doc = match doc_res {
        Ok(v) => v,
        Err(e) => {
            snapshot
                .warnings
                .push(format!("DOM.getDocument 失败: {e}"));
            snapshot.elapsed_ms = started.elapsed().as_millis() as u64;
            return snapshot;
        }
    };

    // 记录当前 URL（DOM 域不返回 URL，用 Runtime 侧已有的状态替代）
    snapshot.url = doc
        .get("root")
        .and_then(|r| r.get("baseURL"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let raws = flatten_document(&doc);
    if raws.is_empty() {
        snapshot.warnings.push("扁平化后节点数为 0".to_string());
        snapshot.elapsed_ms = started.elapsed().as_millis() as u64;
        return snapshot;
    }

    // ---- 3. 一次性采集 cursor:pointer 元素的结构路径 ----
    //
    // 用一次 Runtime.evaluate 替代「每节点一次 CSS.getComputedStyleForNode」，
    // 避免 4000 次 CDP 往返把 probe_page 拖慢到秒级。
    let mut cursor_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    match cdp
        .send(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": CURSOR_POINTER_PATHS_SCRIPT,
                "returnByValue": true
            })),
            sid,
            std::time::Duration::from_secs(10),
        )
        .await
    {
        Ok(res) => {
            // 若脚本抛异常，CDP 会在 result.exceptionDetails 里给出，必须显式检查，
            // 否则会被当成「页面没有 cursor:pointer 元素」而静默误判。
            if let Some(exc) = res.get("exceptionDetails") {
                snapshot.warnings.push(format!(
                    "cursor 脚本抛异常: {}",
                    exc.get("text").and_then(|v| v.as_str()).unwrap_or("unknown")
                ));
            } else if let Some(arr) = res
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_array())
            {
                for p in arr {
                    if let Some(s) = p.as_str() {
                        cursor_paths.insert(s.to_string());
                    }
                }
            }
        }
        Err(e) => {
            snapshot
                .warnings
                .push(format!("cursor 采集调用失败: {e}"));
        }
    }
    // 记录采集数量，供双重跑日志判断「是脚本没跑通」还是「路径没对上」
    snapshot
        .warnings
        .push(format!("cursor_paths_collected={}", cursor_paths.len()));
    if cursor_paths.is_empty() {
        snapshot
            .warnings
            .push("未采集到 cursor:pointer 元素（脚本可能失败或页面无此样式）".to_string());
    }

    // ---- 4. 统计「直接子节点中可交互数量」 ----
    //
    // 这里存在一个依赖环，需要特别注意：
    // - 容器判定依赖「子节点是否可交互」
    // - 而子节点（如机构卡片 div）的可交互性又依赖 cursor:pointer
    //
    // 解法：统计 child 计数时，把「cursor:pointer」也算作「可交互」。
    // 这样 `.yh-row` 内部的 4 个 `.bs-angency-list`（都是 cursor:pointer）
    // 能被正确计数为 4，从而让 `.yh-row` 被判为 LayoutContainer。
    //
    // 注意不能直接把 cursor 判定的结果当最终结论 —— 容器自身通常也是
    // cursor:pointer，所以最终判定前必须再过一遍「容器优先」规则（见步骤 5）。
    //
    // 路径只计算一次（每个节点都要用两次，重复计算在大页面上开销可观）。
    let cursor_hit: Vec<bool> = raws
        .iter()
        .enumerate()
        .map(|(i, _)| cursor_paths.contains(&build_struct_path(&raws, i)))
        .collect();
    let matched = cursor_hit.iter().filter(|b| **b).count();
    snapshot.warnings.push(format!(
        "cursor_paths_matched={} (采集 {} 条，节点总数 {})",
        matched,
        cursor_paths.len(),
        raws.len()
    ));

    let first_pass: Vec<InteractiveKind> = raws
        .iter()
        .enumerate()
        .map(|(i, r)| classify_interactive(r, 0, cursor_hit[i]))
        .collect();

    // 统计每个节点的「直接子节点中可交互数量」
    let mut child_interactive = vec![0usize; raws.len()];
    for (i, r) in raws.iter().enumerate() {
        if let Some(pidx) = r.parent_idx {
            if pidx < first_pass.len() && first_pass[i].is_target() {
                child_interactive[pidx] += 1;
            }
        }
    }

    // ---- 5. 二次判定（带子节点信息），构造快照 ----
    for (i, r) in raws.iter().enumerate() {
        let cp = cursor_hit[i];
        // 用完整的子节点统计重算一遍：第一遍不知道 child 数，
        // 可能把「内部有 4 个可交互子节点的容器」误判为 CursorPointer。
        let kind = classify_interactive(r, child_interactive[i], cp);

        snapshot.nodes.push(DomNodeSnapshot {
            backend_node_id: r.backend_node_id,
            node_id: r.node_id,
            tag: r.node_name.to_ascii_lowercase(),
            role: r
                .attributes
                .get("role")
                .cloned()
                .unwrap_or_default(),
            text: String::new(), // 文本需额外请求，P0 暂不采集
            attrs: r.attributes.clone(),
            rect: Rect::default(),
            state: ElementState::NONE,
            interactive: kind,
            depth: r.depth,
            parent_idx: r.parent_idx,
            child_count: r.child_count,
            interactive_child_count: child_interactive[i],
            in_dialog: false,
        });
    }

    // ---- 6. 为「可交互目标」和「布局容器」取 box model（限量） ----
    //
    // 只为这两类取坐标：既控制开销，又正好覆盖对比所需的范围。
    const BOX_LIMIT: usize = 300;
    let mut queried = 0usize;
    for n in snapshot.nodes.iter_mut() {
        if queried >= BOX_LIMIT {
            break;
        }
        let need = n.interactive.is_target()
            || n.interactive == InteractiveKind::LayoutContainer;
        if !need || n.node_id == 0 {
            continue;
        }
        queried += 1;
        match cdp
            .send(
                "DOM.getBoxModel",
                Some(serde_json::json!({ "nodeId": n.node_id })),
                sid,
                std::time::Duration::from_secs(3),
            )
            .await
        {
            Ok(v) => {
                if let Some(r) = box_model_to_rect(&v) {
                    n.rect = r;
                    if !r.has_area() {
                        n.state.insert(ElementState::INVISIBLE);
                    }
                }
            }
            Err(_) => {
                // 元素不可见时 getBoxModel 会报错，这本身是有用信息
                n.state.insert(ElementState::INVISIBLE);
            }
        }
    }

    snapshot.elapsed_ms = started.elapsed().as_millis() as u64;
    snapshot
}

/// 从 `DOM.getBoxModel` 结果中解析视口矩形
///
/// CDP 返回的 `content` 是 8 个数字：`[x1,y1, x2,y2, x3,y3, x4,y4]`（四角坐标）。
fn box_model_to_rect(v: &Value) -> Option<Rect> {
    let content = v
        .get("model")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())?;
    if content.len() < 8 {
        return None;
    }
    let nums: Vec<f64> = content
        .iter()
        .take(8)
        .map(|x| x.as_f64().unwrap_or(0.0))
        .collect();
    // 四角坐标取极值得到包围盒
    let xs: Vec<f64> = vec![nums[0], nums[2], nums[4], nums[6]];
    let ys: Vec<f64> = vec![nums[1], nums[3], nums[5], nums[7]];
    let min_x = xs.iter().cloned().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().cloned().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    Some(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_raw(tag: &str, node_type: i64, attrs: &[(&str, &str)]) -> RawNode {
        let mut attributes = BTreeMap::new();
        for (k, v) in attrs {
            attributes.insert(k.to_string(), v.to_string());
        }
        RawNode {
            backend_node_id: 1,
            node_id: 1,
            node_type,
            node_name: tag.to_string(),
            attributes,
            child_count: 0,
            depth: 0,
            parent_idx: None,
            sibling_index: 1,
        }
    }

    #[test]
    fn native_tags_are_interactive() {
        for t in ["INPUT", "TEXTAREA", "SELECT", "BUTTON"] {
            let n = mk_raw(t, 1, &[]);
            assert_eq!(classify_interactive(&n, 0, false), InteractiveKind::Native);
        }
    }

    #[test]
    fn anchor_without_href_is_not_native() {
        let n = mk_raw("A", 1, &[]);
        assert_eq!(classify_interactive(&n, 0, false), InteractiveKind::None);
        let n2 = mk_raw("A", 1, &[("href", "#/index")]);
        assert_eq!(classify_interactive(&n2, 0, false), InteractiveKind::Native);
    }

    #[test]
    fn aria_role_is_recognized() {
        let n = mk_raw("DIV", 1, &[("role", "button")]);
        assert_eq!(
            classify_interactive(&n, 0, false),
            InteractiveKind::AriaRole
        );
        // 大小写不敏感
        let n2 = mk_raw("DIV", 1, &[("role", "OPTION")]);
        assert_eq!(
            classify_interactive(&n2, 0, false),
            InteractiveKind::AriaRole
        );
    }

    #[test]
    fn onclick_attr_is_recognized() {
        let n = mk_raw("DIV", 1, &[("onclick", "foo()")]);
        assert_eq!(
            classify_interactive(&n, 0, false),
            InteractiveKind::EventAttr
        );
    }

    #[test]
    fn tabindex_negative_is_ignored() {
        let n = mk_raw("DIV", 1, &[("tabindex", "-1")]);
        assert_eq!(classify_interactive(&n, 0, false), InteractiveKind::None);
        let n2 = mk_raw("DIV", 1, &[("tabindex", "0")]);
        assert_eq!(
            classify_interactive(&n2, 0, false),
            InteractiveKind::Focusable
        );
    }

    /// cursor:pointer 是 UI 库 div 类可点元素的核心信号。
    /// 缺了它，机构页的 `.bs-angency-list` / `.login-tips` 全部识别不到（实测 dom_interactive=1）。
    #[test]
    fn cursor_pointer_makes_div_interactive() {
        let card = mk_raw("DIV", 1, &[("class", "bs-angency-list")]);
        assert_eq!(
            classify_interactive(&card, 0, true),
            InteractiveKind::CursorPointer
        );
        // 无 cursor 且无其它凭据 → 不可交互
        assert_eq!(classify_interactive(&card, 0, false), InteractiveKind::None);
    }

    /// 核心回归：`.yh-row` 这类行容器必须被判为 LayoutContainer，
    /// 而单张机构卡片（内部只有 1 个登录按钮）不应被判为 LayoutContainer。
    #[test]
    fn layout_container_detected_by_structure_not_class() {
        // 行容器：class 名叫 yh-row，内部 4 个可交互子节点
        let row = mk_raw("DIV", 1, &[("class", "yh-row")]);
        assert_eq!(
            classify_interactive(&row, 4, false),
            InteractiveKind::LayoutContainer
        );

        // 单张卡片：内部 1 个可交互子节点（登录按钮）
        let card = mk_raw("DIV", 1, &[("class", "bs-angency-list")]);
        assert_eq!(
            classify_interactive(&card, 1, true),
            InteractiveKind::CursorPointer
        );

        // 关键：即使 class 不含 row/card 等关键字，内部结构一样会被正确判定
        let unnamed = mk_raw("DIV", 1, &[("class", "xyz123")]);
        assert_eq!(
            classify_interactive(&unnamed, 4, false),
            InteractiveKind::LayoutContainer
        );
    }

    /// 容器优先级必须高于 cursor：容器自身通常也是 cursor:pointer，
    /// 若让它按 CursorPointer 处理，就会重现「点卡片中心落到某个子按钮」的问题。
    #[test]
    fn container_beats_cursor_pointer() {
        let row = mk_raw("DIV", 1, &[("class", "yh-row")]);
        // 即使 cursor:pointer 成立，内部有 4 个交互子节点 → 仍是容器
        assert_eq!(
            classify_interactive(&row, 4, true),
            InteractiveKind::LayoutContainer
        );
    }

    #[test]
    fn text_node_is_not_interactive() {
        let n = mk_raw("#text", 3, &[]);
        assert_eq!(classify_interactive(&n, 0, false), InteractiveKind::None);
    }

    /// 结构路径拼接：验证与 JS 侧口径一致（tagName:nthOfParent）
    #[test]
    fn struct_path_matches_js_format() {
        let mut html = mk_raw("HTML", 1, &[]);
        html.parent_idx = None;
        html.sibling_index = 1;
        let mut body = mk_raw("BODY", 1, &[]);
        body.parent_idx = Some(0);
        body.sibling_index = 1;
        let mut div = mk_raw("DIV", 1, &[]);
        div.parent_idx = Some(1);
        div.sibling_index = 2;

        let raws = vec![html, body, div];
        assert_eq!(build_struct_path(&raws, 2), "html:1>body:1>div:2");
    }

    /// 回归测试：CDP 的 children 含文本节点，而 JS 的 parent.children 不含。
    /// 若用 enumerate 下标当 sibling_index，遇到文本节点就会错位 ——
    /// 这是 P0.1 首轮路径匹配失败的直接原因（机构页 dom_interactive 恒为 1）。
    #[test]
    fn text_nodes_do_not_shift_sibling_index() {
        // 模拟 CDP 结构：div 下有 [text, span, text, button]
        // JS 侧 parent.children 只看到 [span(1), button(2)]
        let doc_json = serde_json::json!({
            "root": {
                "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                "children": [{
                    "nodeId": 2, "backendNodeId": 2, "nodeType": 1, "nodeName": "HTML",
                    "children": [{
                        "nodeId": 3, "backendNodeId": 3, "nodeType": 1, "nodeName": "BODY",
                        "children": [{
                            "nodeId": 4, "backendNodeId": 4, "nodeType": 1, "nodeName": "DIV",
                            "children": [
                                { "nodeId": 5, "backendNodeId": 5, "nodeType": 3, "nodeName": "#text" },
                                { "nodeId": 6, "backendNodeId": 6, "nodeType": 1, "nodeName": "SPAN" },
                                { "nodeId": 7, "backendNodeId": 7, "nodeType": 3, "nodeName": "#text" },
                                { "nodeId": 8, "backendNodeId": 8, "nodeType": 1, "nodeName": "BUTTON" }
                            ]
                        }]
                    }]
                }]
            }
        });

        let raws = flatten_document(&doc_json);
        // 找到 SPAN 与 BUTTON
        let span_idx = raws.iter().position(|r| r.node_name == "SPAN").expect("span");
        let btn_idx = raws.iter().position(|r| r.node_name == "BUTTON").expect("button");

        // JS 侧会给出 span:1 和 button:2（只数元素节点）
        assert_eq!(
            build_struct_path(&raws, span_idx),
            "html:1>body:1>div:1>span:1"
        );
        assert_eq!(
            build_struct_path(&raws, btn_idx),
            "html:1>body:1>div:1>button:2"
        );
    }
}
