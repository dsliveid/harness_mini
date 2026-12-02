//! 页面焦点语义的**唯一决策者**（2026-12-02 结构性重构）
//!
//! # 为什么需要这个模块
//!
//! 重构前，「点哪儿算聚焦了输入框」这件事散落在三个地方，各有各的启发式，规则互相冲突：
//!
//! | 位置 | 旧规则 | 缺陷 |
//! | :--- | :--- | :--- |
//! | `user_click` ① | 直接命中 INPUT/TEXTAREA → focus | 多余（浏览器原生已处理） |
//! | `user_click` ② | `el.querySelector('input…')` 无限深度搜索 | **点 body / #app 等任何容器都会命中其后代第一个输入框并强制聚焦** |
//! | `user_click` ③ | `el.closest('.el-input, …')` → 找内部 input | 未校验「浏览器为何没聚焦」 |
//! | `user_type_text` | `querySelectorAll('input')` 猜首个可见 | 静默把文字送进错误输入框 |
//!
//! 典型故障：用户点击页面空白 → ② 猜中第一个输入框 → `query_focused_element` 如实报告
//! `editable=true` → 前端以为用户点了输入框 → 自动聚焦面板输入框 + 显示徽章。
//! 前端逻辑完全正确，它在忠实执行一个被污染的「事实」。
//!
//! # 三条原则
//!
//! 1. **点击不猜，让浏览器决定**：真实点击输入框，浏览器本就会聚焦（HTML 规范行为）。
//!    仅在「点击确实无法让浏览器聚焦」这一**客观条件**（`pointer-events: none`）下才精确修正。
//! 2. **报告诚实，携带来源**：查询结果必须带 `source` 字段（native / fallback / none），
//!    让上层能区分「浏览器原生聚焦」与「脚本兜底聚焦」，信息不在传递中丢失。
//! 3. **输入不猜，无焦点明确失败**：不再"猜第一个可见输入框"，避免静默误填。
//!
//! # 单一事实源
//!
//! 可输入判定规则只在 [`EDITABLE_JUDGE_JS`] 写一次，由以下三处共用，杜绝规则漂移：
//! - [`FocusScripts::build_precise_fallback_script`]（精确兜底）
//! - [`FocusScripts::build_query_script`]（焦点查询）
//! - `session.rs::user_type_text`（输入前校验）

/// 可接受文本输入的 input type 黑名单（这些 type 不接受自由文本）
const NON_TEXT_INPUT_TYPES: &str = "['checkbox','radio','submit','button','reset','file','image','hidden','range','color']";

/// 可输入判定的 JS 片段（**全项目唯一实现**，勿在别处重复书写）
///
/// 约定：在脚本中以 `const __isEditable = (el) => {...}` 形式注入，
/// 返回 boolean。调用前需保证 `el` 非 null。
pub fn editable_judge_js() -> String {
    format!(
        r#"const __isEditable = (el) => {{
    if (!el) return false;
    if (el.disabled === true) return false;
    const ro = el.readOnly === true || el.getAttribute('readonly') !== null;
    if (ro) return false;
    const tag = (el.tagName || '').toUpperCase();
    if (tag === 'TEXTAREA') return true;
    if (tag === 'INPUT') {{
        const t = (el.getAttribute('type') || '').toLowerCase();
        return {NON_TEXT_INPUT_TYPES}.indexOf(t) < 0;
    }}
    if (el.isContentEditable === true) return true;
    return false;
}};"#
    )
}

/// 焦点来源标记：区分「浏览器原生聚焦」与「脚本精确兜底」
pub mod source {
    /// 浏览器原生聚焦（点击真实输入框，HTML 规范行为）—— 最可信
    pub const NATIVE: &str = "native";
    /// 精确兜底聚焦（点击落在 pointer-events:none 的包装层上，浏览器无法聚焦时的修正）
    pub const FALLBACK: &str = "fallback";
    /// 无可用输入焦点
    pub const NONE: &str = "none";
}

/// 焦点相关脚本的构造器
pub struct FocusScripts;

impl FocusScripts {
    /// 构造**精确兜底**脚本：仅在点击确实无法让浏览器聚焦时才修正焦点。
    ///
    /// 判据是客观条件，而非猜测：
    /// - 命中的元素/computed style 为 `pointer-events: none`（浏览器收不到点击，无法聚焦）
    /// - 且该元素位于已知 UI 库 input 包装层内
    ///
    /// 返回 `{ applied: bool }`：`applied=true` 表示执行了兜底聚焦。
    ///
    /// **严禁**改回「在任意容器里搜索后代输入框」——那会导致点击空白处
    /// 误聚焦到页面第一个输入框（2026-12-02 修复的 bug）。
    pub fn build_precise_fallback_script(x: f64, y: f64) -> String {
        format!(
            r#"(() => {{
    try {{
        {judge}
        const el = document.elementFromPoint({x}, {y});
        if (!el) return {{ applied: false }};

        // 1. 命中元素本身可输入 → 浏览器原生会聚焦，无需干预
        if (__isEditable(el)) return {{ applied: false }};

        // 2. 客观条件：仅当点击无法抵达（pointer-events:none）时才考虑兜底
        let blocked = false;
        try {{ blocked = getComputedStyle(el).pointerEvents === 'none'; }} catch (_) {{}}
        if (!blocked) return {{ applied: false }};

        // 3. 限定已知 UI 库包装层 / label，避免误伤普通容器
        const wrapper = el.closest(
            '.el-input, .el-textarea, .ant-input-affix-wrapper, .ant-input, ' +
            '.n-input, .t-input, .arco-input-wrapper, label'
        );
        if (!wrapper) return {{ applied: false }};

        const inp = wrapper.querySelector('input:not([type="hidden"]), textarea');
        if (!inp || !__isEditable(inp)) return {{ applied: false }};

        inp.focus();
        return {{ applied: true }};
    }} catch (e) {{
        return {{ applied: false }};
    }}
}})()"#,
            judge = editable_judge_js(),
            x = x,
            y = y
        )
    }

    /// 构造**焦点查询**脚本：如实报告当前焦点元素及其来源。
    ///
    /// `fallback_applied` 传入 [`Self::build_precise_fallback_script`] 的返回结果，
    /// 用于把来源标记为 `fallback`（脚本聚焦）还是 `native`（浏览器原生聚焦）。
    ///
    /// 返回结构：
    /// ```json
    /// {
    ///   "editable": true,
    ///   "source": "native" | "fallback" | "none",
    ///   "tag": "INPUT",
    ///   "type": "text",
    ///   "placeholder": "请输入用户名",
    ///   "value": "",
    ///   "readOnly": false,
    ///   "name": "username",
    ///   "hitEditable": true
    /// }
    /// ```
    /// `hitEditable` 表示 `elementFromPoint`（无坐标时退化为 activeElement）直接命中的元素本身是否可输入，
    /// 供排障判断「是真的点到了输入框，还是焦点被别的原因带到输入框」。
    pub fn build_query_script(x: Option<f64>, y: Option<f64>, fallback_applied: bool) -> String {
        let hit_expr = match (x, y) {
            (Some(px), Some(py)) => format!("document.elementFromPoint({px}, {py})"),
            _ => "null".to_string(),
        };

        format!(
            r#"(() => {{
    try {{
        {judge}
        const a = document.activeElement;
        const hitEl = {hit_expr};
        const hitEditable = hitEl ? __isEditable(hitEl) : false;

        if (!a || a === document.body || a === document.documentElement) {{
            return {{ editable: false, source: '{none}', tag: null, hitEditable: hitEditable }};
        }}

        const editable = __isEditable(a);
        const tag = (a.tagName || '').toUpperCase();
        const type = (a.getAttribute && a.getAttribute('type') || '').toLowerCase();

        return {{
            editable: editable,
            source: editable ? '{source}' : '{none}',
            tag: tag,
            type: type || null,
            placeholder: a.placeholder || a.getAttribute('placeholder') || null,
            value: (typeof a.value === 'string') ? a.value : null,
            readOnly: (a.readOnly === true || a.getAttribute('readonly') !== null),
            name: a.name || a.getAttribute('name') || null,
            hitEditable: hitEditable
        }};
    }} catch (e) {{
        return {{ editable: false, source: '{none}', tag: null, hitEditable: false }};
    }}
}})()"#,
            judge = editable_judge_js(),
            hit_expr = hit_expr,
            none = source::NONE,
            source = if fallback_applied { source::FALLBACK } else { source::NATIVE },
        )
    }

    /// 构造**输入前校验**脚本：当前 activeElement 若不接受文本输入，返回 false。
    ///
    /// 用于替代旧实现中「猜第一个可见输入框」的危险兜底 ——
    /// 静默把文字送进错误输入框，比明确报错危害大得多。
    pub fn build_type_precheck_script() -> String {
        format!(
            r#"(() => {{
    try {{
        {judge}
        const a = document.activeElement;
        if (!a || a === document.body || a === document.documentElement) return false;
        return __isEditable(a);
    }} catch (e) {{
        return false;
    }}
}})()"#,
            judge = editable_judge_js()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precise_fallback_requires_pointer_events_none() {
        let s = FocusScripts::build_precise_fallback_script(100.0, 200.0);
        assert!(s.contains("pointerEvents === 'none'"), "必须要求客观条件 pointer-events:none");
        assert!(s.contains("applied: false"), "默认不干预");
        // 严禁无限深度后代搜索
        assert!(
            !s.contains("el.querySelector('input:not([type=\"hidden\"]), textarea, [contenteditable"),
            "禁止在任意容器上做无限深度后代输入框搜索（会误聚焦第一个输入框）"
        );
    }

    #[test]
    fn precise_fallback_limits_to_known_wrappers() {
        let s = FocusScripts::build_precise_fallback_script(10.0, 20.0);
        assert!(s.contains(".el-input"), "应包含 Element UI 包装层");
        assert!(s.contains(".ant-input-affix-wrapper"), "应包含 Ant Design 包装层");
        assert!(s.contains("closest("), "必须用 closest 限定范围");
    }

    #[test]
    fn query_script_reports_source() {
        let native = FocusScripts::build_query_script(Some(1.0), Some(2.0), false);
        assert!(native.contains("'native'"));
        assert!(native.contains("elementFromPoint(1, 2)"));

        let fallback = FocusScripts::build_query_script(Some(1.0), Some(2.0), true);
        assert!(fallback.contains("'fallback'"));

        let no_coord = FocusScripts::build_query_script(None, None, false);
        assert!(no_coord.contains("const hitEl = null"));
    }

    #[test]
    fn editable_judge_covers_key_cases() {
        let j = editable_judge_js();
        assert!(j.contains("TEXTAREA"));
        assert!(j.contains("isContentEditable"));
        assert!(j.contains("readOnly"));
        assert!(j.contains("checkbox"), "非文本 input type 必须列入黑名单");
    }

    #[test]
    fn type_precheck_does_not_guess_first_input() {
        let s = FocusScripts::build_type_precheck_script();
        assert!(!s.contains("querySelectorAll"), "禁止猜第一个输入框");
        assert!(s.contains("__isEditable(a)"), "只校验当前 activeElement");
    }
}
