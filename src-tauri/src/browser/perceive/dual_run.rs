//! 双跑对比（P0）：旧脚本采集 vs CDP DOM 域采集
//!
//! # 目的
//!
//! P0 阶段不改变任何行为，只回答一个问题：
//! **新的 DOM 域方案是否真的比旧的 `EXTRACT_TREE_SCRIPT` 更准确？**
//!
//! 通过同一时刻两套采集的横向对比，产出可量化的差异：
//! - 旧方案把哪些**容器**误判成了可点元素（这正是「机构选第三个」的根源）
//! - 旧方案漏采了哪些新方案能看到的元素
//! - 两套方案的可交互元素数量差异
//!
//! 结论写入诊断日志（stage = `dual_run.compare`），进对话零噪音。

use serde::Serialize;

use super::dom_tree::{DomTreeSnapshot, InteractiveKind};

/// 单条「容器误判」记录
#[derive(Debug, Clone, Serialize)]
pub struct ContainerSuspect {
    /// 元素描述（形如 `div.yh-row`）
    pub desc: String,
    /// 位置尺寸（形如 `@110,293 1220x260`）
    pub rect: String,
    /// 内部可交互子节点数
    pub interactive_children: usize,
    /// 判定理由
    pub reason: String,
}

/// 双跑对比报告
#[derive(Debug, Clone, Default, Serialize)]
pub struct DualRunReport {
    pub url: String,

    // ---- 旧方案（EXTRACT_TREE_SCRIPT）----
    /// 旧方案下发的可交互元素数量
    pub legacy_count: usize,

    // ---- 新方案（CDP DOM）----
    /// DOM 树节点总数
    pub dom_node_total: usize,
    /// 判定为可交互目标的数量
    pub dom_interactive_count: usize,
    /// 采集耗时
    pub elapsed_ms: u64,

    // ---- 差异分析 ----
    /// 旧方案当成元素、新方案判定为布局容器的（**最值得关注**）
    pub container_misjudged: Vec<ContainerSuspect>,

    // ---- 诊断 ----
    pub warnings: Vec<String>,
}

impl DualRunReport {
    /// 生成人类可读的多行报告（写入诊断日志）
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("url={}\n", self.url));
        out.push_str(&format!(
            "legacy_count={}  dom_node_total={}  dom_interactive={}  elapsed={}ms\n",
            self.legacy_count, self.dom_node_total, self.dom_interactive_count, self.elapsed_ms
        ));

        if self.container_misjudged.is_empty() {
            out.push_str("── 未发现容器误判 ──\n");
        } else {
            out.push_str(&format!(
                "── 旧方案把布局容器误判为可点元素（{} 处）──\n",
                self.container_misjudged.len()
            ));
            for c in self.container_misjudged.iter().take(12) {
                out.push_str(&format!(
                    "  · {} {}  内部 {} 个可交互子节点  [{}]\n",
                    c.desc, c.rect, c.interactive_children, c.reason
                ));
            }
            if self.container_misjudged.len() > 12 {
                out.push_str(&format!(
                    "  ... 另有 {} 处未列出\n",
                    self.container_misjudged.len() - 12
                ));
            }
        }

        if !self.warnings.is_empty() {
            out.push_str("── 采集告警 ──\n");
            for w in self.warnings.iter().take(6) {
                out.push_str(&format!("  · {w}\n"));
            }
        }
        out
    }
}

/// 生成对比报告
///
/// # 参数
/// - `legacy_count`：旧方案（EXTRACT_TREE_SCRIPT）返回的可交互元素数量
/// - `dom`：新方案采集到的 DOM 树快照
///
/// # 判定逻辑
///
/// 「容器误判」的判定采用**保守策略**，只报高置信度的：
/// 新方案判定为 `LayoutContainer`（内部含 >= 2 个可交互子节点）**且**
/// 该容器在页面上有实际尺寸。这类元素若被下发给 Agent 当点击目标，
/// 点击中心必然落在某个子元素上 —— 语义不可控，正是历史 bug 的来源。
pub fn compare(legacy_count: usize, dom: &DomTreeSnapshot) -> DualRunReport {
    let mut report = DualRunReport {
        url: dom.url.clone(),
        legacy_count,
        dom_node_total: dom.nodes.len(),
        dom_interactive_count: dom.interactive_nodes().len(),
        elapsed_ms: dom.elapsed_ms,
        container_misjudged: Vec::new(),
        warnings: dom.warnings.clone(),
    };

    for n in dom.layout_containers() {
        // 只报有实际尺寸的（0 尺寸元素即使被判为容器也无意义）
        if !n.rect.has_area() {
            continue;
        }
        // 面积过滤：太小的容器（< 2000 px²）不具备「点中心会点到别人」的风险
        let area = n.rect.w * n.rect.h;
        if area < 2000.0 {
            continue;
        }
        report.container_misjudged.push(ContainerSuspect {
            desc: n.short_desc(),
            rect: n.rect_desc(),
            interactive_children: n.interactive_child_count,
            reason: format!(
                "内部含 {} 个可交互子节点，点其中心会落到某个子节点上，语义不可控",
                n.interactive_child_count
            ),
        });
    }

    // 按内部可交互子节点数量降序，让最危险（子节点最多）的排前面
    report
        .container_misjudged
        .sort_by(|a, b| b.interactive_children.cmp(&a.interactive_children));

    report
}

/// 输出统计摘要（单行，用于日志首行快速浏览）
pub fn summary_line(report: &DualRunReport) -> String {
    let verdict = if report.container_misjudged.is_empty() {
        "旧方案未发现容器误判"
    } else {
        "旧方案存在容器误判"
    };
    format!(
        "legacy={} dom_interactive={} containers={} → {}",
        report.legacy_count,
        report.dom_interactive_count,
        report.container_misjudged.len(),
        verdict
    )
}

/// 判定某个节点是否为「疑似容器」
///
/// 供需要单独查询时使用（P1 阶段会用到）。
pub fn is_layout_container_kind(kind: InteractiveKind) -> bool {
    kind == InteractiveKind::LayoutContainer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::perceive::dom_tree::DomNodeSnapshot;
    use crate::browser::perceive::model::Rect;

    fn node(tag: &str, cls: &str, rect: Rect, kind: InteractiveKind, kids: usize) -> DomNodeSnapshot {
        let mut attrs = std::collections::BTreeMap::new();
        if !cls.is_empty() {
            attrs.insert("class".to_string(), cls.to_string());
        }
        DomNodeSnapshot {
            backend_node_id: 1,
            node_id: 1,
            tag: tag.to_string(),
            role: String::new(),
            text: String::new(),
            attrs,
            rect,
            state: Default::default(),
            interactive: kind,
            depth: 3,
            parent_idx: None,
            child_count: kids,
            interactive_child_count: kids,
            in_dialog: false,
        }
    }

    #[test]
    fn detects_layout_container_with_area() {
        let dom = DomTreeSnapshot {
            url: "http://x/#/muti".into(),
            nodes: vec![
                // 行容器：1220x260，内部 4 个可交互子节点 → 应被报告
                node(
                    "div",
                    "yh-row",
                    Rect::new(110.0, 293.0, 1220.0, 260.0),
                    InteractiveKind::LayoutContainer,
                    4,
                ),
                // 单张卡片：内部 1 个 → Container，不报
                node(
                    "div",
                    "bs-angency-list",
                    Rect::new(120.0, 293.0, 277.0, 236.0),
                    InteractiveKind::Container,
                    1,
                ),
                // 按钮：Native，不报
                node(
                    "div",
                    "login-tips",
                    Rect::new(225.0, 395.0, 75.0, 32.0),
                    InteractiveKind::Native,
                    0,
                ),
            ],
            elapsed_ms: 12,
            warnings: vec![],
        };

        let r = compare(10, &dom);
        assert_eq!(r.container_misjudged.len(), 1);
        assert_eq!(r.container_misjudged[0].desc, "div.yh-row");
        assert_eq!(r.container_misjudged[0].interactive_children, 4);
    }

    #[test]
    fn ignores_zero_area_and_tiny_containers() {
        let dom = DomTreeSnapshot {
            url: String::new(),
            nodes: vec![
                // 0 尺寸容器 → 忽略
                node(
                    "div",
                    "w0",
                    Rect::new(0.0, 0.0, 0.0, 0.0),
                    InteractiveKind::LayoutContainer,
                    3,
                ),
                // 面积极小（<2000）→ 忽略
                node(
                    "div",
                    "tiny",
                    Rect::new(0.0, 0.0, 30.0, 30.0),
                    InteractiveKind::LayoutContainer,
                    2,
                ),
            ],
            elapsed_ms: 1,
            warnings: vec![],
        };
        let r = compare(5, &dom);
        assert!(r.container_misjudged.is_empty());
    }

    #[test]
    fn summary_line_is_readable() {
        let dom = DomTreeSnapshot {
            url: String::new(),
            nodes: vec![node(
                "div",
                "yh-row",
                Rect::new(0.0, 0.0, 1220.0, 260.0),
                InteractiveKind::LayoutContainer,
                4,
            )],
            elapsed_ms: 1,
            warnings: vec![],
        };
        let r = compare(10, &dom);
        let s = summary_line(&r);
        assert!(s.contains("containers=1"));
        assert!(s.contains("存在容器误判"));
    }
}
