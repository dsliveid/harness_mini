pub const EXTRACT_TREE_SCRIPT: &str = r#"
(() => {
    const vWidth = window.innerWidth || document.documentElement.clientWidth || 1440;
    const vHeight = window.innerHeight || document.documentElement.clientHeight || 960;
    const scrollX = window.scrollX || window.pageXOffset || document.documentElement.scrollLeft || 0;
    const scrollY = window.scrollY || window.pageYOffset || document.documentElement.scrollTop || 0;
    const totalWidth = Math.max(document.documentElement.scrollWidth, document.body ? document.body.scrollWidth : 0, vWidth);
    const totalHeight = Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0, vHeight);

    // 1. 可交互元素提取 (广谱候选 + 可点击性判定)
    //
    // 历史缺陷（2026-11-24 实测暴露）：旧选择器〔仅 semiconductor 元素〕不含 li/div/卡片/下拉项，
    // 导致机构选择页 4 个机构卡片、Element Plus 下拉选项、弹窗全部不可见，
    // Agent 拿不到可用 ref 只能退化为截图 + 识别。
    // 现改为：广谱查询 → JS 侧可点击性启发式过滤 → 叶子优先去重 → 可点击元素优先配额。
    const selectors = [
        // 表单与基础控件
        'input', 'textarea', 'select', 'button', 'a[href]',
        // ARIA 语义角色
        '[role="button"]', '[role="checkbox"]', '[role="menuitem"]', '[role="option"]',
        '[role="tab"]', '[role="link"]', '[role="switch"]',
        '[role="listitem"]', '[role="treeitem"]',
        // 显式可交互
        '[onclick]', '[tabindex]:not([tabindex="-1"])',
        // 常见 UI 库的可点击容器：卡片 / 列表项 / 菜单 / 下拉选项 / 表格行
        'li', '.el-card', '.el-select-dropdown__item', '.ant-select-item-option',
        '.el-menu-item', '.el-submenu__title', '.el-tabs__item',
        '.ant-menu-item', '.ant-card', '.el-table__row', '.vxe-body--row',
        '.el-tree-node__content', '.ant-tree-node-content-wrapper',
        '.el-dialog', '.el-drawer', '[role="dialog"]',
        // 通用可点击容器（2026-11-30 新增）
        //
        // 实测痛点：会话 3847f058 第 25 步，机构选择页的卡片是 div 且 class 不含上面的
        // el-/ant- 前缀，导致 4 个机构卡片全部未进入可交互清单，Agent 只能猜 :has-text，
        // 结果命中 body 点中视口中心 → 选错机构。
        //
        // 这里补入通用 class 语义匹配。真正的过滤交给下面的 looksInteractive
        //（cursor:pointer / class 语义 / 面积 / 叶子去重）与配额排序，不会无限膨胀。
        '[class*="card"]', '[class*="list-item"]', '[class*="listItem"]',
        '[class*="cell"]', '[class*="tile"]', '[class*="option-item"]'
    ];
    const rawElements = document.querySelectorAll(selectors.join(','));
    const items = [];
    let hiddenCount = 0;

    // ---- 可点击性判定：命中任一条即视为"可交互候选" ----
    const looksInteractive = (el) => {
        const tag = el.tagName.toLowerCase();
        // 表单控件与原生可交互标签直接放行
        if (['input', 'textarea', 'select', 'button', 'a'].includes(tag)) return true;
        const role = (el.getAttribute('role') || '').toLowerCase();
        if (['button', 'option', 'menuitem', 'tab', 'checkbox', 'switch', 'link'].includes(role)) return true;
        if (el.hasAttribute('onclick') || el.hasAttribute('tabindex')) return true;
        // 鼠标指针样式是最可靠的"可点击"信号
        try {
            if (window.getComputedStyle(el).cursor === 'pointer') return true;
        } catch (_) {}
        // class 语义兜底（覆盖各类 UI 库命名习惯）
        const cls = typeof el.className === 'string' ? el.className : '';
        if (/btn|button|card|item|tab|menu|option|link|cell|row|node|choice|select/i.test(cls)) return true;
        return false;
    };

    // ---- 弹窗归属判定：元素是否位于「可见」弹窗容器内 ----
    //
    // 实测痛点（2026-11-24）：弹窗里 3 个 `placeholder="请输入"` 的 input 与页面上同名 input
    // 指纹一致，列表里只以 `_2`/`_3` 后缀区分，Agent 无法判断该填哪一个。
    // 必须显式标注归属弹窗，并在 markdown 中分组展示。
    const DIALOG_SEL = '[class*="dialog"],[class*="modal"],[class*="drawer"],[class*="popup"],[role="dialog"]';
    const dialogContainerOf = (el) => {
        let node = el;
        let depth = 0;
        while (node && node.nodeType === 1 && depth < 12) {
            try {
                if (node.matches && node.matches(DIALOG_SEL)) return node;
            } catch (_) {}
            node = node.parentElement;
            depth++;
        }
        return null;
    };
    // 缓存已判定过的弹窗容器可见性，避免对同一容器重复取样式
    const dialogVisibleCache = new Map();
    const isInDialog = (el) => {
        const box = dialogContainerOf(el);
        if (!box) return false;
        if (dialogVisibleCache.has(box)) return dialogVisibleCache.get(box);
        let vis = false;
        try {
            const r = box.getBoundingClientRect();
            const st = window.getComputedStyle(box);
            vis = r.width > 0 && r.height > 0
                && st.display !== 'none' && st.visibility !== 'hidden'
                && st.opacity !== '0' && parseFloat(st.opacity) !== 0;
        } catch (_) { vis = false; }
        dialogVisibleCache.set(box, vis);
        return vis;
    };

    // ---- 叶子优先：父容器与其唯一子元素文本相同则丢弃父容器，避免父子重复计入 ----
    const isDuplicateParent = (el, normalizedText) => {
        if (!normalizedText) return false;
        for (const c of el.children) {
            const ct = (c.innerText || c.textContent || '').trim().replace(/\s+/g, ' ');
            if (ct && ct === normalizedText) return true;
        }
        return false;
    };

    const elements = [];
    for (const el of rawElements) {
        try {
            if (!looksInteractive(el)) continue;
            const txt = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
            const tag = el.tagName.toLowerCase();
            const isFormControl = ['input', 'textarea', 'select', 'button'].includes(tag);
            // 无文本且非表单控件 → 无操作价值，丢弃
            if (!txt && !isFormControl) continue;
            if (isDuplicateParent(el, txt)) continue;
            elements.push(el);
        } catch (_) {}
    }

    // 配额优先序：表单控件（输入/按钮）最常用，必须优先占位；
    // 其次才是卡片/菜单/下拉项等容器类可点击元素。
    // 否则卡片较多时会把 100 个名额占满，导致关键输入框丢失。
    elements.sort((a, b) => {
        const rank = (el) => {
            const t = el.tagName.toLowerCase();
            if (['input', 'textarea', 'select'].includes(t)) return 0;
            if (t === 'button' || t === 'a') return 1;
            return 2;
        };
        return rank(a) - rank(b);
    });

    // ============ 稳定 ref 指纹机制 ============
    // 历史缺陷：旧实现按遍历序号生成 @e1..@eN，任一前置元素隐藏/显示即导致其后全部重编号，
    // Agent 缓存的 @e5 会漂移到完全不同的元素上。改为「元素特征指纹 → 哈希」后 ref 抗 DOM 波动。
    const refMap = {};
    const usedRefs = {};

    // FNV-1a 变体双通道哈希，输出 8 位十六进制
    const hashText = (str) => {
        let h1 = 0x811c9dc5, h2 = 0x01000193;
        for (let i = 0; i < str.length; i++) {
            const c = str.charCodeAt(i);
            h1 = Math.imul(h1 ^ c, 0x01000193) >>> 0;
            h2 = Math.imul((h2 + c) >>> 0, 0x85ebca6b) >>> 0;
        }
        return ((h1 ^ h2) >>> 0).toString(16).padStart(8, '0');
    };

    // 动态 ID 特征识别：超过 4 位连续数字 / 长十六进制 / 框架前缀
    const isDynamicId = (id) => {
        if (!id) return true;
        if (/\d{4,}/.test(id)) return true;
        if (/^[0-9a-f]{8,}$/i.test(id)) return true;
        if (/^(react|ember|vue-|radix-|headlessui-|:r)/i.test(id)) return true;
        return false;
    };

    // 结构路径兜底（仅在元素缺少一切可辨识特征时使用）
    const buildPath = (el) => {
        const parts = [];
        let node = el;
        let depth = 0;
        while (node && node.nodeType === 1 && depth < 6) {
            const parent = node.parentElement;
            const t = node.tagName.toLowerCase();
            if (!parent) { parts.unshift(t); break; }
            const idx = Array.prototype.indexOf.call(parent.children, node) + 1;
            parts.unshift(t + ':nth-child(' + idx + ')');
            node = parent;
            depth++;
        }
        return parts.join('>');
    };

    // 指纹生成：按稳定性优先级依次取证
    const buildFingerprint = (el, tag) => {
        for (const attr of ['data-testid', 'data-test', 'data-cy', 'data-qa']) {
            const v = el.getAttribute(attr);
            if (v) return 'testid:' + v;
        }
        const id = el.getAttribute('id');
        if (id && !isDynamicId(id)) return 'id:' + id;
        const name = el.getAttribute('name');
        if (name) return 'name:' + tag + ':' + name;
        const aria = el.getAttribute('aria-label') || el.getAttribute('aria-labelledby');
        if (aria) return 'aria:' + tag + ':' + aria;
        const type = el.getAttribute('type') || '';
        const ph = el.getAttribute('placeholder') || '';
        const href = el.getAttribute('href') || '';
        let text = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
        if (text.length > 40) text = text.slice(0, 40);
        if (type || ph || text || href) {
            return 'feat:' + tag + ':' + type + ':' + ph + ':' + text + ':' + href.slice(0, 60);
        }
        return 'path:' + buildPath(el);
    };

    for (let el of elements) {
        try {
            const style = window.getComputedStyle(el);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
                continue;
            }
            const rect = el.getBoundingClientRect();
            if (rect.width === 0 && rect.height === 0) {
                continue;
            }

            const tagName = el.tagName.toLowerCase();

            // 生成稳定 ref 并处理同指纹碰撞
            const fp = buildFingerprint(el, tagName);
            let refId = '@e' + hashText(fp);
            if (usedRefs[refId]) {
                usedRefs[refId] += 1;
                refId = refId + '_' + usedRefs[refId];
            } else {
                usedRefs[refId] = 1;
            }
            el.setAttribute('data-harness-ref', refId);
            refMap[refId] = {
                tag: tagName,
                name: el.getAttribute('name') || '',
                placeholder: el.getAttribute('placeholder') || '',
                text: (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 40),
                path: buildPath(el)
            };

            // 检查元素是否在当前视口内可见 (In-Viewport)
            const inViewport = (
                rect.bottom > 0 &&
                rect.right > 0 &&
                rect.top < vHeight &&
                rect.left < vWidth
            );

            if (inViewport) {
                if (items.length < 100) {
                    const type = el.getAttribute('type') || '';
                    const name = el.getAttribute('name') || '';
                    const placeholder = el.getAttribute('placeholder') || '';
                    let text = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
                    if (text.length > 60) text = text.slice(0, 60) + '...';
                    const value = el.value !== undefined && el.value !== null ? String(el.value) : '';
                    const href = el.getAttribute('href') || '';

                    items.push({
                        ref: refId,
                        tag: tagName,
                        type: type || undefined,
                        name: name || undefined,
                        placeholder: placeholder || undefined,
                        text: text || undefined,
                        value: value || undefined,
                        href: href ? href.slice(0, 60) : undefined,
                        inDialog: isInDialog(el) || undefined,
                    });
                } else {
                    hiddenCount++;
                }
            } else {
                hiddenCount++;
            }
        } catch (_) {}
    }

    // 暴露反查映射：DOM 重渲染后 data-harness-ref 属性会丢失，靠此表二次定位
    window.__harness_ref_map = refMap;

    // 2. 页面通知、警告、空状态以及关键错误遮罩 (Webpack / Vite / UI Error Overlays)
    const notices = [];
    const dom_overlays = [];
    try {
        // Webpack Dev Server 编译错误遮罩 (iframe 容器或 Shadow DOM)
        const webpackOverlay = document.querySelector('#webpack-dev-server-client-overlay');
        if (webpackOverlay) {
            let txt = '';
            if (webpackOverlay.contentDocument) {
                const div = webpackOverlay.contentDocument.getElementById('webpack-dev-server-client-overlay-div') 
                         || webpackOverlay.contentDocument.body;
                txt = div ? (div.innerText || div.textContent || '') : '';
            } else if (webpackOverlay.shadowRoot) {
                txt = webpackOverlay.shadowRoot.textContent || '';
            } else {
                txt = webpackOverlay.innerText || webpackOverlay.textContent || '';
            }
            txt = txt.trim();
            if (txt) {
                const item = `[Webpack 编译错误]: ${txt.slice(0, 500)}`;
                dom_overlays.push(item);
                notices.push(item);
            }
        }

        // Vite 构建错误遮罩
        const viteOverlay = document.querySelector('vite-error-overlay');
        if (viteOverlay) {
            let txt = viteOverlay.shadowRoot ? viteOverlay.shadowRoot.textContent : (viteOverlay.innerText || viteOverlay.textContent);
            txt = (txt || '').trim();
            if (txt) {
                const item = `[Vite 构建错误]: ${txt.slice(0, 500)}`;
                dom_overlays.push(item);
                notices.push(item);
            }
        }

        const noticeSelectors = [
            '.el-message--error', '.yh-message--error', '.ant-message-error',
            '.el-alert__title', '.el-alert__description', '.el-message__content',
            '.yh-alert__title', '.yh-alert__description', '.yh-message__content',
            '.ant-alert-message', '.ant-alert-description', '.ant-message-custom-content',
            // 空状态：独立空态组件
            '.el-empty__description', '.ant-empty-description',
            // 空状态：表格空数据（Element Plus / vxe-table / 通用）
            // 缺这几项会导致「暂无数据」完全不可见，Agent 只能靠截图判断，
            // 这是 2026-11-24 实测中被迫截图的首要原因之一。
            '.el-table__empty-text', '.el-table__empty-block', '.ant-table-placeholder',
            '.vxe-table--empty-text', '.vxe-table--empty-placeholder',
            '[role="alert"]', '.empty-text', '.empty-data',
            // 弹窗 / 抽屉 / 遮罩（Element Plus 2.x 已移除 __wrapper，改用 el-overlay）
            '.el-overlay', '.el-dialog__title', '.el-drawer__title',
            // 加载态：与「空数据」区分开，避免把"还在加载"误判成"没有数据"
            '.el-loading-mask', '.el-loading-spinner'
        ];
        const noticeNodes = document.querySelectorAll(noticeSelectors.join(','));
        for (let nel of noticeNodes) {
            let t = (nel.innerText || nel.textContent || '').trim().replace(/\s+/g, ' ');
            if (t && t.length > 0 && !notices.includes(t)) {
                if (nel.classList.contains('el-message--error') || nel.classList.contains('yh-message--error') || nel.classList.contains('ant-message-error')) {
                    dom_overlays.push(`[全局错误弹窗]: ${t.slice(0, 200)}`);
                }
                // 加载态单独标注：明确区分「正在加载」与「确实为空」
                if (nel.classList.contains('el-loading-mask') || nel.classList.contains('el-loading-spinner')) {
                    notices.push(`[加载中] ${t.slice(0, 80)}`);
                } else if (nel.classList.contains('el-table__empty-text') || nel.classList.contains('el-table__empty-block')
                    || nel.classList.contains('ant-table-placeholder') || nel.classList.contains('vxe-table--empty-text')
                    || nel.classList.contains('el-empty__description') || nel.classList.contains('ant-empty-description')) {
                    notices.push(`[空数据] ${t.slice(0, 80)}`);
                } else {
                    notices.push(t.slice(0, 120));
                }
                if (notices.length >= 12) break;
            }
        }
    } catch (_) {}

    // 3. 业务数据表格概览 (支持标准 table, el-table, vxe-table, ant-table)
    const tables = [];
    try {
        const tableNodes = document.querySelectorAll('table, .el-table, .vxe-table, .ant-table');
        for (let tbl of tableNodes) {
            // 提取表头
            const thNodes = tbl.querySelectorAll('th, .vxe-header--column, .el-table__header th');
            const headers = [];
            for (let th of thNodes) {
                let ht = (th.innerText || th.textContent || '').trim().replace(/\s+/g, ' ');
                if (ht && !headers.includes(ht)) {
                    headers.push(ht.slice(0, 25));
                }
            }

            // 提取行数据 (最多前 10 行)
            const rows = [];
            const trNodes = tbl.querySelectorAll('tbody tr, .vxe-body--row, .el-table__body-wrapper tbody tr');
            let rCount = 0;
            for (let tr of trNodes) {
                const cellNodes = tr.querySelectorAll('td, .vxe-body--column, .el-table__cell');
                const rowData = [];
                for (let c of cellNodes) {
                    let ct = (c.innerText || c.textContent || '').trim().replace(/\s+/g, ' ');
                    rowData.push(ct.slice(0, 35));
                }
                if (rowData.some(x => x.length > 0)) {
                    rows.push(rowData);
                    rCount++;
                    if (rCount >= 10) break;
                }
            }

            if (headers.length > 0 || rows.length > 0) {
                let mdTable = '';
                if (headers.length > 0) {
                    mdTable += '| ' + headers.join(' | ') + ' |\n';
                    mdTable += '| ' + headers.map(() => '---').join(' | ') + ' |\n';
                }
                for (let r of rows) {
                    const padded = headers.length > 0
                        ? headers.map((_, i) => r[i] || '')
                        : r;
                    mdTable += '| ' + padded.join(' | ') + ' |\n';
                }
                if (mdTable.trim().length > 0) {
                    tables.push(mdTable.trim());
                    if (tables.length >= 3) break;
                }
            }
        }
    } catch (_) {}

    const totalPages = Math.max(1, Math.ceil(totalHeight / vHeight));
    const currentPage = Math.min(totalPages, Math.floor(scrollY / vHeight) + 1);

    return {
        title: document.title,
        url: window.location.href,
        viewport: {
            scroll_x: Math.round(scrollX),
            scroll_y: Math.round(scrollY),
            viewport_width: Math.round(vWidth),
            viewport_height: Math.round(vHeight),
            total_width: Math.round(totalWidth),
            total_height: Math.round(totalHeight),
            current_page: currentPage,
            total_pages: totalPages,
            has_more_down: (scrollY + vHeight + 10) < totalHeight,
            has_more_up: scrollY > 10
        },
        elements: items,
        hidden_elements_count: hiddenCount,
        notices: notices,
        dom_overlays: dom_overlays,
        tables: tables
    };
})()
"#;

/// 共享的元素定位 JS（嵌入到各交互脚本中）
///
/// 支持四种定位策略，按可靠性降序：
/// 1. 稳定 ref 属性直查 `[data-harness-ref="@e..."]`
/// 2. ref 属性丢失（DOM 重渲染）→ 走 `window.__harness_ref_map` 反查表二次定位
/// 3. 结构路径兜底（nth-child 链）
/// 4. 语义选择器 `:has-text('...')` / `:contains('...')`
/// 5. 普通 CSS 选择器
pub const FIND_TARGET_JS: &str = r#"
        const buildPathSafe = (el) => {
            const parts = [];
            let node = el;
            let depth = 0;
            while (node && node.nodeType === 1 && depth < 6) {
                const parent = node.parentElement;
                const t = node.tagName.toLowerCase();
                if (!parent) { parts.unshift(t); break; }
                const idx = Array.prototype.indexOf.call(parent.children, node) + 1;
                parts.unshift(t + ':nth-child(' + idx + ')');
                node = parent;
                depth++;
            }
            return parts.join('>');
        };

        const findTarget = (sel) => {
            if (!sel) return null;

            // 0. 卡片编号 #N（2026-11-30 十二期新增，最高优先级）
            //
            // 实测缺陷（会话 266a61fe seq=19）：probe_page 输出「#1~#12」卡片清单，
            // 文案还教模型「选第一个即点 #1」，但 findTarget 的 5 条定位策略里
            // **没有任何一条解析 #N**，于是 `#6` 落到普通 CSS 的 querySelector('#6')
            // （非法选择器）→ null → CLICK_FAILED「未找到目标元素」，白烧一轮。
            //
            // 现策略（三级回查）：
            //   ① 属性直查 [data-harness-card-idx=N]（probe_page 时写入，最快）
            //   ② window.__harness_card_list 快照 + ref 反查（DOM 重渲染后属性丢失）
            //   ③ 快照里的 text + cls 二次定位（ref 也丢了时的最后兜底）
            const mCardIdx = /^#(\d{1,3})$/.exec(sel.trim());
            if (mCardIdx) {
                const idx = parseInt(mCardIdx[1], 10);
                if (idx >= 1) {
                    // ① 属性直查
                    try {
                        const byAttr = document.querySelector('[data-harness-card-idx="' + idx + '"]');
                        if (byAttr && isVisibleEl(byAttr)) return byAttr;
                    } catch (_) {}

                    const snapshot = (window.__harness_card_list || []);
                    const meta = snapshot[idx - 1];
                    if (meta) {
                        // ② ref 反查
                        if (meta.ref) {
                            try {
                                const byRef = document.querySelector('[data-harness-ref="' + meta.ref + '"]');
                                if (byRef) return byRef;
                            } catch (_) {}
                        }
                        // ③ text + cls 二次定位
                        if (meta.text) {
                            const want = String(meta.text).replace(/\s+/g, ' ').trim();
                            let pool = [];
                            try {
                                const firstCls = String(meta.cls || '').trim().split(/\s+/)[0];
                                pool = firstCls
                                    ? Array.prototype.slice.call(document.querySelectorAll('.' + firstCls))
                                    : [];
                            } catch (_) { pool = []; }
                            for (const el of pool) {
                                const t = ((el.innerText || el.textContent) || '')
                                    .replace(/\s+/g, ' ').trim().slice(0, 60);
                                if (t === want && isVisibleEl(el)) return el;
                            }
                        }
                    }
                }
                // 边界兜底：`#123` 也可能是页面某元素的 HTML id（旧实现下 querySelector('#123')
                // 属非法选择器必然会抛错，这里顺手救活）。仅当卡片索引与快照都没命中时才尝试。
                try {
                    const byId = document.getElementById(sel.trim().slice(1));
                    if (byId && isVisibleEl(byId)) return byId;
                } catch (_) {}
                // 编号已失效（页面已跳转/重渲染）：明确返回 null，
                // 让上层失败文案能给出「重新 probe_page」的指引，而不是「选择器非法」的误判。
                return null;
            }

            // 1 & 2. 稳定 ref：属性直查 → refMap 反查
            const isRefQuery = sel.startsWith('[data-harness-ref=');
            if (isRefQuery) {
                const byAttr = document.querySelector(sel);
                if (byAttr) return byAttr;

                const mRef = sel.match(/\[data-harness-ref=["']([^"']+)["']\]/);
                const refKey = mRef ? mRef[1] : null;
                const meta = refKey && window.__harness_ref_map ? window.__harness_ref_map[refKey] : null;
                if (meta) {
                    const tag = meta.tag || '*';
                    const candidates = document.querySelectorAll(tag);
                    // 2a. 按 name 精确区分
                    if (meta.name) {
                        for (let el of candidates) {
                            if ((el.getAttribute('name') || '') === meta.name) return el;
                        }
                    }
                    // 2b. 按 placeholder
                    if (meta.placeholder) {
                        for (let el of candidates) {
                            if ((el.getAttribute('placeholder') || '') === meta.placeholder) return el;
                        }
                    }
                    // 2c. 按归一化文本
                    if (meta.text) {
                        for (let el of candidates) {
                            const tx = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 40);
                            if (tx === meta.text) return el;
                        }
                    }
                    // 3. 结构路径兜底
                    if (meta.path) {
                        const all = document.querySelectorAll('*');
                        for (let el of all) {
                            if (buildPathSafe(el) === meta.path) return el;
                        }
                    }
                }
                // ref 已彻底失联，落到下面的通用策略再试一次
            }

            // 4. 语义选择器
            //
            // 2026-11-30 重大修复（"选第一个机构却点中第三个" 实测定案）：
            // 旧实现对 `:has-text(X)` 取 `querySelectorAll('*')` 按 DOM 序找首个 `innerText.includes(X)` 的元素。
            // 由于遍历自 `html` → `body` → 容器，而 `body.innerText` **必然包含**目标文本，
            // 于是永远返回 `body`（或最外层容器）→ 点击落在视口正中心 → 点中布局中居中的那张卡片。
            // 这就是"用文本选择器点第一个机构，结果选到第三个"的根因。
            //
            // 现策略（按优先级）：
            //   ① 完全匹配（归一化后 trim 相等）优先，避免 '提交' 命中 '提交审核'
            //   ② 在候选集中取"文本量最小"的匹配元素（即最接近叶子的那个），杜绝祖先污染
            //   ③ 优先语义可点击标签（button/a/[role=button]/input/label/li/tr 等）
            //   ④ 命中叶子后若其自身不可点击，向上回溯到最近的可点击祖先（卡片常为 div 包裹标题）
            if (sel.includes(':has-text(') || sel.includes(':contains(')) {
                const m = sel.match(/^(.*?):(has-text|contains)\(['"](.*)['"]\)$/);
                if (m) {
                    const baseTag = m[1].trim() || '*';
                    const textToFind = m[3].trim();
                    const norm = (s) => (s || '').replace(/\s+/g, ' ').trim();

                    const candidates = document.querySelectorAll(baseTag);

                    const CLICKABLE = ['BUTTON', 'A', 'INPUT', 'LABEL', 'LI', 'TR', 'TD', 'SUMMARY', 'OPTION'];

                    // ===== 容器陷阱判定（2026-11-30 十七期新增）=====
                    //
                    // 实测定案（会话 cbd5e6e1）：`:has-text('云南省卫生健康委员会')` 最终选中
                    // `div.yh-row`（1220x260，含 4 张机构卡片的行容器），点其中心 (720,423)
                    // 恰好落在第三张卡片「保山市」→ 表现为「让选第一个机构，结果进了第三个」。
                    //
                    // 十二期的 isContainerTrap 只写在 probe_page 的卡片采集段（3.65），
                    // 用于「不给容器发编号」，而 findTarget 的这条路径完全不经过它 —— 覆盖盲区。
                    //
                    // 判定三层（命中任一即视为容器，不参与择优）：
                    //   ① 面积占视口 > 85%，无论什么样式都太大
                    //   ② 面积 > 55% 且非 pointer 且内部可交互子元素 >= 3
                    //   ③ 内部含 >= 2 个「同 class 但文本各不同」的同构兄弟块（行/网格容器特征）
                    const isContainerTrap = (el) => {
                        try {
                            const r = el.getBoundingClientRect();
                            const vw = window.innerWidth || 1440;
                            const vh = window.innerHeight || 960;
                            const areaRatio = (r.width * r.height) / Math.max(1, vw * vh);

                            // ① 绝对过大
                            if (areaRatio > 0.85) return true;

                            let pointer = '';
                            try { pointer = (window.getComputedStyle(el).cursor || '').toLowerCase(); } catch (_) {}
                            const hasPointer = pointer === 'pointer';
                            if (hasPointer) return false;   // 明确是指针样式 → 视为可点元素，不做容器判定

                            // ② 大包裹层 + 内部多个可交互子元素
                            if (areaRatio > 0.55) {
                                let innerLen = 0;
                                try {
                                    innerLen = el.querySelectorAll(
                                        'button,a,input,select,[onclick],[role="button"],[class*="btn"],[class*="button"],[class*="item"],[class*="card"]'
                                    ).length;
                                } catch (_) {}
                                if (innerLen >= 3) return true;
                            }

                            // ③ 同构兄弟块检测
                            const groups = {};
                            const collect = (node, depth) => {
                                if (depth > 2 || !node || !node.children) return;
                                for (const c of node.children) {
                                    let key = '';
                                    try {
                                        key = (typeof c.className === 'string' && c.className)
                                            ? c.className.trim().split(/\s+/)[0] : c.tagName;
                                    } catch (_) { key = c.tagName; }
                                    const t = ((c.innerText || c.textContent) || '')
                                        .replace(/\s+/g, ' ').trim();
                                    if (t.length >= 2) {
                                        if (!groups[key]) groups[key] = [];
                                        if (groups[key].indexOf(t) < 0) groups[key].push(t);
                                    }
                                    collect(c, depth + 1);
                                }
                            };
                            collect(el, 0);
                            for (const k in groups) {
                                if (groups[k].length >= 2) return true;
                            }
                            return false;
                        } catch (_) { return false; }
                    };

                    const scoreOf = (el) => {
                        // 语义可点击标签排序权重：越小越优先
                        const tag = el.tagName;
                        if (CLICKABLE.indexOf(tag) >= 0) return 0;
                        if (el.getAttribute && el.getAttribute('role') === 'button') return 0;
                        if (el.hasAttribute && (el.hasAttribute('onclick') || el.hasAttribute('data-harness-ref'))) return 1;
                        return 2;
                    };

                    // 双通道记录：干净通道（已剔除容器）+ 原始通道（不过滤，作安全阀）
                    let exactHit = null, exactLen = Infinity;
                    let looseHit = null, looseLen = Infinity;
                    let rawExactHit = null, rawExactLen = Infinity;
                    let rawLooseHit = null, rawLooseLen = Infinity;

                    for (const el of candidates) {
                        const raw = el.innerText || el.textContent || '';
                        const full = norm(raw);
                        if (!full) continue;
                        const ownLen = full.length;
                        if (!isVisibleEl(el)) continue;

                        const isExact = (full === norm(textToFind));
                        const isLoose = !isExact && (full.indexOf(norm(textToFind)) >= 0);
                        if (!isExact && !isLoose) continue;

                        const trap = isContainerTrap(el);

                        // 安全阀通道：不过滤
                        if (isExact) {
                            const betterRaw = ownLen < rawExactLen
                                || (ownLen === rawExactLen && scoreOf(el) < scoreOf(rawExactHit));
                            if (!rawExactHit || betterRaw) { rawExactHit = el; rawExactLen = ownLen; }
                        } else {
                            const betterRaw = ownLen < rawLooseLen
                                || (ownLen === rawLooseLen && scoreOf(el) < scoreOf(rawLooseHit));
                            if (!rawLooseHit || betterRaw) { rawLooseHit = el; rawLooseLen = ownLen; }
                        }

                        // 干净通道：剔除容器
                        if (trap) continue;
                        if (isExact) {
                            const better = ownLen < exactLen
                                || (ownLen === exactLen && scoreOf(el) < scoreOf(exactHit));
                            if (!exactHit || better) { exactHit = el; exactLen = ownLen; }
                        } else {
                            const better = ownLen < looseLen
                                || (ownLen === looseLen && scoreOf(el) < scoreOf(looseHit));
                            if (!looseHit || better) { looseHit = el; looseLen = ownLen; }
                        }
                    }

                    let picked = exactHit || looseHit;
                    let containerFiltered = false;
                    if (!picked) {
                        // 安全阀：干净通道全被剔除 → 回退到原始通道，
                        // 保证不会因为过滤过严导致原本可用的点击全部失效
                        const fallback = rawExactHit || rawLooseHit;
                        if (fallback) {
                            picked = fallback;
                            containerFiltered = true;
                        }
                    }

                    if (picked) {
                        // ④ 若命中元素自身不可点击，向上找最近的可点击祖先（卡片类布局常见）
                        //
                        // 2026-11-30 十七期修正：旧实现在这里用 /(card|item|cell|option|list-item|row)/i
                        // 判定「可点击祖先」，其中 `row` 会把 `.yh-row`（多卡片行容器）当成目标，
                        // 直接 return → 正是「选第一个机构却进了第三个」的最后一环。
                        // 现在：回溯得到的祖先也必须通过 isContainerTrap 检查，否则放弃回溯、返回 picked 本身。
                        let node = picked;
                        let depth = 0;
                        while (node && node.nodeType === 1 && depth < 5) {
                            const tag = node.tagName;
                            const role = node.getAttribute && node.getAttribute('role');
                            const clickableAncestor =
                                CLICKABLE.indexOf(tag) >= 0 || role === 'button'
                                || (node.hasAttribute && node.hasAttribute('onclick'))
                                || (node.tagName === 'DIV' && node.className && typeof node.className === 'string'
                                    && /(card|item|cell|option|list-item)/i.test(node.className));
                            if (clickableAncestor && isVisibleEl(node)) {
                                // 关键：回溯到的祖先若本身是容器陷阱，不得采用
                                if (!isContainerTrap(node)) return node;
                                break;
                            }
                            node = node.parentElement;
                            depth++;
                        }
                        // 返回前最后一道校验：picked 自身也不能是容器
                        if (!isContainerTrap(picked)) {
                            // 记录容器过滤状态，供坐标诊断日志读取（十七期）
                            try {
                                window.__harness_last_find = {
                                    container_filtered: containerFiltered,
                                    picked: (picked.tagName || '') +
                                        (typeof picked.className === 'string' && picked.className
                                            ? '.' + picked.className.trim().split(/\s+/)[0] : '')
                                };
                            } catch (_) {}
                            return picked;
                        }
                        // picked 是容器且无更优解 → 返回 null，交由上层选择器兜底
                        // （宁可明确失败，也不静默点到错误位置）
                        try {
                            window.__harness_last_find = {
                                container_filtered: true,
                                picked: null,
                                reason: 'all_candidates_are_container'
                            };
                        } catch (_) {}
                        return null;
                    }
                    try {
                        window.__harness_last_find = { container_filtered: false, picked: null, reason: 'no_match' };
                    } catch (_) {}
                }
            }

            // 5. 普通 CSS
            try {
                // 剥离 jQuery 专有伪类（2026-11-30 八期新增）
                //
                // 实测（会话 b7911acd seq=41）：模型传了 `.yh-select-dropdown:visible`。
                // `:visible` 是 jQuery 扩展伪类，标准 querySelectorAll 不支持 → 抛异常
                // → 返回 null → pick 分支回退到 document.body → 在整页找第 9 个 li
                // → 点中了左侧菜单「用户档案管理」。
                //
                // 这里先把这些伪类剥掉再用，让选择器回归合法；若剥离后仍非法才返回 null。
                const stripJqueryPseudo = (s) => {
                    if (!s) return s;
                    return s
                        .replace(/:(visible|hidden|first|last|even|odd|selected|checked|disabled|enabled|header|parent|input|button|text|radio|checkbox|submit|password)\b/gi, '')
                        .replace(/:eq\(\s*\d+\s*\)/gi, '')
                        .replace(/:gt\(\s*\d+\s*\)/gi, '')
                        .replace(/:lt\(\s*\d+\s*\)/gi, '')
                        .replace(/\s+/g, ' ')
                        .trim();
                };
                const cleanSel = stripJqueryPseudo(sel) || '*';
                const all = Array.prototype.slice.call(document.querySelectorAll(cleanSel));
                if (all.length <= 1) return all.length ? all[0] : null;
                // 多实例：优先返回第一个可见实例
                for (const el of all) {
                    try { if (isVisibleEl(el)) return el; } catch (_) {}
                }
                return all[0];
            } catch (_) {
                return null;
            }
        };

        // ---- 可见性判定：尺寸非零且未被 display/visibility/opacity 隐藏 ----
        const isVisibleEl = (el) => {
            if (!el || typeof el.getBoundingClientRect !== 'function') return false;
            let r;
            try { r = el.getBoundingClientRect(); } catch (_) { return false; }
            if (!(r.width > 0 && r.height > 0)) return false;
            let st = null;
            try { st = window.getComputedStyle(el); } catch (_) { return false; }
            if (!st) return false;
            if (st.display === 'none' || st.visibility === 'hidden') return false;
            if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
            return true;
        };

        // 收集选择器命中的全部候选实例（ref / 语义选择器 / 普通 CSS 三路）
        const collectTargets = (sel) => {
            if (!sel) return [];
            try {
                if (sel.startsWith('[data-harness-ref=')) {
                    const one = findTarget(sel);
                    return one ? [one] : [];
                }
                if (sel.includes(':has-text(') || sel.includes(':contains(')) {
                    const m = sel.match(/^(.*?):(has-text|contains)\(['"](.*)['"]\)$/);
                    if (m) {
                        const baseTag = m[1].trim() || '*';
                        const textToFind = m[3].trim();
                        const out = [];
                        for (const el of document.querySelectorAll(baseTag)) {
                            if ((el.innerText || el.textContent || '').includes(textToFind)) out.push(el);
                        }
                        return out;
                    }
                }
                return Array.prototype.slice.call(document.querySelectorAll(sel));
            } catch (_) {
                return [];
            }
        };

        // ---- 多实例择优 ----
        // 历史缺陷（2026-11-24 实测）：querySelector 只取第一个匹配，命中历史残留的隐藏实例后
        // 直接报「元素存在但不可见」，而页面上其实有可见的同名弹窗实例，导致 Agent 误判。
        // 现改为遍历全部实例，取「可见 + 面积最大」者，并回传实例总数/可见数供诊断分级。
        const findBestVisible = (sel) => {
            const list = collectTargets(sel);
            let best = null;
            let bestArea = -1;
            let visibleCount = 0;
            for (const n of list) {
                if (!isVisibleEl(n)) continue;
                visibleCount++;
                let area = 0;
                try {
                    const r = n.getBoundingClientRect();
                    area = r.width * r.height;
                } catch (_) { area = 0; }
                if (area > bestArea) { bestArea = area; best = n; }
            }
            return { el: best, total: list.length, visibleCount: visibleCount };
        };
    "#;

/// 探测下拉/列表的选项数量（用于区分「未展开」「空数据」「有数据」）
///
/// 背景（2026-11-24 实测）：Agent 用 `wait_for_selector(".el-select-dropdown__item")`
/// 超时后只能得到"未找到目标元素"，无法判断究竟是下拉没展开、还是接口返回空数据。
/// 结果只能靠截图肉眼确认——这正是视觉调用泛滥的直接原因。
///
/// 本脚本返回结构化的选项统计，让"空"成为可读的事实而非未知。
pub fn build_probe_options_script(container_selector: &str) -> String {
    let sel = container_selector.replace('"', "\\\"");
    format!(
        r#"(() => {{
            {find}
            // 选项候选集：跨 UI 库通用（含自研库 yh-* 与通用 class 语义）
            const OPTION_SEL = [
                // 精确类名（Element Plus / Ant Design / 原生）
                '.el-select-dropdown__item', '.el-select-dropdown__item span',
                '.ant-select-item-option', '.ant-select-item',
                'option', '[role="option"]', '[role="menuitem"]',
                '.el-scrollbar__view li',
                // 通用类名语义（2026-11-30 新增：覆盖自研 UI 库如 yh-select-dropdown__item）
                '[class*="dropdown__item"]', '[class*="dropdown-item"]',
                '[class*="select-dropdown"] li', '[class*="select__dropdown"] li',
                '[class*="option"]',
                'li'
            ].join(',');

            // 文本归一化：去零宽字符、不换行空格，压缩空白
            const normText = (s) => (s || '')
                .replace(/[\u200b-\u200d\ufeff]/g, '')
                .replace(/\u00a0/g, ' ')
                .replace(/\s+/g, ' ')
                .trim();

            const isVisibleBox = (n) => {{
                try {{
                    const r = n.getBoundingClientRect();
                    if (!(r.width > 0 && r.height > 0)) return false;
                    const st = window.getComputedStyle(n);
                    if (st.display === 'none' || st.visibility === 'hidden') return false;
                    if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                    return true;
                }} catch (_) {{ return false; }}
            }};

            // 选项专用可见性判定（2026-11-30 四期新增）
            //
            // 决定性实测证据（会话 8bc334cd seq=83）：
            //   `wait_for_selector .yh-select-dropdown__item` 报
            //   「匹配到 55 个实例但全部不可见（可见 0 个）」——
            //   选项节点确实在 DOM 里，但 getBoundingClientRect() 返回 0 尺寸。
            //   同时 seq=45 截图显示下拉明确已展开且含「默认科室」，probe_options 却报 0 项。
            //
            // 根因：把「DOM 存在性」与「视觉可见性」混为一谈，用后者做硬性过滤。
            // 本系统（yh-* UI 库）的选项常用 transform 定位或在虚拟滚动容器内，
            // 自身 rect 为 0 但实际可见可点。
            //
            // 新判定：只排除「确实隐藏」，不再强求 rect 宽高 > 0。
            const isOptionUsable = (n) => {{
                try {{
                    if (!n || !n.isConnected) return false;
                    const t = normText(n.innerText || n.textContent);
                    if (!t) return false;
                    // 明确隐藏样式才排除
                    const st = window.getComputedStyle(n);
                    if (st.display === 'none' || st.visibility === 'hidden') return false;
                    if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                    // 必须实际参与布局（getClientRects 非空），但不强求宽高阈值
                    if (n.getClientRects().length === 0) return false;
                    return true;
                }} catch (_) {{ return false; }}
            }};

            // ============ 通用浮层识别（三路） ============
            // 历史缺陷（2026-11-30 定案）：旧实现硬编码 ['.el-select-dropdown','.ant-select-dropdown',
            // '.el-popper','.el-autocomplete-suggestion']，完全不含自研 UI 库的 yh-select-dropdown。
            // 结果 visiblePopup 恒为 null → 回退到 input 容器内查找 → 永远 0 项 →
            // Agent 只能反复盲试 pick_first / pick_by_text / 自写 JS，实测浪费 10+ 步。
            const detectVisiblePopups = () => {{
                const out = [];
                const seen = new Set();

                // 明确不是下拉浮层的容器黑名单（2026-11-30 七期新增）
                //
                // 实测（会话 94aba16d seq=24）：`error-tip__triangle.yh-popover__reference`
                // 被六期的 [class*="popover"] 误匹配成下拉浮层，导致 probe_options 在里面
                // 找不到选项，返回「已识别的浮层容器：error-tip__triangle...」，误导模型。
                // 那实际上是表单校验错误提示的三角形小图标。
                const POPUP_BLACKLIST = /error-tip|error_tip|validation|form-item__error|form__error|popover__reference|tooltip|message-box|notice|notification|toast|avatar|user-menu|nav-menu|sidebar/i;

                const push = (n) => {{
                    if (!n || seen.has(n)) return;
                    if (!isVisibleBox(n)) return;
                    // 自身 class 命中黑名单
                    const cls = typeof n.className === 'string' ? n.className : '';
                    if (POPUP_BLACKLIST.test(cls)) return;
                    // 祖先链检查（防止子元素 class 干净但父容器是 error-tip）
                    let anc = n.parentElement;
                    for (let d = 0; d < 3 && anc; d++) {{
                        const acls = typeof anc.className === 'string' ? anc.className : '';
                        if (POPUP_BLACKLIST.test(acls)) return;
                        anc = anc.parentElement;
                    }}
                    seen.add(n);
                    out.push(n);
                }};

                // 路 1：精确类名（向后兼容主流库，可信度高，不做内容过滤）
                const precise = ['.el-select-dropdown', '.ant-select-dropdown',
                                 '.el-popper', '.el-autocomplete-suggestion'];
                for (const ps of precise) {{
                    for (const p of document.querySelectorAll(ps)) push(p);
                }}

                // 路 2：通用类名语义（覆盖 yh-* 等自研库）
                // 七期：通用匹配的候选还需「看起来像选择列表」才收，否则容易误收气泡/提示
                const generic = ['[class*="select-dropdown"]', '[class*="select__dropdown"]',
                                 '[class*="dropdown-panel"]', '[class*="dropdown-menu"]',
                                 '[class*="popover"]', '[class*="popper"]',
                                 '[class*="suggestion"]', '[class*="options-panel"]'];
                const isSelectLikePopup = (n) => {{
                    try {{
                        return n.querySelector(
                            'li, option, [role="option"], [class*="dropdown__item"], '
                            + '[class*="dropdown-item"], [class*="select-item"], [class*="option"], [class*="item"]'
                        ) !== null;
                    }} catch (_) {{ return false; }}
                }};
                for (const gs of generic) {{
                    for (const p of document.querySelectorAll(gs)) {{
                        // 通用匹配要求内含选项类节点，避免把 error-tip/popover 气泡误收
                        if (!isSelectLikePopup(p)) continue;
                        push(p);
                    }}
                }}

                // 路 3：几何兜底——紧邻 trigger、含可点击子项、层级较高的容器
                if (out.length === 0) {{
                    let trigger = null;
                    try {{ trigger = findTarget("{sel}"); }} catch (_) {{ trigger = null; }}
                    if (trigger) {{
                        const tr = trigger.getBoundingClientRect();
                        const cands = document.querySelectorAll('div,ul');
                        for (const c of cands) {{
                            if (!isVisibleBox(c)) continue;
                            const cr = c.getBoundingClientRect();
                            // 垂直邻近：容器顶边在 trigger 底边 ±80px 内，或在 trigger 上方 ±80px
                            const below = Math.abs(cr.top - tr.bottom) <= 80;
                            const above = Math.abs(cr.bottom - tr.top) <= 80;
                            if (!below && !above) continue;
                            // 水平重叠：必须与 trigger 有横向交集
                            if (cr.right < tr.left || cr.left > tr.right) continue;
                            // 含至少 1 个有文本的叶子子项
                            const kids = c.querySelectorAll('li, [class*="item"], [role="option"]');
                            let hasText = false;
                            for (const k of kids) {{
                                if (normText(k.textContent)) {{ hasText = true; break; }}
                            }}
                            if (!hasText) continue;
                            push(c);
                        }}
                    }}
                }}
                return out;
            }};

            const collect = (root) => {{
                const out = [];
                if (!root) return out;
                const nodes = root.querySelectorAll(OPTION_SEL);
                for (const n of nodes) {{
                    try {{
                        if (!isOptionUsable(n)) continue;
                        const t = normText(n.innerText || n.textContent);
                        if (!t) continue;
                        out.push(t.slice(0, 40));
                    }} catch (_) {{}}
                }}
                // 去重（父容器与子 span 可能同文本）
                return Array.from(new Set(out));
            }};

            // 1. 查找可见的下拉浮层（通用三路识别）
            const visiblePopups = detectVisiblePopups();

            // 择优：优先取与触发元素垂直距离最近的那个浮层（当前展开的必然紧贴 trigger）
            let visiblePopup = null;
            if (visiblePopups.length === 1) {{
                visiblePopup = visiblePopups[0];
            }} else if (visiblePopups.length > 1) {{
                let trigger = null;
                try {{ trigger = findTarget("{sel}"); }} catch (_) {{ trigger = null; }}
                if (trigger) {{
                    const tr = trigger.getBoundingClientRect();
                    let bestDist = Infinity;
                    for (const p of visiblePopups) {{
                        try {{
                            const pr = p.getBoundingClientRect();
                            // 垂直距离：浮层顶边与 trigger 底边的绝对差
                            const d = Math.abs(pr.top - tr.bottom);
                            if (d < bestDist) {{ bestDist = d; visiblePopup = p; }}
                        }} catch (_) {{}}
                    }}
                }}
                if (!visiblePopup) {{
                    // 无 trigger 可用：退化为取面积最小者（当前展开的通常最贴合内容）
                    let minArea = Infinity;
                    for (const p of visiblePopups) {{
                        try {{
                            const pr = p.getBoundingClientRect();
                            const a = pr.width * pr.height;
                            if (a < minArea) {{ minArea = a; visiblePopup = p; }}
                        }} catch (_) {{}}
                    }}
                }}
            }}

            // 2. 统计选项
            let opts = collect(visiblePopup);
            let source = visiblePopup ? 'popup' : 'none';

            // 3. 若浮层未出现，退而在目标容器自身范围内找（适配内联列表）
            if (opts.length === 0) {{
                const el = findTarget("{sel}");
                if (el) {{
                    const inEl = collect(el);
                    if (inEl.length > 0) {{
                        opts = inEl;
                        source = 'container';
                    }}
                }}
            }}

            // 3.5 宽松回退（2026-11-30 四期新增 / 六期重构）
            //
            // 场景：popup_open 为 true 但 collect 返回 0。说明浮层找到了，
            // 但内部选项因虚拟滚动/transform 定位等原因不符合严格判定。
            //
            // 2026-11-30 六期**关键重构**（会话 fd48b5d9 seq=44 实测定案）：
            // 旧实现用 `document.querySelectorAll(OPTION_SEL)` **全文档扫描**，
            // 而左侧导航菜单的每一项都是 `<li>`，必然被扫进来 —— 实测返回了
            // 「消息通知/公告/首页/用户档案管理/医疗事务管理...」共 20 项无关内容。
            // 五期加的黑名单匹配的是节点自身 class，但菜单项 class 可能只是
            // `menu-title`/`text`，黑名单失效。
            //
            // 结论：**全文档扫描这个设计本身就是错的**。正确的宽松采集应该是
            // 「在已识别浮层**内部**放宽可见性」，而不是「跳出浮层扫全文档」。
            // 现改为限定 `visiblePopup.querySelectorAll`，从根上杜绝扫到浮层外的元素。
            const isDatePanelContext = (() => {{
                const DP = ['.yh-date-picker', '.yh-time-picker', '.yh-picker-panel',
                            '[class*="date-picker"]', '[class*="time-picker"]', '[class*="picker-panel"]'];
                for (const s of DP) {{
                    for (const n of document.querySelectorAll(s)) {{
                        if (isVisibleBox(n)) return true;
                    }}
                }}
                return false;
            }})();

            let popupClassHint = '';
            // 七期：记录找到的浮层是否为「选择列表」类型，用于区分「不是下拉」与「下拉为空」
            let popupIsSelectLike = false;
            if (opts.length === 0 && visiblePopup && !isDatePanelContext) {{
                const loose = [];
                // 关键：限定在浮层容器内部，绝不扫全文档
                for (const n of visiblePopup.querySelectorAll(OPTION_SEL)) {{
                    try {{
                        if (!n.isConnected) continue;
                        const t = normText(n.innerText || n.textContent);
                        if (!t || t.length > 60) continue;
                        // 只排除 display:none 这一种确定隐藏（虚拟滚动通常不是 display:none）
                        const st = window.getComputedStyle(n);
                        if (st.display === 'none') continue;
                        loose.push(t.slice(0, 40));
                    }} catch (_) {{}}
                }}
                if (loose.length > 0) {{
                    opts = Array.from(new Set(loose)).slice(0, 20);
                    source = 'popup_loose';
                }} else {{
                    // 浮层内也没有选项节点：判断它到底是不是选择列表
                    try {{
                        popupIsSelectLike = visiblePopup.querySelector(
                            'li, option, [role="option"], [class*="dropdown__item"], '
                            + '[class*="dropdown-item"], [class*="select-item"], [class*="option"]'
                        ) !== null;
                        const c = typeof visiblePopup.className === 'string'
                            ? visiblePopup.className.trim().split(/\s+/).slice(0, 2).join('.')
                            : '';
                        popupClassHint = c;
                    }} catch (_) {{}}
                }}
            }}

            // 4. 判断是否存在"空数据"提示文案
            let emptyHint = '';
            const emptySelectors = ['.el-select-dropdown__empty', '.ant-select-item-empty', '.el-empty__description', '.el-table__empty-text'];
            for (const es of emptySelectors) {{
                for (const n of document.querySelectorAll(es)) {{
                    try {{
                        const r = n.getBoundingClientRect();
                        if (r.width > 0 && r.height > 0) {{
                            const t = (n.innerText || n.textContent || '').trim();
                            if (t) {{ emptyHint = t.slice(0, 40); break; }}
                        }}
                    }} catch (_) {{}}
                }}
                if (emptyHint) break;
            }}

            // 5. 是否处于加载中（避免把"还在加载"误判成"空数据"）
            let loading = false;
            for (const ls of ['.el-loading-mask', '.el-loading-spinner', '.ant-spin-spinning']) {{
                for (const n of document.querySelectorAll(ls)) {{
                    try {{
                        const r = n.getBoundingClientRect();
                        const st = window.getComputedStyle(n);
                        if (r.width > 0 && r.height > 0 && st.display !== 'none' && st.visibility !== 'hidden') {{
                            loading = true; break;
                        }}
                    }} catch (_) {{}}
                }}
                if (loading) break;
            }}

            return {{
                success: true,
                popup_open: !!visiblePopup,
                popup_count: visiblePopups.length,
                source: source,
                option_count: opts.length,
                samples: opts.slice(0, 10),
                empty_hint: emptyHint || null,
                loading: loading,
                popup_class: popupClassHint || null,
                popup_is_select_like: popupIsSelectLike
            }};
        }})()"#,
        find = FIND_TARGET_JS,
        sel = sel
    )
}

/// 探测当前界面结构（弹窗 / 表单项 / 按钮可点击性 / 提示消息）
///
/// 背景（2026-11-24 实测）：Agent 反复点不到保存按钮、也不知道点击后发生了什么，
/// 只能靠截图。本探针让它一次调用看清「当前界面上有什么、哪个按钮能点、被谁挡住」。
///
/// 设计要点：
/// - 全部用**通用 class 匹配**（[class*="dialog"] 等），不绑定 el-/ant-/yh- 任一 UI 库
/// - 按钮用 elementFromPoint 检测是否被遮挡，直接告诉 Agent 能不能点
/// - label 从 form-item / label / aria-label 多路推断
pub fn build_probe_page_script() -> String {
    format!(
        r#"(() => {{
            {find}
            const desc = (n) => n ? (n.tagName.toLowerCase() + (typeof n.className === 'string' && n.className
                ? '.' + n.className.trim().split(/\s+/)[0] : '')) : null;
            const txt = (n, len) => ((n && (n.innerText || n.textContent)) || '').trim().replace(/\s+/g, ' ').slice(0, len || 40);
            const isVisible = (n) => {{
                try {{
                    const r = n.getBoundingClientRect();
                    if (!(r.width > 0 && r.height > 0)) return false;
                    const st = window.getComputedStyle(n);
                    return st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0';
                }} catch (_) {{ return false; }}
            }};

            // ============ 1. 可见弹窗 / 遮罩（通用 class 匹配） ============
            const overlaySel = '[class*="dialog"],[class*="modal"],[class*="drawer"],[class*="overlay"],[role="dialog"]';
            const overlays = [];
            for (const n of document.querySelectorAll(overlaySel)) {{
                if (!isVisible(n)) continue;
                const r = n.getBoundingClientRect();
                // 只登记有实际尺寸的容器，避免把一堆无高度包装层都列出来
                if (r.width < 80 || r.height < 40) continue;
                const cls = typeof n.className === 'string' ? n.className.trim().split(/\s+/)[0] : '';
                const item = {{
                    selector: 'div.' + cls,
                    size: Math.round(r.width) + 'x' + Math.round(r.height),
                    title: txt(n.querySelector('[class*="title"],[class*="header"]'), 30) || null
                }};
                if (!overlays.some(o => o.selector === item.selector)) overlays.push(item);
                if (overlays.length >= 6) break;
            }}

            // ============ 2. 表单项（含 label 推断 + 归属分组） ============
            //
            // 2026-12-01 十八期新增（scope 归属）：实测定案（会话 38af3e9e）
            // 弹窗打开时，probe_page 把弹窗外的查询条件与弹窗内的表单字段混在一个列表里：
            //   `<input> 标签「开始日期」    ⚠️被 div.yh-dialog__wrapper 遮挡`   ← 弹窗外
            //   `<input> 标签「结束日期」    ⚠️被 div.yh-dialog__header 遮挡`    ← 弹窗外
            //   `<input> 标签「请选择开始时间」                                    ← 弹窗内
            //   `<input> 标签「请选择结束时间」                                    ← 弹窗内
            // 名称高度相似，模型按「开始」模糊匹配时极易挑中弹窗外那两个 → 表现为「点到外部时间条件」。
            //
            // 修复：为每个表单项计算 scope（dialog / outside / page），由渲染层分组输出，
            // 弹窗外的排到后面并明确标注不可操作，从源头降低误选概率。
            const ACTIVE_DIALOG_SEL = '.yh-dialog,.el-dialog,.ant-modal,[role="dialog"]';
            let activeDialog = null;
            try {{
                let bestArea = -1;
                for (const n of document.querySelectorAll(ACTIVE_DIALOG_SEL)) {{
                    if (!isVisible(n)) continue;
                    const rr = n.getBoundingClientRect();
                    if (rr.width < 120 || rr.height < 80) continue;   // 过滤碎片/包装层
                    const area = rr.width * rr.height;
                    if (area > bestArea) {{ bestArea = area; activeDialog = n; }}
                }}
            }} catch (_) {{}}

            const fieldSel = 'input:not([type=hidden]),textarea,select,[contenteditable="true"]';
            const forms = [];
            for (const n of document.querySelectorAll(fieldSel)) {{
                if (!isVisible(n)) continue;
                // label 多路推断
                let label = n.getAttribute('aria-label') || n.getAttribute('placeholder') || '';
                if (!label) {{
                    const box = n.closest('[class*="form-item"],[class*="formItem"],.form-group,label,tr');
                    if (box) {{
                        const lb = box.querySelector('[class*="label"],[class*="title"],label');
                        if (lb) label = txt(lb, 30);
                    }}
                }}
                const r = n.getBoundingClientRect();
                const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);

                // 归属判定：有活动弹窗时区分「弹窗内」与「弹窗外」
                let scope = 'page';
                if (activeDialog) {{
                    try {{
                        // 同时考虑 teleport 浮层（下拉/日期面板）——它们不属于弹窗，但属于当前交互上下文
                        const inPickerPanel = !!(n.closest && n.closest(
                            '.yh-picker-panel,.yh-date-picker,.yh-time-picker,[class*="picker-panel"],[class*="date-picker"]'));
                        if (activeDialog.contains(n)) scope = 'dialog';
                        else if (inPickerPanel) scope = 'popup';
                        else scope = 'outside';
                    }} catch (_) {{ scope = 'page'; }}
                }}

                forms.push({{
                    tag: n.tagName.toLowerCase(),
                    type: n.getAttribute('type') || null,
                    placeholder: n.getAttribute('placeholder') || null,
                    label: label || null,
                    value: (n.value !== undefined && n.value !== null) ? String(n.value).slice(0, 40) : null,
                    disabled: !!(n.disabled || n.readOnly),
                    clickable: !!(hit && (hit === n || n.contains(hit))),
                    blocked_by: (hit && !(hit === n || n.contains(hit))) ? desc(hit) : null,
                    scope: scope
                }});
                if (forms.length >= 40) break;
            }}
            // 排序：弹窗内 > 浮层内 > 页面级 > 弹窗外，让模型优先看到可操作的字段
            try {{
                // 注意：rank 里 dialog 的值是 0，不能用 `|| 9` 兜底 —— `0 || 9` 会得到 9，
                // 导致「弹窗内」被排到最后（0 是 falsy）。必须用显式 undefined 判断。
                const rank = {{ dialog: 0, popup: 1, page: 2, outside: 3 }};
                const rankOf = (s) => (rank[s] === undefined ? 9 : rank[s]);
                forms.sort((a, b) => rankOf(a.scope) - rankOf(b.scope));
            }} catch (_) {{}}

            // ============ 3. 按钮可点击性 ============
            const btnSel = 'button,[role="button"],[class*="btn"],[class*="button"]';
            const buttons = [];
            for (const n of document.querySelectorAll(btnSel)) {{
                if (!isVisible(n)) continue;
                const t = txt(n, 20);
                if (!t) continue;
                const r = n.getBoundingClientRect();
                // 取按钮中心点，看最顶层命中的是不是它自己（或其后代）
                const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
                const selfHit = !!(hit && (hit === n || n.contains(hit)));
                // 2026-11-30 十三期修正（P1-3 遮挡降噪）：
                // 旧实现把「命中祖先」也算成遮挡（selfHit 为 false）。
                // 实测（会话 6e9127f0）弹窗内 10+ 个按钮全部报「被 div.yh-dialog__wrapper 遮挡」，
                // 而 wrapper 恰恰是这些按钮的**祖先容器**，属正常层级，不是遮挡层。
                // 真正的遮挡是互不包含的第三方元素（如 v-modal 遮罩）。
                const ancestorHit = !!(hit && hit !== n && !n.contains(hit) && hit.contains(n));
                const item = {{
                    text: t,
                    disabled: !!(n.disabled || n.getAttribute('aria-disabled') === 'true'),
                    clickable: selfHit || ancestorHit,
                    blocked_by: (selfHit || ancestorHit) ? null : desc(hit)
                }};
                // 去重（同一文字只留一个）
                if (!buttons.some(b => b.text === item.text)) buttons.push(item);
                if (buttons.length >= 30) break;
            }}

            // ============ 3.5 卡片类可点击容器（2026-11-30 新增） ============
            //
            // 动机：与 EXTRACT_TREE_SCRIPT 的卡片采集保持一致，让 probe_page 的自检视图
            // 也能看到卡片类容器。真正给 Agent 下发 ref 的是 EXTRACT_TREE_SCRIPT，
            // 本段仅用于 probe_page 的结构诊断输出。
            //
            // 严格过滤（防清单膨胀）：可见 + 有自身文本 + 语义叶子 + 面积门槛 + 上限 15。
            const cardSel = '[class*="card"],[class*="item"],[class*="cell"],[class*="tile"],'
                + '[onclick],[role="option"],[role="listitem"],[role="menuitem"]';
            const cards = [];
            const seenCardEls = new Set();
            const btnTexts = new Set(buttons.map(b => b.text));
            for (const n of document.querySelectorAll(cardSel)) {{
                if (cards.length >= 15) break;
                if (seenCardEls.has(n)) continue;
                if (!isVisible(n)) continue;
                const t = txt(n, 40);
                if (!t || t.length < 2) continue;
                if (btnTexts.has(txt(n, 20))) continue;
                let hasChildSameText = false;
                for (const c of n.children) {{
                    if (txt(c, 2000) === txt(n, 2000)) {{ hasChildSameText = true; break; }}
                }}
                if (hasChildSameText) continue;
                const r = n.getBoundingClientRect();
                if (r.width * r.height < 400) continue;
                const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
                const selfHit = !!(hit && (hit === n || n.contains(hit)));
                cards.push({{
                    text: t,
                    cls: (typeof n.className === 'string' ? n.className.trim().split(/\s+/)[0] : null),
                    size: Math.round(r.width) + 'x' + Math.round(r.height),
                    clickable: selfHit || !!(hit && hit !== n && !n.contains(hit) && hit.contains(n)),
                    blocked_by: (selfHit || !!(hit && hit !== n && !n.contains(hit) && hit.contains(n)))
                        ? null : desc(hit),
                    _el: n
                }});
                seenCardEls.add(n);
            }}

            // ============ 3.6 几何兜底：可点击容器枚举（2026-11-30 新增） ============
            //
            // 动机（实测定案）：会话 1809eca2 的机构选择页，probe_page 只返回 1 个 input，
            // 零个机构卡片。模型只能截图 → 视觉模型认出「第一张是保山市」→ 按视觉顺序点，
            // 而用户说的「第一个」是列表顺序 → 选错。
            //
            // 根因：卡片类名可能是 org-box / unit-name 等非标准词，3.5 段的 class 正则会漏。
            // 本段用几何 + 可点击性兜底，确保「视觉上是卡片」的元素一定被枚举出来，
            // 让模型能按真实列表顺序判断「第一个」，不再依赖视觉猜测。
            if (cards.length === 0) {{
                const bw = window.innerWidth || 1440;
                const bh = window.innerHeight || 960;
                const seen = new Set();
                let scanned = 0;
                for (const n of document.querySelectorAll('div,li,section,article')) {{
                    if (cards.length >= 15 || scanned >= 300) break;
                    scanned++;
                    if (seen.has(n)) continue;
                    if (!isVisible(n)) continue;
                    const t = txt(n, 60);
                    if (!t || t.length < 2) continue;
                    // 语义叶子：子元素无相同文本，避免把整页容器算成卡片
                    let childSame = false;
                    for (const c of n.children) {{
                        if (txt(c, 2000) === txt(n, 2000)) {{ childSame = true; break; }}
                    }}
                    if (childSame) continue;
                    const r = n.getBoundingClientRect();
                    // 必须在视口内
                    if (r.bottom < 0 || r.right < 0 || r.top > bh || r.left > bw) continue;
                    // 面积门槛：排除装饰性小元素
                    if (r.width * r.height < 800) continue;
                    // 关键：中心点命中自身或后代，证明它确实可点击且未被遮挡
                    const hit = document.elementFromPoint(
                        Math.max(0, Math.min(bw - 1, r.left + r.width / 2)),
                        Math.max(0, Math.min(bh - 1, r.top + r.height / 2))
                    );
                    if (!(hit && (hit === n || n.contains(hit)))) continue;
                    cards.push({{
                        text: t,
                        cls: (typeof n.className === 'string' && n.className
                            ? n.className.trim().split(/\s+/)[0] : null),
                        size: Math.round(r.width) + 'x' + Math.round(r.height),
                        clickable: true,
                        blocked_by: null,
                        _el: n
                    }});
                    seen.add(n);
                }}
            }}

            // ============ 3.65 容器陷阱黑名单（2026-11-30 十二期新增，P0-2） ============
            //
            // 实测定案（会话 266a61fe seq=18）：机构选择页 probe_page 把
            //   #1 = .bs-angency-wrapper (1440x960) —— **整个视口容器**
            //   #4 = .yh-row (1220x260)           —— 四张机构卡片的行容器
            // 都列成了「可点击卡片」。而 CDP 真实鼠标事件落在**元素几何中心**：
            // 1440x960 的中心就是视口正中，而四张机构卡片水平居中排布
            // → 点 #1 实际命中第 3 张「保山市卫生健康委员会」
            // → 这就是「让它选第一个机构，结果选了第三个」的物理根因。
            //
            // 判定规则（命中任一即剔除）：
            //   A. 面积占视口 > 55% 且自身无 cursor:pointer 且内部可交互子元素 >= 3（纯布局包裹层）
            //   B. 面积占视口 > 85%（无论什么样式，都太大了，点其中心必然不可控）
            //   C. 内部存在 >= 2 个「已入选卡片」且自身无 cursor:pointer（行容器，点中心即点中间那张）
            if (cards.length > 0) {{
                const vw = window.innerWidth || 1440;
                const vh = window.innerHeight || 960;
                const vpArea = Math.max(1, vw * vh);
                const cardElSet = new Set(cards.map(c => c._el).filter(Boolean));
                const isContainerTrap = (c) => {{
                    const el = c._el;
                    if (!el) return false;
                    let r;
                    try {{ r = el.getBoundingClientRect(); }} catch (_) {{ return false; }}
                    const areaRatio = (r.width * r.height) / vpArea;
                    let pointer = '';
                    try {{ pointer = (window.getComputedStyle(el).cursor || '').toLowerCase(); }} catch (_) {{}}
                    const hasPointer = pointer === 'pointer';

                    // B. 绝对过大
                    if (areaRatio > 0.85) return true;
                    // A. 大包裹层 + 非指针 + 内部可交互子元素多
                    if (areaRatio > 0.55 && !hasPointer) {{
                        try {{
                            const inner = el.querySelectorAll(
                                'button,a,input,select,[onclick],[role="button"],[class*="btn"],[class*="button"],[class*="item"],[class*="card"]'
                            );
                            if (inner.length >= 3) return true;
                        }} catch (_) {{}}
                    }}
                    // C. 行容器：内部已包含 >= 2 个入选卡片，且自身不是指针
                    if (!hasPointer) {{
                        let innerCards = 0;
                        for (const other of cardElSet) {{
                            if (other === el) continue;
                            if (el.contains(other)) innerCards++;
                            if (innerCards >= 2) return true;
                        }}
                    }}
                    return false;
                }};
                const noTrap = cards.filter(c => !isContainerTrap(c));
                if (noTrap.length > 0 && noTrap.length !== cards.length) {{
                    cards.length = 0;
                    for (const c of noTrap) cards.push(c);
                }}
            }}

            // ============ 3.7 卡片去噪：优先保留未被遮挡项（2026-11-30 四期新增） ============
            //
            // 实测噪声（会话 8bc334cd seq=47/85）：弹窗内 probe_page 输出的 15 个卡片名额
            // 全被左侧菜单（.yh-tooltip「首页/用户档案管理/...」）占满，且全部被弹窗遮罩遮挡，
            // 真正有用的卡片被挤掉，白白消耗 token。
            //
            // 2026-11-30 五期补充：还要排除纯标签噪声。
            // 实测（会话 7106d478 seq=58）：出现 `#13 请假时间：.yh-form-item__label`、
            // `#14 科室：`、`#15 请假类型：` 这类纯 label 被计入卡片，同样浪费名额。
            if (cards.length > 0) {{
                const isLabelNoise = (c) => {{
                    const cls = (c.cls || '').toLowerCase();
                    const text = (c.text || '').trim();
                    // class 含 label / title 的纯标签
                    if (/label|__label|title|tooltip/.test(cls)) return true;
                    // 文本以冒号结尾（表单标签的典型特征）
                    if (/[：:]$/.test(text)) return true;
                    return false;
                }};
                const filtered = cards.filter(c => !isLabelNoise(c));
                if (filtered.length > 0) {{
                    cards.length = 0;
                    for (const c of filtered) cards.push(c);
                }}
                // 再优先保留可点击项
                //
                // 2026-11-30 十二期修正：旧实现按「面积降序」重排，会**打乱 DOM 顺序**，
                // 而下游文案承诺「按页面顺序，第一个即视觉第一张」。
                // 机构卡片大小一致时，面积排序退化为不稳定排序 → 顺序随机 → 「选第一个」失真。
                // 现改为**稳定分区**：只把可点击项提到前面，同组内保持原 DOM 顺序。
                const usable = cards.filter(c => c.clickable);
                if (usable.length > 0 && usable.length !== cards.length) {{
                    const blockedOnly = cards.filter(c => !c.clickable);
                    cards.length = 0;
                    for (const c of usable) cards.push(c);
                    for (const c of blockedOnly) cards.push(c);
                }}
            }}

            // ============ 3.8 卡片与操作按钮配对（2026-11-30 六期新增） ============
            //
            // 实测歧义（会话 fd48b5d9 seq=32）：机构选择页 probe_page 输出 12 个卡片，
            // 其中 #5「云南省...登录」.bs-angency-list / #6「登录」.login-tips 交替出现。
            // 模型无法判断「#6 的登录按钮属于哪个机构」，只能猜。
            //
            // 本段按 DOM 顺序把「长文本容器卡片」与其后紧邻的「短文本操作按钮」配对，
            // 输出成「机构 1：xxx → 登录按钮 #6」的形式，消除歧义。
            const pairings = [];
            if (cards.length >= 2) {{
                for (let i = 0; i < cards.length; i++) {{
                    const c = cards[i];
                    const ct = (c.text || '').trim();
                    // 长文本容器（>=8 字）视为「条目卡片」，短文本（<=6 字）视为「操作按钮」
                    if (ct.length < 8) continue;
                    // 向后找紧邻的短文本卡片
                    for (let j = i + 1; j < cards.length && j <= i + 2; j++) {{
                        const n = cards[j];
                        const nt = (n.text || '').trim();
                        if (nt.length >= 1 && nt.length <= 6) {{
                            pairings.push({{
                                item: ct.slice(0, 40),
                                item_index: i + 1,
                                item_cls: c.cls || '',
                                action: nt,
                                action_index: j + 1,
                                action_cls: n.cls || ''
                            }});
                            break;
                        }}
                    }}
                }}
                // 2026-11-30 十二期新增（P1-4）：共用按钮检测
                //
                // 实测缺陷（会话 266a61fe seq=18）：容器被当成条目时，
                //   「条目 1」(.yh-row 四卡片行) 与「条目 2」(.bs-angency-list 单卡片)
                //   都映射到同一个「登录按钮 #6」→ 语义链条崩坏，按条目 2 去点会点到第一张卡。
                // 3.65 段已把容器剔除，此处再加一道保险：同一按钮被多条条目引用时打标告警。
                const actionUse = {{}};
                for (const p of pairings) {{
                    actionUse[p.action_index] = (actionUse[p.action_index] || 0) + 1;
                }}
                for (const p of pairings) {{
                    p.shared_action = (actionUse[p.action_index] || 0) > 1;
                }}
            }}

            // ============ 3.9 卡片编号落地：写属性 + 全局快照（2026-11-30 十二期新增，P0-1） ============
            //
            // 让下游输出的 `#N` 成为**真实可用 target**，而不再只是展示序号。
            //   - 给每个入选元素写 data-harness-card-idx="N"（1-based），供 findTarget 属性直查
            //   - 同步维护 window.__harness_card_list 快照，供 DOM 重渲染后按 ref / text+cls 回查
            //   - 对外输出前剥掉内部字段 _el（DOM 引用无法 JSON 序列化）
            try {{
                const snapshot = [];
                for (let k = 0; k < cards.length; k++) {{
                    const c = cards[k];
                    const el = c._el || null;
                    if (el && el.setAttribute) {{
                        try {{ el.setAttribute('data-harness-card-idx', String(k + 1)); }} catch (_) {{}}
                    }}
                    snapshot.push({{
                        ref: (el && el.getAttribute) ? (el.getAttribute('data-harness-ref') || null) : null,
                        text: String(c.text || '').slice(0, 60),
                        cls: c.cls || null
                    }});
                }}
                window.__harness_card_list = snapshot;
            }} catch (_) {{}}
            for (const c of cards) {{ try {{ delete c._el; }} catch (_) {{}} }}

            // ============ 3.95 机构选择页专用识别（2026-11-30 十二期新增，P1-5） ============
            //
            // 动机（会话 266a61fe 实测定案）：用户在 login 页说「登录后选择第一个机构」，
            // 模型要在 12 个卡片里自己推断哪 4 个是真机构、哪个按钮属于哪个机构，
            // 推断错了就选错。这里直接按 DOM 特征识别「多机构选择页」，
            // 输出「机构名 → 推荐 target」对照表，让模型零推断。
            let orgPage = null;
            try {{
                const hasOrgSearch = !!document.querySelector('input[placeholder*="机构"],input[placeholder*="单位"]');
                // 机构卡片候选：文本里含「卫生健康/医院/中心/委员」等机构特征词，且是叶子
                const orgWord = /(卫生健康|卫生|医院|人民政府|委员会|中心|集团|学校|大学|公司|局)/;
                const orgCards = [];
                for (const n of document.querySelectorAll('div,li,section,article')) {{
                    if (orgCards.length >= 20) break;
                    if (!isVisible(n)) continue;
                    const t = txt(n, 80);
                    if (!t || t.length < 4 || t.length > 60) continue;
                    if (!orgWord.test(t)) continue;
                    // 聚合容器排除：文本里出现 >=2 个机构后缀 → 它是「多机构行容器」而非单张卡片
                    // （实测定案：`.yh-row` 的文本含「云南省...扬州市...保山市...昆明市...」四个机构名）
                    const suffixHits = (t.match(/委员会|医院|卫健委|人民政府|中心|集团|学校|大学|公司|分局|管理局/g) || []).length;
                    if (suffixHits >= 2) continue;
                    const r = n.getBoundingClientRect();
                    if (r.width * r.height < 800) continue;
                    // 排除「登录」「确定」这类按钮文字被当成机构
                    const cleaned = t.replace(/\s*登录\s*$/, '').trim();
                    if (cleaned.length < 4) continue;
                    // 排除被同文本祖先重复收录（只保留最内层，文本相同则跳过祖先）
                    let innerSame = false;
                    for (const c of n.children) {{
                        const ctxt = txt(c, 2000).replace(/\s*登录\s*$/, '').trim();
                        if (ctxt === cleaned) {{ innerSame = true; break; }}
                    }}
                    if (innerSame) continue;
                    // 父级面积检查：父元素若是「整页级容器」且自身文本包含本机构名，
                    // 说明当前元素只是容器内的一个小片段，不是机构卡片本身。
                    // 真正的机构卡片，其父级要么是布局行（文本含多个机构，已被上面剔除），
                    // 要么面积与本卡片同量级。这里用「父面积 > 4 倍本卡片面积」作为容器判据。
                    try {{
                        const pe = n.parentElement;
                        if (pe) {{
                            const pr = pe.getBoundingClientRect();
                            if (pr.width * pr.height > r.width * r.height * 4) continue;
                        }}
                    }} catch (_) {{}}
                    const ref = n.getAttribute('data-harness-ref') || null;
                    const firstCls = (typeof n.className === 'string' && n.className)
                        ? n.className.trim().split(/\s+/)[0] : null;
                    if (orgCards.some(o => o.name === cleaned)) continue;

                    // ===== 卡片内登录按钮（2026-11-30 十七期新增）=====
                    //
                    // 实测定案（会话 cbd5e6e1）：推荐 target 输出的是裸 `:has-text('机构名')`，
                    // 而该文本同时存在于卡片与其父级行容器中，findTarget 最终选中 `.yh-row`
                    // （1220x260，含 4 张卡片）→ 点其中心 (720,423) 落到第三张「保山市」。
                    //
                    // 修复思路：直接给出「卡片内部登录按钮」的带作用域选择器，
                    // 让 findTarget 无需在多个同文本候选人之间猜测。
                    let loginBtnSel = null;
                    let loginBtnRef = null;
                    try {{
                        const btnCands = n.querySelectorAll('.login-tips,button,a,[role="button"]');
                        for (const b of btnCands) {{
                            const bt = txt(b, 20);
                            if (!bt) continue;
                            if (!/登录|进入|选择/.test(bt)) continue;
                            const br = b.getBoundingClientRect();
                            if (!(br.width > 0 && br.height > 0)) continue;
                            const bCls = (typeof b.className === 'string' && b.className)
                                ? b.className.trim().split(/\s+/)[0] : null;
                            loginBtnRef = b.getAttribute('data-harness-ref') || null;
                            if (bCls) {{
                                // 用 firstCls + 文本双重限定，避免命中其它机构的同名按钮
                                loginBtnSel = '.' + bCls + ":has-text('" + bt.slice(0, 10) + "')";
                            }}
                            break;
                        }}
                    }} catch (_) {{}}

                    orgCards.push({{
                        name: cleaned.slice(0, 40),
                        ref: ref,
                        cls: firstCls,
                        login_btn_sel: loginBtnSel,
                        login_btn_ref: loginBtnRef,
                        size: Math.round(r.width) + 'x' + Math.round(r.height)
                    }});
                }}
                if (hasOrgSearch && orgCards.length >= 2) {{
                    orgPage = {{ detected: true, search_input: true, orgs: orgCards }};
                }}
            }} catch (_) {{}}

            // ============ 3.97 日期/时间控件识别（2026-11-30 十三期新增，P0-2） ============
            //
            // 动机（会话 6e9127f0 实测定案）：模型在日期控件上连续试探 18 轮、耗尽整轮上下文，
            // 而 set_datetime 一次都没被调用 —— 尽管 schema 描述里已明确写过要用它。
            // 根因是「能力不可发现」：模型看到的是一个普通 input，不知道它只能用面板设置。
            //
            // 这里在 probe_page 里主动识别并点名，把「该用 set_datetime」直接推到模型眼前。
            const datePickers = [];
            try {{
                const dateWordRe = /日期|时间|date|time|开始|结束/i;
                const seenDp = new Set();
                for (const n of document.querySelectorAll('input')) {{
                    if (datePickers.length >= 12) break;
                    if (!isVisible(n)) continue;
                    if (seenDp.has(n)) continue;
                    const ph = n.getAttribute('placeholder') || '';
                    const cls = (typeof n.className === 'string' ? n.className : '');
                    const inPicker = !!(n.closest && n.closest(
                        '.yh-date-picker,.yh-picker-panel,.yh-time-picker,[class*="date-picker"],[class*="picker-panel"]'));
                    // 判定：处于 picker 容器内，或 placeholder 有日期时间语义且是只读/指针样式
                    let looksDate = inPicker;
                    if (!looksDate && dateWordRe.test(ph)) {{
                        try {{
                            const st = window.getComputedStyle(n);
                            const cursor = (st.cursor || '').toLowerCase();
                            looksDate = n.readOnly || cursor === 'pointer';
                        }} catch (_) {{ looksDate = n.readOnly; }}
                    }}
                    if (!looksDate) continue;
                    // 面板内部的「选择日期/选择时间」小输入框不算主控件，避免噪音
                    if (/^选择日期$|^选择时间$/.test(ph.trim())) continue;
                    seenDp.add(n);
                    const ref = n.getAttribute('data-harness-ref') || null;
                    datePickers.push({{
                        placeholder: ph || null,
                        ref: ref,
                        readonly: !!n.readOnly,
                        value: (n.value !== undefined && n.value !== null) ? String(n.value).slice(0, 40) : null,
                        cls: cls.trim().split(/\s+/)[0] || null
                    }});
                }}
            }} catch (_) {{}}

            // ============ 4. 提示消息 / 空态 ============
            const notices = [];
            const noticeSel = '[class*="message"],[class*="alert"],[class*="notify"],[class*="toast"],'
                + '[class*="empty"],[role="alert"]';
            for (const n of document.querySelectorAll(noticeSel)) {{
                if (!isVisible(n)) continue;
                const t = txt(n, 80);
                if (!t || t.length < 2) continue;
                const cls = typeof n.className === 'string' ? n.className : '';
                const tag = /empty/i.test(cls) ? '[空数据] ' : (/loading|spin/i.test(cls) ? '[加载中] ' : '[提示] ');
                const line = tag + t;
                if (!notices.includes(line)) notices.push(line);
                if (notices.length >= 10) break;
            }}

            return {{
                success: true,
                url: location.href,
                overlays: overlays,
                forms: forms,
                cards: cards,
                pairings: pairings,
                org_page: orgPage,
                date_pickers: datePickers,
                buttons: buttons,
                notices: notices
            }};
        }})()"#,
        find = FIND_TARGET_JS
    )
}

/// 日期/时间选择器面板的统一识别与操作脚本集合（2026-11-30 五期新增）
///
/// 背景（会话 7106d478 实测定案）：日期控件与下拉框是**两类完全不同的控件**。
/// - 下拉框是「选择题」：列出选项让模型选，probe_options 天然适配
/// - 日期时间是「填空题 + 弹层」：年月日时分多级 + 确定/取消，probe_options 完全不适配
///
/// 实测四个缺陷：
/// 1. 模型猜 `.yh-picker-panel__footer` 类名失败（实际无此 class，但「确定」按钮存在）
/// 2. 面板遮挡请假类型/原因字段，不关面板无法操作
/// 3. `:has-text('确定')` 匹配到多个「确定」，点错 → 面板没关 → 后续保存 CLICK_BLOCKED
/// 4. fill 写入 08:00 被组件丢弃，回退为当前系统时间 14:08:23
///
/// 本脚本提供三个能力：识别面板、精确定位确认按钮、验证面板已关闭。

/// 识别当前是否有可见的日期/时间选择器面板
pub fn build_picker_probe_script() -> String {
    r#"(() => {
        const PANEL_SEL = [
            '.yh-picker-panel', '.yh-date-picker', '.yh-time-picker',
            '[class*="picker-panel"]', '[class*="date-picker"]', '[class*="time-picker"]',
            '.el-picker-panel', '.el-date-picker', '.el-time-picker',
            '.ant-picker-panel', '.ant-picker-dropdown'
        ].join(',');

        const visible = (n) => {
            try {
                const r = n.getBoundingClientRect();
                if (!(r.width > 0 && r.height > 0)) return false;
                const st = window.getComputedStyle(n);
                if (st.display === 'none' || st.visibility === 'hidden') return false;
                if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                return true;
            } catch (_) { return false; }
        };

        const panels = [];
        for (const p of document.querySelectorAll(PANEL_SEL)) {
            if (!visible(p)) continue;
            const cls = typeof p.className === 'string'
                ? p.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
                : '';
            panels.push({
                tag: p.tagName.toLowerCase(),
                cls: cls,
                // 面板内是否有日期输入 / 时间输入 / 确定按钮
                has_date_input: !!p.querySelector('input[placeholder*="日期"], input[placeholder*="date"]'),
                has_time_input: !!p.querySelector('input[placeholder*="时间"], input[placeholder*="time"]'),
                has_confirm: Array.from(p.querySelectorAll('button')).some(b => {
                    const t = (b.innerText || b.textContent || '').trim();
                    return t === '确定' || t === '确认' || t.toUpperCase() === 'OK';
                })
            });
        }

        return {
            panel_open: panels.length > 0,
            panel_count: panels.length,
            panels: panels
        };
    })()"#.to_string()
}

/// 在**可见的日期面板内部**精确查找确认按钮并返回其定位信息。
///
/// 关键设计：绝不使用全局 `:has-text('确定')` —— 页面上常有多个「确定」
///（弹窗底部、日期面板底部、确认对话框），全局匹配必然点错。
pub fn build_picker_confirm_script() -> String {
    r#"(() => {
        const PANEL_SEL = [
            '.yh-picker-panel', '.yh-date-picker', '.yh-time-picker',
            '[class*="picker-panel"]', '[class*="date-picker"]', '[class*="time-picker"]',
            '.el-picker-panel', '.el-date-picker', '.el-time-picker',
            '.ant-picker-panel', '.ant-picker-dropdown'
        ].join(',');

        const visible = (n) => {
            try {
                const r = n.getBoundingClientRect();
                if (!(r.width > 0 && r.height > 0)) return false;
                const st = window.getComputedStyle(n);
                if (st.display === 'none' || st.visibility === 'hidden') return false;
                if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                return true;
            } catch (_) { return false; }
        };

        // 只在可见面板内部找按钮
        for (const p of document.querySelectorAll(PANEL_SEL)) {
            if (!visible(p)) continue;
            for (const b of p.querySelectorAll('button')) {
                if (!visible(b)) continue;
                const t = (b.innerText || b.textContent || '').trim();
                if (t === '确定' || t === '确认' || t.toUpperCase() === 'OK') {
                    // 挂 ref，便于 Rust 侧复用现有真实点击通路
                    const btn = b;
                    let rid = null;
                    try {
                        if (typeof window.__harness_mint_ref === 'function') rid = window.__harness_mint_ref(btn);
                    } catch (_) {}
                    const r = btn.getBoundingClientRect();
                    return {
                        found: true,
                        text: t,
                        ref: rid,
                        x: r.left + r.width / 2,
                        y: r.top + r.height / 2
                    };
                }
            }
        }
        return { found: false, reason: 'no_visible_panel_confirm_button' };
    })()"#.to_string()
}

/// 验证日期面板是否已关闭（用于「关闭后必须确认」的语义）
pub fn build_picker_closed_check_script() -> String {
    r#"(() => {
        const PANEL_SEL = [
            '.yh-picker-panel', '.yh-date-picker', '.yh-time-picker',
            '[class*="picker-panel"]', '[class*="date-picker"]', '[class*="time-picker"]',
            '.el-picker-panel', '.el-date-picker', '.el-time-picker',
            '.ant-picker-panel', '.ant-picker-dropdown'
        ].join(',');

        const visible = (n) => {
            try {
                const r = n.getBoundingClientRect();
                if (!(r.width > 0 && r.height > 0)) return false;
                const st = window.getComputedStyle(n);
                if (st.display === 'none' || st.visibility === 'hidden') return false;
                if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                return true;
            } catch (_) { return false; }
        };

        for (const p of document.querySelectorAll(PANEL_SEL)) {
            if (visible(p)) return { closed: false };
        }
        return { closed: true };
    })()"#.to_string()
}

/// 读取指定输入框的当前 value（用于 set_datetime 完成后回读实际生效值）
pub fn build_read_input_value_script(target: &str) -> String {
    let sel = target.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    format!(
        r#"(() => {{
            {find}
            const el = findTarget("{sel}");
            if (!el) return {{ found: false, value: null }};
            return {{ found: true, value: el.value !== undefined && el.value !== null ? String(el.value) : '' }};
        }})()"#,
        find = FIND_TARGET_JS,
        sel = sel
    )
}

/// 面板内部诊断脚本（2026-11-30 八期新增）
///
/// set_datetime 失败时调用，读出「面板内日期/时间输入框的实际值」，
/// 用于判断是「值没填进去」还是「填进去了但被组件回写覆盖」。
pub fn build_picker_diagnose_script() -> String {
    r#"(() => {
        const PANEL_SEL = [
            '.yh-picker-panel', '.yh-date-picker', '.yh-time-picker',
            '[class*="picker-panel"]', '[class*="date-picker"]', '[class*="time-picker"]',
            '.el-picker-panel', '.el-date-picker', '.el-time-picker',
            '.ant-picker-panel', '.ant-picker-dropdown'
        ].join(',');

        const visible = (n) => {
            try {
                const r = n.getBoundingClientRect();
                if (!(r.width > 0 && r.height > 0)) return false;
                const st = window.getComputedStyle(n);
                return st.display !== 'none' && st.visibility !== 'hidden'
                    && st.opacity !== '0' && parseFloat(st.opacity) !== 0;
            } catch (_) { return false; }
        };

        let panelVisible = false;
        let panelCls = '';
        for (const p of document.querySelectorAll(PANEL_SEL)) {
            if (visible(p)) {
                panelVisible = true;
                panelCls = typeof p.className === 'string'
                    ? p.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
                break;
            }
        }

        const grab = (kw) => {
            for (const el of document.querySelectorAll('input')) {
                const ph = el.getAttribute('placeholder') || '';
                if (ph.indexOf(kw) >= 0) return String(el.value || '');
            }
            return null;
        };

        return {
            panel_visible: panelVisible,
            panel_class: panelCls || null,
            panel_date_value: grab('选择日期'),
            panel_time_value: grab('选择时间'),
            has_date_input: grab('选择日期') !== null,
            has_time_input: grab('选择时间') !== null
        };
    })()"#.to_string()
}

/// 浮层调试诊断脚本（2026-11-30 九期新增）
///
/// 背景：实测发现 `probe_options` 能读到选项、但 `pick_by_text` 用同一 target 读 0 个候选
/// （会话 9ee7374f seq=54 vs 55）。两者用了两套独立的浮层解析逻辑，行为不一致。
///
/// 本脚本导出「target 的祖先链 + 所有可见浮层的真实 DOM 结构 + 两套解析各自会选中的容器」，
/// 让不一致点一目了然，避免继续盲改。
pub fn build_debug_dropdown_script(target: &str) -> String {
    let sel = target.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    format!(
        r#"(() => {{
            {find}

            const visBox = (n) => {{
                try {{
                    const r = n.getBoundingClientRect();
                    if (!(r.width > 0 && r.height > 0)) return false;
                    const st = window.getComputedStyle(n);
                    if (st.display === 'none' || st.visibility === 'hidden') return false;
                    if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                    return true;
                }} catch (_) {{ return false; }}
            }};
            const clsOf = (n) => (typeof n.className === 'string' ? n.className.trim() : '');
            const sizeOf = (n) => {{
                try {{ const r = n.getBoundingClientRect();
                    return Math.round(r.width) + 'x' + Math.round(r.height); }} catch (_) {{ return '?'; }}
            }};
            const chainOf = (n, depth) => {{
                const out = [];
                let cur = n; let d = 0;
                while (cur && cur.nodeType === 1 && d < depth) {{
                    out.push(cur.tagName.toLowerCase() + (clsOf(cur) ? '.' + clsOf(cur).split(/\s+/)[0] : ''));
                    cur = cur.parentElement; d++;
                }}
                return out;
            }};

            // 1. target 解析 + 祖先链（用于判断它属于哪个 select 容器）
            const targetEl = findTarget("{sel}");
            const ancestors = [];
            if (targetEl) {{
                let cur = targetEl.parentElement; let d = 0;
                while (cur && cur.nodeType === 1 && d < 6) {{
                    ancestors.push({{ tag: cur.tagName.toLowerCase(), cls: clsOf(cur), size: sizeOf(cur) }});
                    cur = cur.parentElement; d++;
                }}
            }}

            // 2. 收集所有可见浮层（不做任何过滤，呈现全貌）
            const POPUP_SEL = [
                '.yh-select-dropdown', '.yh-picker-panel', '.yh-date-picker', '.yh-time-picker',
                '[class*="select-dropdown"]', '[class*="dropdown-panel"]', '[class*="dropdown-menu"]',
                '[class*="popover"]', '[class*="popper"]', '[class*="suggestion"]', '[class*="options-panel"]',
                '.el-select-dropdown', '.ant-select-dropdown'
            ].join(',');

            const popups = [];
            const seen = new Set();
            for (const p of document.querySelectorAll(POPUP_SEL)) {{
                if (seen.has(p)) continue;
                seen.add(p);
                const visible = visBox(p);
                // 选项项采集（宽松：只要节点在 DOM 且有文本）
                const items = [];
                for (const it of p.querySelectorAll(
                    'li, option, [role="option"], [class*="dropdown__item"], '
                    + '[class*="dropdown-item"], [class*="select-item"], [class*="option"]'
                )) {{
                    const t = (it.innerText || it.textContent || '').trim().replace(/\s+/g, ' ');
                    if (!t) continue;
                    items.push({{ text: t.slice(0, 30), visible: visBox(it), size: sizeOf(it), cls: clsOf(it) }});
                    if (items.length >= 20) break;
                }}
                popups.push({{
                    cls: clsOf(p),
                    visible: visible,
                    size: sizeOf(p),
                    item_count: items.length,
                    items: items,
                    parent_chain: chainOf(p.parentElement, 3)
                }});
            }}

            // 3. 模拟两套解析各自会选中哪个浮层
            const BLACKLIST = /error-tip|error_tip|validation|form-item__error|form__error|popover__reference|tooltip|message-box|notice|notification|toast|avatar|user-menu|nav-menu|sidebar/i;
            const isSelectLike = (n) => {{
                try {{
                    return n.querySelector(
                        'li, option, [role="option"], [class*="dropdown__item"], '
                        + '[class*="dropdown-item"], [class*="select-item"], [class*="option"]'
                    ) !== null;
                }} catch (_) {{ return false; }}
            }};
            const probePick = [];
            const pickPick = [];
            for (const p of document.querySelectorAll(POPUP_SEL)) {{
                const cls = clsOf(p);
                const bad = BLACKLIST.test(cls);
                const selectLike = isSelectLike(p);
                const vis = visBox(p);
                // probe_options: push 时黑名单检查 + 路2 要求 selectLike
                if (vis && !bad && selectLike) probePick.push(cls || '(no-class)');
                // pick_*: 同样黑名单，但 isDropdownSel 分支只在 selector 含 dropdown 时启用
                if (vis && !bad && selectLike) pickPick.push(cls || '(no-class)');
            }}

            return {{
                target: "{sel}",
                target_found: !!targetEl,
                target_chain: targetEl ? chainOf(targetEl, 4) : [],
                ancestors: ancestors,
                popups: popups,
                probe_options_candidates: probePick,
                pick_candidates: pickPick,
                diagnosis: popups.length === 0
                    ? '未找到任何浮层节点（可能下拉未展开，或组件不用这些 class）'
                    : ('找到 ' + popups.length + ' 个浮层节点，其中可见 '
                       + popups.filter(x => x.visible).length + ' 个')
            }};
        }})()"#,
        find = FIND_TARGET_JS,
        sel = sel
    )
}

pub fn build_interact_script(action: &str, target: &str, value: Option<&str>) -> String {
    let clean_target = target.trim();
    let selector = if clean_target.starts_with('@') {
        format!("[data-harness-ref=\"{clean_target}\"]")
    } else {
        clean_target.to_string()
    };

    let escaped_selector = selector.replace('"', "\\\"");
    let escaped_value = value.unwrap_or("").replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");

    // 共享定位器（含稳定 ref + refMap 反查 + 语义选择器）
    let find_target_fn = FIND_TARGET_JS;

    match action {
        "click" => format!(
            r#"(() => {{
                {find_target_fn}
                const el = findTarget("{escaped_selector}");
                if (!el) {{
                    // 2026-11-30 十二期：`#N` 失效时给出可执行的纠正指引，
                    // 而不是笼统的「未找到目标元素」（模型会误以为是选择器写错，反复试错）
                    const isCardIdx = /^#\d{{1,3}}$/.test("{clean_target}".trim());
                    if (isCardIdx) {{
                        return {{ success: false, error: "卡片编号 {clean_target} 已失效（页面可能已跳转或重渲染）",
                                  hint: "请重新调用 probe_page 获取最新编号，或改用 :has-text('元素文字') 定位" }};
                    }}
                    return {{ success: false, error: "未找到目标元素: {clean_target}" }};
                }}
                el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                el.focus();
                el.click();
                return {{ success: true }};
            }})()"#
        ),
        // 安全填值：绕过 React _valueTracker，确保受控组件 onChange 被触发
        "fill" | "type" => format!(
            r#"(() => {{
                {find_target_fn}
                const el = findTarget("{escaped_selector}");
                if (!el) return {{ success: false, error: "未找到目标元素: {clean_target}" }};
                if (el.disabled) return {{ success: false, error: "目标元素处于 disabled 状态: {clean_target}" }};
                if (el.readOnly) return {{ success: false, error: "目标元素处于 readonly 状态: {clean_target}" }};
                el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                el.focus();

                // ---- 受控组件识别（2026-11-30 十三期新增）----
                // 日期/时间/选择类控件普遍是「只读显示层 + 面板点选」模型，
                // 它们的 input 只接受面板回写，fill 的合成赋值会被框架丢弃。
                const isDateLikeInput = (n) => {{
                    try {{
                        const ph = (n.getAttribute('placeholder') || '');
                        const cls = (typeof n.className === 'string' ? n.className : '');
                        const st = window.getComputedStyle(n);
                        const cursor = (st.cursor || '').toLowerCase();
                        // 只读外观 + 日期/时间语义 或 处于 picker 容器内
                        const inPicker = !!(n.closest && n.closest(
                            '.yh-date-picker,.yh-picker-panel,.yh-time-picker,[class*="date-picker"],[class*="picker-panel"]'));
                        const dateWord = /日期|时间|date|time/i.test(ph);
                        return inPicker || (dateWord && cursor === 'pointer');
                    }} catch (_) {{ return false; }}
                }};

                const beforeVal = (el.value !== undefined && el.value !== null) ? String(el.value) : null;

                // 关键：改写原生 value setter，绕过 React 对 el.value 的 tracker 劫持。
                // 否则直接赋值会同步更新 _valueTracker，随后派发的 input 事件被判定"值未变"而丢弃，
                // 导致 onChange 不触发、提交空值 —— 这是登录表单填不进去的头号原因。
                let proto = el;
                let desc = null;
                while (proto && !desc) {{
                    proto = Object.getPrototypeOf(proto);
                    if (!proto) break;
                    desc = Object.getOwnPropertyDescriptor(proto, 'value');
                }}
                const newVal = "{escaped_value}";
                if (desc && desc.set) {{
                    desc.set.call(el, newVal);
                }} else {{
                    el.value = newVal;
                }}
                el.dispatchEvent(new Event('input', {{ bubbles: true, composed: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true, composed: true }}));
                el.dispatchEvent(new Event('blur', {{ bubbles: true, composed: true }}));

                // ---- 回读校验（2026-11-30 十三期新增，P0-1 消除假成功）----
                //
                // 实测缺陷（会话 6e9127f0 seq=29）：fill 报 ✅ 成功，但紧接着 probe_page
                // 显示 input 的 value 仍为空。受控组件把合成赋值丢弃了，而旧实现从不回读，
                // 于是返回「假成功」——模型以为填好了，后续保存才发现是空值，白白浪费十几轮。
                //
                // 现策略：操作后立即回读，值未生效如实上报（降级提醒，不中断批次）。
                let afterVal = null;
                try {{
                    afterVal = (el.value !== undefined && el.value !== null)
                        ? String(el.value)
                        : String((el.innerText || el.textContent) || '');
                }} catch (_) {{ afterVal = null; }}
                const norm = (s) => String(s === null || s === undefined ? '' : s).replace(/\s+/g, ' ').trim();
                const want = norm(newVal);
                const got = norm(afterVal);
                // contenteditable 等元素 accept 写法差异，用包含判断兜底
                const okVal = (got === want) || (want.length > 0 && got.indexOf(want) >= 0);

                if (!okVal) {{
                    return {{
                        success: true,
                        value_applied: false,
                        before_value: beforeVal,
                        expected_value: newVal,
                        actual_value: afterVal,
                        warning: isDateLikeInput(el)
                            ? ("⚠️ 值未生效：该控件是日期/时间选择器（受控组件），fill 的赋值被组件丢弃。" +
                               "正确做法是用 set_datetime（target=本输入框，value=期望值），不要再用 fill / press_enter。")
                            : ("⚠️ 值未生效：期望 `" + newVal + "`，回读实际为 `" +
                               String(afterVal === null ? '空' : afterVal) + "`。该控件可能是受控组件" +
                               "（日期/树形/富文本/只读选择框），合成赋值会被框架丢弃。" +
                               "请改用 set_datetime / pick_* / 真实键盘输入，或先 probe_page 确认控件类型。")
                    }};
                }}
                return {{ success: true, value_applied: true, value_len: String(el.value || '').length }};
            }})()"#
        ),
        "press_enter" => format!(
            r#"(() => {{
                {find_target_fn}
                const el = findTarget("{escaped_selector}");
                if (el) {{
                    el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                    el.focus();
                }}
                const isDateLike = !!(el && (function (n) {{
                    try {{
                        const ph = (n.getAttribute('placeholder') || '');
                        const inPicker = !!(n.closest && n.closest(
                            '.yh-date-picker,.yh-picker-panel,.yh-time-picker,[class*="date-picker"],[class*="picker-panel"]'));
                        return inPicker || /日期|时间|date|time/i.test(ph);
                    }} catch (_) {{ return false; }}
                }})(el));
                const beforeVal = (el && el.value !== undefined && el.value !== null) ? String(el.value) : null;

                const target = el || document.activeElement || document.body;
                target.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }}));
                target.dispatchEvent(new KeyboardEvent('keypress', {{ key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }}));
                target.dispatchEvent(new KeyboardEvent('keyup', {{ key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }}));

                // 2026-11-30 十三期新增：日期控件上按 Enter 会被面板当作「确认」，
                // 提交的是面板当前值（通常是「今天」），从而把用户想要的值覆盖掉。
                // 实测（会话 6e9127f0 seq=41）：「面板把值重置为今天 2026-11-30 16:48:11」。
                if (isDateLike) {{
                    let afterVal = null;
                    try {{ afterVal = (el.value !== undefined && el.value !== null) ? String(el.value) : null; }} catch (_) {{}}
                    return {{
                        success: true,
                        value_applied: false,
                        before_value: beforeVal,
                        actual_value: afterVal,
                        warning: "⚠️ 在日期/时间控件上按 Enter 会被面板当作「确认」，提交的是面板当前值而非期望值" +
                                 "（实测会被重置为当前时间）。请改用 set_datetime 设置日期时间。"
                    }};
                }}
                return {{ success: true }};
            }})()"#
        ),
        // 单次判定（真轮询由 Rust 侧 driver 循环调用本脚本实现，避免长驻 JS 阻塞）
        "wait_for_selector" => format!(
            r#"(() => {{
                {find_target_fn}
                const best = findBestVisible("{escaped_selector}");
                // 完全不存在的语义：连一个实例都没命中
                if (best.total === 0) {{
                    return {{ success: false, found: false, visible: false, total: 0, visible_count: 0,
                               error: "未找到目标元素: {clean_target}" }};
                }}
                if (best.el) {{
                    return {{ success: true, found: true, visible: true,
                               total: best.total, visible_count: best.visibleCount, error: null }};
                }}
                // 命中了实例但全部不可见：区分「唯一隐藏」与「多个实例全部隐藏」
                const reason = best.total === 1
                    ? "元素存在但不可见: {clean_target}"
                    : ("所有 " + best.total + " 个匹配实例均不可见: {clean_target}");
                return {{ success: false, found: true, visible: false,
                           total: best.total, visible_count: 0, error: reason }};
            }})()"#
        ),
        // 选第一个 / 第 N 个 / 按文本匹配：解决"选第一个机构"这类位置语义诉求
        "pick_first" | "pick_by_index" | "pick_by_text" => {
            let pick_mode = action;
            let idx_json = value.and_then(|v| v.parse::<i64>().ok()).unwrap_or(1);
            let text_json = value.unwrap_or("").replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
            format!(
                r#"(() => {{
                    {find_target_fn}
                    // 容器解析（2026-11-30 修复）：
                    // 旧实现直接 findTarget(selector) || document.body。
                    // 若 selector 是下拉类选择器且命中了已关闭的旧容器，候选集全错
                    //（实测 seq=70：点姓名下拉却返回上一个的「默认科室」）。
                    //
                    // 与 probe_options 共用同一套三路浮层识别（精确类名 + 通用类名 + 几何兜底），
                    // 彻底解决硬编码 el-/ant- 前缀导致的自研 UI 库（yh-*）识别失败问题。
                    const normT = (s) => (s || '')
                        .replace(/[\u200b-\u200d\ufeff]/g, '')
                        .replace(/\u00a0/g, ' ')
                        .replace(/\s+/g, ' ')
                        .trim();
                    const visBox = (n) => {{
                        try {{
                            const r = n.getBoundingClientRect();
                            if (!(r.width > 0 && r.height > 0)) return false;
                            const st = window.getComputedStyle(n);
                            if (st.display === 'none' || st.visibility === 'hidden') return false;
                            if (st.opacity === '0' || parseFloat(st.opacity) === 0) return false;
                            return true;
                        }} catch (_) {{ return false; }}
                    }};
                    const pickVisiblePopup = () => {{
                        const cands = [];
                        const seen = new Set();
                        // 七期：与 probe_options 共用同一黑名单，避免 error-tip 气泡被误认为下拉
                        const POPUP_BLACKLIST = /error-tip|error_tip|validation|form-item__error|form__error|popover__reference|tooltip|message-box|notice|notification|toast|avatar|user-menu|nav-menu|sidebar/i;
                        const isSelectLike = (n) => {{
                            try {{
                                return n.querySelector(
                                    'li, option, [role="option"], [class*="dropdown__item"], '
                                    + '[class*="dropdown-item"], [class*="select-item"], [class*="option"]'
                                ) !== null;
                            }} catch (_) {{ return false; }}
                        }};
                        const push = (n, requireSelectLike) => {{
                            if (!n || seen.has(n) || !visBox(n)) return;
                            const cls = typeof n.className === 'string' ? n.className : '';
                            if (POPUP_BLACKLIST.test(cls)) return;
                            let anc = n.parentElement;
                            for (let d = 0; d < 3 && anc; d++) {{
                                const acls = typeof anc.className === 'string' ? anc.className : '';
                                if (POPUP_BLACKLIST.test(acls)) return;
                                anc = anc.parentElement;
                            }}
                            if (requireSelectLike && !isSelectLike(n)) return;
                            seen.add(n);
                            cands.push(n);
                        }};
                        const precise = ['.el-select-dropdown', '.ant-select-dropdown',
                                         '.el-popper', '.el-autocomplete-suggestion'];
                        for (const ps of precise) for (const p of document.querySelectorAll(ps)) push(p, false);
                        const generic = ['[class*="select-dropdown"]', '[class*="select__dropdown"]',
                                         '[class*="dropdown-panel"]', '[class*="dropdown-menu"]',
                                         '[class*="popover"]', '[class*="popper"]',
                                         '[class*="suggestion"]', '[class*="options-panel"]'];
                        for (const gs of generic) for (const p of document.querySelectorAll(gs)) push(p, true);
                        if (cands.length === 0) return null;
                        // 择优：与 trigger 垂直距离最近者；无 trigger 时取面积最小者
                        let trigger = null;
                        try {{ trigger = findTarget("{escaped_selector}"); }} catch (_) {{ trigger = null; }}
                        let best = null;
                        if (trigger) {{
                            const tr = trigger.getBoundingClientRect();
                            let bestDist = Infinity;
                            for (const p of cands) {{
                                try {{
                                    const pr = p.getBoundingClientRect();
                                    const d = Math.abs(pr.top - tr.bottom);
                                    if (d < bestDist) {{ bestDist = d; best = p; }}
                                }} catch (_) {{}}
                            }}
                        }}
                        if (!best) {{
                            let minArea = Infinity;
                            for (const p of cands) {{
                                try {{
                                    const pr = p.getBoundingClientRect();
                                    const a = pr.width * pr.height;
                                    if (a < minArea) {{ minArea = a; best = p; }}
                                }} catch (_) {{}}
                            }}
                        }}
                        return best;
                    }};
                    const isDropdownSel = /select-dropdown|ant-select|el-popper|autocomplete-suggestion|dropdown|options?/i.test("{escaped_selector}");

                    // 十期：先判断 target 是否为下拉触发器（input/textarea/select）
                    //
                    // 实测（会话 3e9409cb seq=64）：pick_first 传 input[placeholder='请选择科室'] 时，
                    // 旧逻辑既不认为它是下拉容器（selector 字符串不含 dropdown），
                    // 又因叶子判定把它当作待点元素 → 点了 input 本身，一个选项都没选中。
                    //
                    // 修复：触发器元素强制走浮层路径，在其展开的下拉浮层里找选项。
                    const triggerEl = findTarget("{escaped_selector}");
                    const TRIGGER_TAGS = ['INPUT', 'TEXTAREA', 'SELECT'];
                    const isTrigger = !!(triggerEl && TRIGGER_TAGS.indexOf(triggerEl.tagName) >= 0);

                    let container = null;
                    let fallbackToBody = false;
                    if (isDropdownSel || isTrigger) container = pickVisiblePopup();
                    if (!container) container = findTarget("{escaped_selector}");
                    if (!container) {{ container = document.body; fallbackToBody = true; }}
                    const mode = "{pick_mode}";
                    const wantIdx = {idx_json};
                    const wantText = "{text_json}";

                    // ===== body 回退保护（2026-11-30 八期新增）=====
                    //
                    // 实测（会话 b7911acd seq=41）：target 传了无效的 `.yh-select-dropdown:visible`，
                    // findTarget 返回 null → container 静默回退到 document.body →
                    // pick_by_index(9) 在整页找第 9 个元素 → 点中左侧菜单「用户档案管理」。
                    //
                    // 分模式处理（关键）：
                    //   · pick_by_index / pick_first：**在 body 里取第 N 个毫无意义**，必须拒绝
                    //   · pick_by_text：有明确文本目标，body 回退仍可尝试，但要告警
                    if (fallbackToBody && mode !== 'pick_by_text') {{
                        return {{
                            success: false,
                            error: 'target `' + "{escaped_selector}" + '` 无法定位（可能是无效选择器，'
                                 + '如 :visible/:first 等 jQuery 伪类，或该容器当前不存在）。\n'
                                 + '为避免误操作（若回退到整页取第 N 个会点到无关元素，实测曾误点左侧菜单），'
                                 + '**已拒绝执行**。\n'
                                 + '请改用：① 标准 CSS 选择器（去掉 :visible/:first 等）；'
                                 + '② probe_page 返回的 @eX 稳定 ref；'
                                 + '③ 若确实要在下拉中选，先 click 触发下拉再 pick_*',
                            candidates_sample: [],
                            fallback_to_body: true
                        }};
                    }}

                    // ===== 叶子元素判定（2026-11-30 六期新增）=====
                    //
                    // 实测歧义（会话 fd48b5d9 seq=34）：
                    //   模型看到 probe_page 列出 `#6 「登录」 .login-tips (75x32)`，
                    //   于是执行 pick_by_index(target=".login-tips", index=1)，
                    //   结果报「共 0 个候选」。
                    //
                    // 根因：本脚本把 target 当作**容器**，在它内部找候选。
                    //   而 .login-tips 本身是只含文本「登录」的叶子 div，内部无任何子元素 → 0 候选。
                    //
                    // 修复：先判断 target 自身是否就是「待选元素」（内部无可选子项）。
                    //   若是，直接把它作为唯一候选，pick_first / pick_by_index(1) 都能命中断。
                    const targetEl = triggerEl;

                    if (targetEl && !isTrigger && mode !== 'pick_by_text') {{
                        const innerCandidates = targetEl.querySelectorAll(
                            'li, tr, [role="option"], [role="menuitem"], button, a'
                        );
                        // 叶子可点击元素：内部没有「同类兄弟候选」
                        const isLeafClickable = innerCandidates.length === 0;
                        if (isLeafClickable) {{
                            const i0 = (mode === 'pick_by_index') ? (wantIdx - 1) : 0;
                            if (i0 === 0) {{
                                const tr = targetEl.getBoundingClientRect();
                                if (tr.width > 0 && tr.height > 0) {{
                                    const leafText = (targetEl.innerText || targetEl.textContent || '')
                                        .trim().replace(/\s+/g, ' ').slice(0, 60);
                                    targetEl.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                                    targetEl.click();
                                    return {{
                                        success: true,
                                        matched_text: leafText,
                                        candidates: 1,
                                        note: 'target 为叶子元素，已直接点击（未在其内部查找子候选）'
                                    }};
                                }}
                            }} else {{
                                // 越界：明确告知这是单元素，不是列表
                                return {{
                                    success: false,
                                    error: 'target `' + "{escaped_selector}" + '` 是单个可点击元素（内部无可选子项），'
                                         + '无法取第 ' + wantIdx + ' 个。'
                                         + '如需选列表第 N 项，请把 target 改为该列表的容器选择器（如 .bs-angency-list 或 .yh-select-dropdown）',
                                    candidates_sample: []
                                }};
                            }}
                        }}
                    }}

                    // 候选集：容器内所有可见、文字非空的叶子级可点击项
                    const all = container.querySelectorAll('li, tr, [role="option"], [role="menuitem"], .org-item, .el-select-dropdown__item, .ant-select-item, a, button, div, span');
                    const picks = [];
                    for (let el of all) {{
                        const r = el.getBoundingClientRect();
                        if (r.width <= 0 || r.height <= 0) continue;
                        const st = window.getComputedStyle(el);
                        if (st.display === 'none' || st.visibility === 'hidden') continue;
                        const tx = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
                        if (!tx) continue;
                        // 只保留"最内层"节点，避免父容器重复计入
                        let hasChildWithSameText = false;
                        for (let c of el.children) {{
                            const ctv = (c.innerText || c.textContent || '').trim().replace(/\s+/g, ' ');
                            if (ctv && ctv === tx) {{ hasChildWithSameText = true; break; }}
                        }}
                        if (hasChildWithSameText) continue;
                        picks.push({{ el: el, text: tx }});
                    }}

                    let chosen = null;
                    let chosenText = '';
                    if (mode === 'pick_first') {{
                        if (picks.length > 0) {{ chosen = picks[0].el; chosenText = picks[0].text; }}
                    }} else if (mode === 'pick_by_index') {{
                        const i = wantIdx - 1;
                        if (i >= 0 && i < picks.length) {{ chosen = picks[i].el; chosenText = picks[i].text; }}
                    }} else {{
                        // pick_by_text：两级匹配（2026-11-30 加强）
                        //   ① 归一化后完全相等（最精确，杜绝「事假」命中「事假类型」）
                        //   ② 包含匹配，取文本最短者（最接近目标）
                        const want = normT(wantText);
                        let exact = null;
                        let loose = null;
                        for (let p of picks) {{
                            const pt = normT(p.text);
                            if (!pt) continue;
                            if (pt === want) {{
                                if (!exact || pt.length < exact.text.length) exact = p;
                            }} else if (pt.indexOf(want) >= 0) {{
                                if (!loose || pt.length < loose.text.length) loose = p;
                            }}
                        }}
                        const best = exact || loose;
                        if (best) {{ chosen = best.el; chosenText = best.text; }}
                    }}

                    if (!chosen) {{
                        // 失败时把实际候选文本回传，让 Agent 一眼看出「差在哪里」
                        // （实测：旧实现只报数量，Agent 完全不知道候选里到底有什么）
                        const sample = picks.slice(0, 10).map(p => normT(p.text)).filter(Boolean);
                        // 六期补充：若容器本身有文本但内部无候选，提示可能是「target 选错层级」
                        let hint = '';
                        if (picks.length === 0) {{
                            const ct = normT(container.innerText || container.textContent || '');
                            if (ct && ct.length <= 60) {{
                                hint = '。注意：target 命中的容器自身文本为「' + ct.slice(0, 40)
                                     + '」但内部无可选子项 —— 它可能本身就是待点元素，'
                                     + '请改用 click 直接点它；若是列表请传入其父容器选择器';
                            }}
                        }}
                        return {{
                            success: false,
                            error: "未匹配到候选项 (mode=" + mode + ", 共 " + picks.length + " 个候选)" + hint,
                            candidates_sample: sample
                        }};
                    }}
                    chosen.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                    chosen.click();
                    // 八期：pick_by_text 回退到 body 时给出告警（可能匹配到浮层外的同名元素）
                    const fbNote = fallbackToBody
                        ? '（⚠️ target 未能定位，已在整页范围内按文本匹配。若点错了元素，请改用标准 CSS 选择器或 @eX ref）'
                        : '';
                    return {{ success: true, matched_text: chosenText.slice(0, 60), candidates: picks.length,
                             note: fbNote || undefined, fallback_to_body: fallbackToBody || undefined }};
                }})()"#
            )
        }
        "assert_text" => format!(
            r#"(() => {{
                {find_target_fn}
                const el = findTarget("{escaped_selector}");
                if (!el) return {{ success: false, error: "断言失败：未找到目标元素: {clean_target}" }};
                const actual = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
                const expect = "{escaped_value}";
                const ok = actual.includes(expect);
                return {{ success: ok, actual: actual.slice(0, 120),
                           error: ok ? null : ("断言失败：期望包含【" + expect + "】，实际为【" + actual.slice(0, 120) + "】") }};
            }})()"#
        ),
        "assert_url" => format!(
            r#"(() => {{
                const pattern = "{escaped_value}";
                const url = window.location.href || '';
                let ok = false;
                try {{ ok = new RegExp(pattern).test(url); }} catch (e) {{ ok = url.indexOf(pattern) >= 0; }}
                return {{ success: ok, url: url, error: ok ? null : ("URL 断言失败：期望匹配 /" + pattern + "/，实际 " + url) }};
            }})()"#
        ),
        "scroll" => {
            let dist: Option<f64> = value.and_then(|v| v.parse::<f64>().ok());
            build_scroll_script("down", dist, if clean_target.is_empty() { None } else { Some(clean_target) })
        }
        _ => format!(
            r#"(() => ({{ success: false, error: "不支持的操作类型: {action}" }}))()"#
        ),
    }
}

/// URL 匹配判定（供 Rust 侧 wait_for_url 轮询调用）
pub fn build_url_match_script(pattern: &str) -> String {
    let escaped = pattern.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    format!(
        r#"(() => {{
            const pattern = "{escaped}";
            const url = window.location.href || '';
            let ok = false;
            try {{ ok = new RegExp(pattern).test(url); }} catch (e) {{ ok = url.indexOf(pattern) >= 0; }}
            return {{ success: ok, url: url }};
        }})()"#
    )
}

/// 任意 JS 表达式真值判定（供 Rust 侧 wait_for_function 轮询调用）
pub fn build_function_truthy_script(expr: &str) -> String {
    format!(
        r#"(() => {{
            try {{ return {{ success: !!({expr}) }}; }}
            catch (e) {{ return {{ success: false, error: String(e) }}; }}
        }})()"#
    )
}

pub fn build_scroll_script(direction: &str, distance: Option<f64>, target: Option<&str>) -> String {
    let clean_target = target.unwrap_or("").trim();
    let selector = if clean_target.starts_with('@') {
        format!("[data-harness-ref=\"{clean_target}\"]")
    } else {
        clean_target.to_string()
    };
    let escaped_selector = selector.replace('"', "\\\"");

    // 共享定位器（含稳定 ref + refMap 反查 + 语义选择器）
    let find_target_fn = FIND_TARGET_JS;

    if !clean_target.is_empty() {
        format!(
            r#"(() => {{
                {find_target_fn}
                const el = findTarget("{escaped_selector}");
                if (!el) return {{ success: false, error: "未找到目标元素: {clean_target}" }};
                el.scrollIntoView({{ behavior: 'instant', block: 'center', inline: 'center' }});
                return {{ success: true }};
            }})()"#
        )
    } else {
        let dist_val = distance.unwrap_or(0.0);
        match direction {
            "top" => r#"(() => {
                window.scrollTo({ top: 0, left: 0, behavior: 'instant' });
                return { success: true };
            })()"#.to_string(),
            "bottom" => r#"(() => {
                const maxScroll = Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0);
                window.scrollTo({ top: maxScroll, left: 0, behavior: 'instant' });
                return { success: true };
            })()"#.to_string(),
            "up" => format!(
                r#"(() => {{
                    const d = {dist_val} > 0 ? {dist_val} : (window.innerHeight * 0.8);
                    window.scrollBy({{ top: -d, left: 0, behavior: 'instant' }});
                    return {{ success: true }};
                }})()"#
            ),
            "left" => format!(
                r#"(() => {{
                    const d = {dist_val} > 0 ? {dist_val} : (window.innerWidth * 0.8);
                    window.scrollBy({{ top: 0, left: -d, behavior: 'instant' }});
                    return {{ success: true }};
                }})()"#
            ),
            "right" => format!(
                r#"(() => {{
                    const d = {dist_val} > 0 ? {dist_val} : (window.innerWidth * 0.8);
                    window.scrollBy({{ top: 0, left: d, behavior: 'instant' }});
                    return {{ success: true }};
                }})()"#
            ),
            _ => format!(
                r#"(() => {{
                    const d = {dist_val} > 0 ? {dist_val} : (window.innerHeight * 0.8);
                    window.scrollBy({{ top: d, left: 0, behavior: 'instant' }});
                    return {{ success: true }};
                }})()"#
            ),
        }
    }
}
