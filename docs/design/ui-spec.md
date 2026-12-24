# UI 规范（ui-spec.md）

> 本文件承载两类内容：**设计 token**（可被界面引用的原子取值）与**界面清单**（SCREEN 索引）。
> 约定见 `DESIGN_README.md`。

---

## 一、设计 token

> 所有界面（`screens/*.html`）引用的颜色/间距/字号/圆角，都必须在此处有定义，
> 并以 `[TOKEN-xxx]` 标注。使用未定义的 token 会被 `/design:校验` 判为缺陷。

| ID | 名称 | 值 | 用途 |
|---|---|---|---|
| [TOKEN-001] | color.primary | #2563eb | 主按钮、链接、选中态 |
| [TOKEN-002] | color.danger | #dc2626 | 错误、删除 |
| [TOKEN-003] | color.text | #111827 | 正文 |
| [TOKEN-004] | color.textMuted | #6b7280 | 辅助说明 |
| [TOKEN-005] | color.bg | #ffffff | 页面底色 |
| [TOKEN-006] | color.border | #e5e7eb | 分割线、输入框边框 |
| [TOKEN-007] | space.sm | 8px | 元素间小间距 |
| [TOKEN-008] | space.md | 16px | 卡片内边距、段落间距 |
| [TOKEN-009] | space.lg | 24px | 区块间距 |
| [TOKEN-010] | font.body | 14px | 正文 |
| [TOKEN-011] | font.title | 20px | 页面标题 |
| [TOKEN-012] | radius.md | 8px | 按钮、输入框、卡片 |
| [TOKEN-013] | shadow.card | 0 1px 3px rgba(0,0,0,.1) | 卡片投影 |

> 上述为默认基线，可按项目品牌整体替换。**改值不必改 ID**，但不要删除已被界面引用的 ID。

---

## 二、组件清单

| 组件 | 状态 | 说明 |
|---|---|---|
| Button | default / hover / disabled / loading | 主次两级，loading 时禁止重复提交 |
| Input | default / focus / error / disabled | error 态必须带文字说明，不能只用颜色 |
| Select | default / open / disabled | — |
| Table | default / empty / loading | 空态与加载态必须有独立视觉 |
| Modal | default / loading | 危险操作需二次确认 |
| Toast | success / error / warning / info | 4 秒自动消失 |

---

## 三、界面清单（SCREEN 索引）

> 每屏一个 `[SCREEN-xxx]`，并在 `screens/` 下对应一个真实 HTML 文件。
> HTML 首行必须写 `<!-- [SCREEN-xxx] 页面名 -->` 注释建立映射。

| ID | 页面名 | 文件 | 关联需求 | 状态 |
|---|---|---|---|---|
| [SCREEN-001] | 登录页 | `screens/login.html` | [REQ-001] | 待生成 |

---

## 四、每屏必须覆盖的状态（校验必查）

- **空态**：无数据时的展示与引导
- **加载态**：数据未返回时的骨架/loading
- **错误态**：请求失败的提示与重试入口
- **禁用态**：无权限或条件不满足时控件的表现

缺任一状态都会被校验判为「界面不完整」。
