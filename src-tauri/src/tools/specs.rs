use super::types::*;
use serde_json::{json, Value};

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read_file",
            description: "读取工作区内文本文件的局部或全部内容（带行号）。修改文件前必须先用它确认精确原文。支持配合 offset_line 与 max_lines 定向阅读目标区域。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对于工作区的文件路径"},
                    "offset_line": {"type": "integer", "description": "起始行（1 开始，默认 1）"},
                    "max_lines": {"type": "integer", "description": "读取最大行数（默认 500，可按需指定至 1000 行）"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "list_dir",
            description: "列出目录下的文件与子目录（含大小）。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对于工作区的目录路径，默认根目录"}
                }
            }),
        },
        ToolSpec {
            name: "file_outline",
            description: "提取代码文件的结构骨架与大纲（包含类、结构体、接口、枚举、函数签名及起始行号），过滤具体实现细节。在深入阅读代码前优先用它获取全局地图，以极低 Token 掌握全貌并精准定位目标行号。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对于工作区的文件路径"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "glob",
            description: "按 glob 模式（支持 ** 与 *）查找文件，返回相对路径列表。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "glob 模式，如 src/**/*.rs、*.json；支持 ** 与 *"},
                    "path": {"type": "string", "description": "搜索起始目录，默认工作区根目录"}
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "grep",
            description: "在工作区文件内容中按正则搜索，返回 `路径:行号: 内容` 列表。支持返回匹配行周边的上下文行数（context_lines），便于快速看清代码逻辑而无需频繁调用 read_file。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "正则表达式"},
                    "path": {"type": "string", "description": "搜索起始目录，默认工作区根目录"},
                    "include": {"type": "string", "description": "文件名过滤 glob，如 *.rs"},
                    "context_lines": {"type": "integer", "description": "可选：匹配行前后额外展示的上下文行数（0~5，默认 0）。若大于 0，将在结果中呈现匹配行及其前后的关联代码"}
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "write_file",
            description: "新建文件或整体覆盖写入完整内容，返回 diff。仅用于新文件，修改已有文件请用 edit_file。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对于工作区的文件路径"},
                    "content": {"type": "string", "description": "完整文件内容"}
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "edit_file",
            description: "用精确原文替换的方式修改文件（old_string 必须与文件内容逐字符一致），返回 diff。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对于工作区的文件路径"},
                    "old_string": {"type": "string", "description": "要替换的精确原文（修改前必须先 read_file 确认）"},
                    "new_string": {"type": "string", "description": "替换后的文本"},
                    "replace_all": {"type": "boolean", "description": "替换全部出现（默认 false，false 时要求唯一匹配）"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        },
        ToolSpec {
            name: "run_command",
            description: "在工作区目录执行 shell 命令（构建、测试、git 等）。禁止破坏性命令。\
【默认同步执行】该工具会一直等到命令结束，返回**完整输出与真实退出码**，\
因此绝大多数命令（几秒到一分钟）只需调用一次，不需要任何后续等待。\
若命令超过等待预算（默认取全局命令超时，通常 120 秒），会自动转入后台继续执行\
（进程不被终止、输出不丢失），并返回 job_id；此时请调用 **wait_command** 等待它结束。\
⚠️ 绝不要把「没有输出」当成「命令成功」——务必以返回的 exit code 为准。",
            risk: Risk::Execute,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "要在工作区执行的 shell 命令"},
                    "cwd": {"type": "string", "description": "相对工作区的子目录（默认工作区根目录）"},
                    "timeout_secs": {"type": "integer", "description": "同步等待的最长秒数（缺省取全局命令超时）。超时后命令转后台继续运行并返回 job_id"},
                    "background": {"type": "boolean", "description": "true = 立即返回 job_id 并在后台运行（仅在明确需要并行时使用）。缺省且命令未超时则同步等待完成"}
                },
                "required": ["command"]
            }),
        },
        ToolSpec {
            name: "wait_command",
            description: "等待命令作业结束并返回**完整输出与真实退出码**（服务端阻塞等待，非轮询）。\
一次调用会一直阻塞到命令结束或 timeout_secs 到期，默认最多等 600 秒，\
期间**不会**因命令产生输出而提前返回，所以**调用次数与命令输出多少行完全无关**。\
请在一次 wait_command 返回后再决定是否继续，切勿用短间隔反复调用。\
若返回「等待超时」，说明命令仍在后台运行（未被杀），可再次调用本工具继续等待。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "run_command 返回的作业 ID"},
                    "timeout_secs": {"type": "integer", "description": "本次最长等待秒数：默认 600，最小 5，最大 3600。命令结束即立即返回"},
                    "tail_lines": {"type": "integer", "description": "返回体最多展示输出末尾多少行（默认 200），仅影响展示体积"}
                },
                "required": ["job_id"]
            }),
        },
        ToolSpec {
            name: "poll_command",
            description: "【兼容别名，行为等同 wait_command】等待命令作业结束。\
新代码请优先使用 wait_command。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "run_command 返回的作业 ID"},
                    "timeout_secs": {"type": "integer", "description": "本次最长等待秒数：默认 600，最小 5，最大 3600"},
                    "tail_lines": {"type": "integer", "description": "返回体最多展示输出末尾多少行（默认 200）"}
                },
                "required": ["job_id"]
            }),
        },
        ToolSpec {
            name: "kill_command",
            description: "定向终止指定 job_id 的命令作业（仅针对本会话自身派生的进程树，精确到 PID）。",
            risk: Risk::Execute,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "要终止的作业 ID"}
                },
                "required": ["job_id"]
            }),
        },
        ToolSpec {
            name: "list_command_jobs",
            description: "列出当前会话所有命令作业（含状态、已运行时长与命令摘要），用于排查残留后台任务。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
        ToolSpec {
            name: "fetch_web_page",
            description: "通过 HTTP/HTTPS 请求获取指定网页的内容，并清洗转换为结构清晰的纯文本或 Markdown（自动过滤脚本、样式与无意义标签）。用于查阅外部技术文档、GitHub 内容、API 参考或网页资料。支持通过统一配置的代理访问网络。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "目标网页的完整 URL 地址（必须以 http:// 或 https:// 开头）"},
                    "max_chars": {"type": "integer", "description": "最多返回的文本字符数（默认 8000，防止超大页面消耗过多 Token）"}
                },
                "required": ["url"]
            }),
        },
        ToolSpec {
            name: "browser_navigate",
            description: "在受控真实的 Chromium 浏览器中打开指定网页（默认无头模式后台静默运行，零桌面侵入，不干扰用户日常桌面操作；完整支持 Vue/React 等单页 SPA 渲染与动态 JS 执行）。返回页面标题、精简后的可交互元素清单（包含 @e1, @e2 等标签）、格式化数据表格、控制台错误与失败的网络请求。测试验证全面基于结构化文本断言，可用于本地服务 (如 127.0.0.1:8080) 的全链路界面调试与功能验证。",
            risk: Risk::Execute,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "目标网页的完整 URL 地址（如 http://127.0.0.1:8080）"},
                    "headless": {"type": "boolean", "description": "是否以无头模式运行（默认 true；需要人工观察界面调试时可设为 false 弹出浏览器实体窗口）"}
                },
                "required": ["url"]
            }),
        },
        ToolSpec {
            name: "browser_batch",
            description: "【浏览器操作唯一入口】在一个批次中按顺序执行多个动作，一次工具调用完成原本需要多次往返的连续操作（如登录：填账号→填密码→点登录→选机构→断言进入主页）。\n\n关键优势：\n1. 连续操作只需 1 次调用，不再每动一下都要重调工具；\n2. click 走 CDP 真实鼠标事件（isTrusted=true），并在点击前用 elementFromPoint 校验坐标是否真被目标接收；若被遮罩挡住会重试 3 次（等动画/重滚/偏移点），仍失败则明确报 CLICK_BLOCKED，**绝不静默降级**——避免「点了但没生效却报成功」；\n3. 填充采用原生 value setter，绕过 React _valueTracker，受控组件可正常触发 onChange；\n4. wait_for_* 为真轮询（带超时），超时会附带诊断分级；表达式语法非法会立即报错而非空转；\n5. 密码用 ${secret:KEY} 占位符，明文不入对话、不进日志，回显一律 ***；\n6. probe_options 判断下拉「未展开/加载中/空数据/有 N 项」，并**列出每一项的真实文本**；probe_page 一次看清「当前有哪些弹窗、表单项、可点击卡片、哪些按钮点得动、有什么提示」，**优先用它替代截图**；\n7. wait_for_network_idle 基于 CDP 在途请求数判定（需连续 300ms 静默），**会真实等待表单提交/SPA 路由的 XHR 完成**，不再 0ms 虚假返回；超时会报出在途请求数与前几条 URL；\n8. 元素清单已按「弹窗内元素 / 页面元素」分组，弹窗内元素带 inDialog 标记，同 placeholder 的输入框不会再分不清归属；\n9. **set_datetime 是日期时间控件的唯一正确用法**：一次完成「点开面板→填日期→填时间→点面板内确定→验证面板关闭→回读实际生效值」。绝不建议用 fill + press_enter + :has-text('确定') 手工拼装——实测那样会点错「确定」导致面板未关、后续操作全部被遮挡。\n\n操作建议：\n- 打开弹窗后先调 probe_page，拿到表单项与按钮的真实可点击性，再决定怎么填怎么点；\n- 用 @eXXXXXXXX 稳定 ref 或 CSS / :has-text('登录') 语义选择器定位元素；\n- **日期/时间输入框一律用 set_datetime**（target=输入框选择器，value='2026-12-10 08:00'），不要手写多步；若 set_datetime 报「值未被组件正确接受」，说明该控件只接受日历点选，此时先 probe_page 看面板结构再决定；\n- **关日期面板一律用 close_picker**，不要用 :has-text('确定')——页面上常有多个「确定」，全局匹配必然点错；\n- 中间态用 wait_for_selector 而非直接下一步；机构弹窗可能不出现时加 \"optional\": true；\n- 结尾断言（wait_for_url / assert_text）建议加 \"critical\": true，避免被 optional 掩盖；\n- **断言提示文案前先 probe_page 看 notices 里的真实文案，不要靠猜**（「新增成功」可能是「操作成功」/「保存成功」，猜错必然断言失败）：先 probe_page → 复制 notices 原文 → 再 assert_text；\n- wait_for_selector 报「所有 N 个实例均不可见」时，诊断里会附带「可见祖先定位」，请按该提示操作，不要盲目滚动；\n- **若 probe_options 能读到选项但 pick_* 却报 0 个候选**，说明两套浮层解析不一致。请改用 debug_dropdown（target 传同一输入框选择器）导出真实 DOM 结构，按输出定位，**不要连续盲试不同 pick_* 写法**；\n- assert_text 对 body 会自动收窄到提示容器（message/alert/toast），不会拿整页导航文本比对；\n- 看到 ⚠️[no_observable_change] 时，务必用 probe_page 或 assert_text 复核，不要直接判定成功。",
            risk: Risk::Execute,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 50,
                        "description": "按顺序执行的原子动作数组",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": {
                                    "type": "string",
                                    "enum": ["click", "fill", "type", "press_key", "press_enter", "scroll", "wait_for_selector", "wait_for_url", "wait_for_function", "wait_for_network_idle", "pick_first", "pick_by_index", "pick_by_text", "probe_options", "probe_page", "set_datetime", "close_picker", "debug_dropdown", "assert_text", "assert_url", "pause"],
                                    "description": "动作类型：click(点击) fill(填文本值，**不适用于日期/时间控件**) type(输入) press_key(按键:Tab/Escape/Enter/Backspace/Delete/方向键/Space) press_enter(回车，**在日期控件上会把值重置为当前时间**) scroll(滚动) wait_for_selector(等元素) wait_for_url(等URL) wait_for_function(等JS真值) wait_for_network_idle(等加载完) pick_first(选第一个) pick_by_index(选第N个) pick_by_text(按文字选) probe_options(探测下拉选项数/是否为空) probe_page(探测界面结构:弹窗/表单/按钮可点击性/提示/日期控件) set_datetime(⭐日期时间原子操作——**遇到日期/时间控件必须用它**) close_picker(关闭日期面板并验证) debug_dropdown(排查下拉浮层结构) assert_text(断言文字) assert_url(断言URL) pause(转人工)"
                                },
                                "target": {"type": "string", "description": "稳定 ref（如 @e3f8a1c2）、CSS 选择器，或 :has-text('登录') 语义选择器。probe_options 时为下拉输入框。pick_* 时既可以传**列表容器**（在其内部选第 N 项），也可以传**单个可点击元素**（如 .login-tips，此时 pick_first 会直接点它）。set_datetime 时为日期时间输入框（用 probe_page 输出的「📅 检测到日期/时间控件」区块里的 target）"},
                                "value": {"type": "string", "description": "填入文本 / 按键名 / 断言期望值；支持 ${secret:KEY} 占位符（如 ${secret:login_pwd}）。**【日期/时间一律用 set_datetime 的 value】**，格式 YYYY-MM-DD HH:mm[:ss] 或 YYYY-MM-DD 或 HH:mm[:ss]；不要用 fill 填日期（受控组件会丢弃，回读值为空）。press_key 的 value 支持 Tab/Escape/Enter/Backspace/Delete/ArrowUp/ArrowDown/ArrowLeft/ArrowRight/Space"},
                                "pattern": {"type": "string", "description": "wait_for_url 的正则表达式"},
                                "index": {"type": "integer", "description": "pick_by_index 的序号（从 1 开始）"},
                                "timeout_ms": {"type": "integer", "description": "该步超时毫秒，默认 10000（wait_for_url 至少 15000）"},
                                "optional": {"type": "boolean", "description": "为 true 时该步失败或超时不中断流程，标记为跳过。用于「机构弹窗可能不出现」这类可选步骤"},
                                "critical": {"type": "boolean", "description": "关键步骤标记：即使同时设了 optional，该步失败也会让整批返回失败。用于结尾的 wait_for_url/assert_url 这类「必须确认成功」的断言"},
                                "desc": {"type": "string", "description": "该步的人类可读说明，失败时回显便于定位"}
                            }
                        }
                    },
                    "stop_on_error": {"type": "boolean", "description": "遇错立即中断后续步骤，默认 true"},
                    "detail": {
                        "type": "string",
                        "enum": ["diff", "summary", "full"],
                        "description": "批次结束后返回的页面状态粒度。diff(默认，只回与上次相比的变化项) / summary(仅计数，最省 token) / full(完整页面，首次导航或需重建元素地图时用)"
                    }
                },
                "required": ["steps"]
            }),
        },
        ToolSpec {
            name: "browser_get_debug_state",
            description: "获取当前受控网页的最新调试状态（包括可交互元素清单、最新的 Console 报错信息及 4xx/5xx 网络请求异常列表）。用于在异步数据加载完成或排查 Bug 时快速诊断前端问题。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolSpec {
            name: "browser_screenshot",
            description: "截取当前受控网页的实时视口屏幕截图并保存至本地工作区 .harness/tmp/browser_screenshot.png。注意：标准自动化测试应遵循免视觉准则（直接依据 DOM、数据表格与异常日志断言），本工具仅作为复杂排版或图表的人工协同查验辅助。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "full_page": {
                        "type": "boolean",
                        "description": "是否截取包含完整长页面的全屏截图（默认 false 为当前视口截图）"
                    }
                }
            }),
        },
        ToolSpec {
            name: "browser_close",
            description: "关闭当前的受控浏览器调试会话并释放系统资源。",
            risk: Risk::Execute,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolSpec {
            name: "save_browser_flow",
            description: "【调试流程固化·主动写入】把本次**已验证跑通**的 browser_batch steps 序列固化到工作区流程库，下次调试同一 app 同一模块可直接回放，彻底免除「每次都要重新 probe 控件类型、反复试错」的痛苦。\n\n存储维度 = `app` × `flow`（`.harness/browser_flows/<app>/<flow>.md`）。**app 默认就是当前主对话所属项目的目录名**，无需手填；只有当你需要把流程存到「另一个项目 / 关联项目」时才显式传 `app`。\n\n**host 不参与存储**：同一 app 用 `127.0.0.1:5611` 或 `192.168.200.97:5611` 访问，永远只有一份流程文件，访问过的地址只累积进 frontmatter 的 `origins` 别名列表。因此**不要**因为换了 IP/端口就重新保存一遍。\n\n**特别注意**：本工具绝不会被系统自动调用——只有你判断「这条流程以后还会复用」时主动调用才会落盘，避免半成品污染库。\n\n更新语义（同名同 app 再次保存）：steps 按最新跑通的序列整体覆盖、pitfalls 合并去重（历史踩坑不丢）、origins 幂等追加、success_count 递增。\n\n使用时机：browser_batch 已确认跑通（结尾有 assert/wait_for_selector 断言成功）后立刻调用；**不要**在流程还失败时就保存。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "flow": {"type": "string", "description": "流程名，支持中文（如 login / 新增机构 / 导出报表）。同名同 app 再次保存即为更新"},
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "description": "**已验证跑通**的 browser_batch steps 数组，结构与 browser_batch 完全一致，原样传入即可（下次可零转换回放）"
                    },
                    "app": {"type": "string", "description": "可选：目标 app 名。省略时默认 = 当前主对话所属项目的目录名（绝大多数情况都不需要传）。仅当要把流程存到「另一个关联项目」时才显式指定，如 \"harness_go-admin\""},
                    "host": {"type": "string", "description": "可选：本次访问的地址（如 \"127.0.0.1:8080\"）。缺省时自动从当前活动浏览器会话的页面 URL 派生。**该值只作为 origins 别名记录，不参与存储路径**"},
                    "goal": {"type": "string", "description": "该流程要达成的业务目标（如「在机构管理页新增一个机构」）"},
                    "url": {"type": "string", "description": "流程入口 URL（下次回放时先 navigate 到这里）"},
                    "pitfalls": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "踩坑清单，每条一句话。例如「日期输入框 fill 无效必须用 set_datetime」「页面上有两个确定，禁用 :has-text('确定')」。这些是下次免于试错的最关键资产，务必写"
                    },
                    "selectors": {"type": "object", "description": "选择器备忘键值对，如 {\"账号\": \"input[name=username]\", \"提交\": \"button:has-text('保存')\"}"},
                    "notes": {"type": "string", "description": "其它备注（前置条件、依赖数据等）"}
                },
                "required": ["flow", "steps"]
            }),
        },
        ToolSpec {
            name: "load_browser_flow",
            description: "【调试流程固化·读取入口】调试**任何模块之前**先调用它：若当前 app 已有固化流程，直接返回可零转换回放的 steps JSON + 关键避坑清单，据此用 browser_batch 一次跑通，无需再探查控件类型。\n\n**作用域 = 当前 app（= 当前主对话所属项目）**。省略 flow 时返回该 app 的流程索引。\n\n若返回「该 app 暂无流程」，说明是首次调试——正常探查控件、跑通后用 save_browser_flow 固化即可。**严禁**把其他 app 的选择器套用过来（跨 app 不会自动兜底，不同 app 甚至可能用相同 host）。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "flow": {"type": "string", "description": "流程名（如 login / 新增机构）。省略时返回当前 app 的流程索引"},
                    "app": {"type": "string", "description": "可选：目标 app 名。省略时默认 = 当前主对话所属项目的目录名"},
                    "host": {"type": "string", "description": "可选：当前访问地址（如 \"127.0.0.1:8080\"）。仅用于「地址是否已在已验证 origins 内」的风险提示，不影响在哪个 app 里查找"}
                }
            }),
        },
        ToolSpec {
            name: "list_browser_flows",
            description: "列出**当前 app** 已固化的浏览器调试流程（含步骤数、累计成功次数、已验证地址、更新时间与目标）。首次进入陌生模块或不确定流程叫什么名字时先调它。\n\n默认只列当前 app（= 当前主对话所属项目）的流程，并会用一行提示告知「流程库中还存在其他 app」；其他 app 的流程属于别的项目，**严禁跨 app 套用选择器**。确需总览全部 app 时才传 `all=true`。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "app": {"type": "string", "description": "可选：只列该 app。省略时默认 = 当前主对话所属项目的目录名"},
                    "all": {"type": "boolean", "description": "可选：true = 列出全部 app 的流程（仅用于人工总览，不要在调试时为省事而用它跨 app 找流程）"}
                }
            }),
        },
        ToolSpec {
            name: "browser_set_secret",
            description: "【凭据加密写入】把登录口令等敏感值加密存入 `.harness/browser_secrets.json`（AES-256-GCM），之后在 `browser_batch` 的 steps 里用 `${secret:KEY}` 占位符引用，回执与日志一律脱敏为 `***`。\n\n**这是使用 `${secret:}` 的唯一正当途径**：不要追问用户明文密码后写进 steps（明文会进入对话上下文与数据库，save_browser_flow 也会告警），也不要凭空编一个 KEY（查不到会按空值填充导致登录静默失败）。\n\nKEY 命名建议 `<app>.<KEY>`（如 `harness_go.ADMIN_PWD`）以避免多 app 撞车；不带前缀时系统会自动补上当前 app 前缀。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string", "description": "凭据键名，如 ADMIN_PWD 或 harness_go.ADMIN_PWD（带点号视为已含 app 前缀）"},
                    "value": {"type": "string", "description": "明文值。只在内存中短暂存在，加密后立即落盘，绝不回显"},
                    "app": {"type": "string", "description": "可选：目标 app 名，用于给未带前缀的 KEY 自动补前缀。省略时默认 = 当前主对话所属项目"}
                },
                "required": ["key", "value"]
            }),
        },
        ToolSpec {
            name: "todo",
            description: "维护当前任务清单（全量覆盖）。多步任务开始时列出计划，随进展更新各项状态。适用于小型调整/探索任务；复杂工程请优先使用 create_plan 方案，二者二选一即可。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "description": "当前任务清单（全量覆盖）",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done"]}
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
        },
        ToolSpec {
            name: "list_skills",
            description: "列出当前工作区已定义的所有项目技能（.harness/skills/）。执行复杂或高频任务前可先查询已有技能。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolSpec {
            name: "save_skill",
            description: "将高频或复杂的组合脚本固化为工作区技能（.harness/skills/<name>/），供后续重复调用。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "技能英文唯一标识（字母、数字、下划线、连字符，如 build-check）"},
                    "description": {"type": "string", "description": "技能说明，明确其用途和调用时机"},
                    "script_type": {"type": "string", "enum": ["bat", "ps1", "sh", "py", "js"], "description": "脚本类型：bat | ps1 | sh | py | js"},
                    "script_content": {"type": "string", "description": "技能脚本源码"}
                },
                "required": ["name", "description", "script_type", "script_content"]
            }),
        },
        ToolSpec {
            name: "run_skill",
            description: "执行工作区已存在的项目技能（.harness/skills/<name>/），返回执行输出。",
            risk: Risk::Execute,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "要执行的技能名称"},
                    "args": {"type": "string", "description": "传递给技能脚本的参数（可选）"}
                },
                "required": ["name"]
            }),
        },
        // ---------- 项目专属知识与记忆工具集 ----------
        ToolSpec {
            name: "record_memory",
            description: "在多步探索或代码阅读中，及时将关键技术栈、架构约定或阶段性分析结论固化至项目知识库（.harness/memory/），避免大文件反复堆积与遗忘。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "提炼总结的高价值结构化 Markdown 知识内容"
                    },
                    "title": {
                        "type": "string",
                        "description": "简明标题，例如：Spring Boot与中间件架构、全局统一返回规范。如省略将自动从内容首行提炼"
                    },
                    "category": {
                        "type": "string",
                        "enum": ["profile", "tech_stack", "convention", "digest"],
                        "description": "记忆类型：profile/tech_stack（项目技术大盘与框架体系，永久驻留）、convention（工程规范与避坑约定）、digest（阶段性探索碎记，默认值）"
                    }
                },
                "required": ["content"]
            }),
        },
        ToolSpec {
            name: "read_memory",
            description: "查阅当前项目在 .harness/memory/ 中已积累的知识库档案（包括技术大盘、工程规范或特定主题碎记）。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "topic": {
                        "type": "string",
                        "description": "可选：profile（技术大盘）、conventions（规范约定）、或指定主题名称；缺省时列出所有记忆清单概览"
                    }
                }
            }),
        },
        ToolSpec {
            name: "compact_context",
            description: "主动压缩当前会话的上下文历史。当对话轮次过多、上下文负载过高，或者用户明确指示压缩/总结上下文时调用该工具。系统将把先前的历史消息总结为结构化备忘录并替换早期消息，以释放大量 Token 空间。支持传入 focus 参数指明需要重点保留的技术细节。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "focus": {
                        "type": "string",
                        "description": "可选的总结侧重方向或需重点保留的技术约束（如：重点保留数据库表设计与 API 规范）"
                    }
                }
            }),
        },
        ToolSpec {
            name: "control_long_task",
            description: "管控长任务守护进程的生命周期。当总目标已达成宣告结案完成、遇到阻断性前置条件缺失需停下等待人工裁决时安全挂起、或需要发起长任务守护推进时调用。系统将原子性更新长任务状态机、归档检查点并同步右侧看板。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start", "pause", "complete"],
                        "description": "控制动作：start(启动长任务守护推进), pause(遇到阻断性前置未知/需等待用户确认时安全挂起), complete(总目标已达成宣告结案)"
                    },
                    "reason": {
                        "type": "string",
                        "description": "执行该操作的说明理由（如：已完成全部阶段的综合总结，或暂停的具体原因）"
                    },
                    "evidence": {
                        "type": "string",
                        "description": "仅在 action='complete' 时推荐提供：证明目标已达成的实测证据（如测试通过命令及输出摘要、功能运行状态等）"
                    },
                    "goal": {
                        "type": "string",
                        "description": "仅在 action='start' 时使用：长任务的总目标"
                    },
                    "max_budget_tokens": {
                        "type": "integer",
                        "description": "仅在 action='start' 时可选：长任务的最大 Token 预算上限"
                    }
                },
                "required": ["action", "reason"]
            }),
        },
        // ---------- 任务方案计划中枢工具集 (.harness/plans/) ----------
        ToolSpec {
            name: "create_plan",
            description: "针对大改动任务（3个以上文件变动/重构）或多轮对话任务，在 .harness/plans/ 下建立规范的结构化计划 MD 文档，作为权威执行锚点。防止需求在多轮对话中失真或遗失。创建计划后自动满足代码写入门禁，无需重复调用 todo 工具。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "计划简明标题，如 用户鉴权重构与 JWT 改造计划"},
                    "goals": {"type": "string", "description": "核心需求背景与业务目标（条理化清晰描述）"},
                    "architecture": {"type": "string", "description": "架构设计与技术实现方案"},
                    "files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "预估涉及的文件清单及变更说明，如 [\"[NEW] src/auth/jwt.rs\", \"[MODIFY] src/middleware.rs\"]"
                    },
                    "steps": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "分步实施 Checklist 步骤描述列表，如 [\"编写 jwt.rs 核心编解码\", \"替换中间件并测试\"]"
                    },
                    "verification": {
                        "type": "string",
                        "description": "可选：验收与自检命令或测试策略，如 cargo test --package auth"
                    }
                },
                "required": ["title", "goals", "architecture", "files", "steps"]
            }),
        },
        ToolSpec {
            name: "update_plan",
            description: "当用户在多轮对话中调整需求、或任务推进完成某一阶段时，更新计划文档正文、推进分步清单状态，并记录变更历史。在改动代码前务必先同步计划！若计划调整导致步骤发生变动，必须通过 modified_sections.steps 传入更新后的完整执行清单；若任务全部完成并通过测试，请将 status 设为 completed 以结案解除挂载。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "reason": {"type": "string", "description": "调整原因或阶段性说明，如 用户要求增加 Redis 黑名单缓存 / 完成第一阶段编码"},
                    "plan_id": {"type": "string", "description": "可选：指定更新的计划 ID 或文件名 Slug；缺省时自动更新当前会话的活动计划"},
                    "status": {
                        "type": "string",
                        "enum": ["in_progress", "completed", "suspended"],
                        "description": "可选：更新计划状态。任务全部完成并通过测试后请设置为 completed"
                    },
                    "step_updates": {
                        "type": "array",
                        "description": "可选：更新特定步骤的状态",
                        "items": {
                            "type": "object",
                            "properties": {
                                "index": {"type": "integer", "description": "步骤序号（1 开始）"},
                                "content": {"type": "string", "description": "步骤匹配关键词（可选）"},
                                "status": {"type": "string", "enum": ["done", "in_progress", "pending"], "description": "目标状态"}
                            },
                            "required": ["status"]
                        }
                    },
                    "modified_sections": {
                        "type": "object",
                        "description": "可选：需局部更新的方案段落。若需求调整导致实施步骤变化，必须在此传入全量更新后的 steps 数组",
                        "properties": {
                            "goals": {"type": "string", "description": "更新后的需求背景与目标"},
                            "architecture": {"type": "string", "description": "更新后的技术设计方案"},
                            "files": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "更新后的文件清单"
                            },
                            "steps": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "更新后的完整分步实施 Checklist 描述列表（全量替换原步骤）"
                            },
                            "verification": {
                                "type": "string",
                                "description": "更新后的验证与验收策略"
                            }
                        }
                    },
                    "revision_note": {
                        "type": "string",
                        "description": "可选：追加至需求变更历史 (Revision History) 中的版本备注摘要"
                    }
                },
                "required": ["reason"]
            }),
        },
        ToolSpec {
            name: "switch_plan",
            description: "在当前会话的历史任务计划之间快速切换。例如当用户在多需求场景中提出“回到之前的鉴权任务改个参数”时，调用此工具将历史计划重新唤醒为当前活动计划。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "plan_id": {"type": "string", "description": "要激活的目标计划 ID 或文件名 Slug"}
                },
                "required": ["plan_id"]
            }),
        },
        ToolSpec {
            name: "read_plan",
            description: "查阅指定计划或当前正在执行的活动计划的完整 Markdown 方案文档。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "plan_id": {"type": "string", "description": "可选：目标计划 ID 或文件名 Slug；缺省时查阅当前活动计划"}
                }
            }),
        },
        ToolSpec {
            name: "list_plans",
            description: "列出当前工作区在 .harness/plans/ 中已建立的所有任务计划清单及其推进状态、版本与完成度。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "include_archived": {"type": "boolean", "description": "是否包含已归档至 archive/ 的历史计划，默认 false"}
                }
            }),
        },
        // ---------- 子 Agent 进程协作工具集 ----------
        ToolSpec {
            name: "spawn_subagent",
            description: "派生专职子 Agent 进程协助处理特定专业职责的独立模块任务（如 UI 组件、后端接口、数据迁移、测试编写等）。请按专业职责拆分任务并将工作量控制在单任务 50 步以内。注意：无需在任务描述中提醒子任务步数，系统记步器会自动把控其步数预算。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "role": {"type": "string", "description": "子 Agent 角色定位（如前端开发、后端开发、测试验证等）"},
                    "title": {"type": "string", "description": "子任务简明标题，在界面抽屉中呈现"},
                    "task": {"type": "string", "description": "该子 Agent 的详细职责范围与交付验收要求（专注于业务职责与契约，无需叮嘱步数限制，系统记步器会自动把控）"},
                    "workspace": {"type": "string", "description": "可选：指定子 Agent 独立的工作区根目录绝对路径。缺省时默认继承当前主项目的完整工作区根目录。"},
                    "subpath": {"type": "string", "description": "可选：该子 Agent 重点关注的工作区相对子目录（如 src/ 或 backend/）。"}
                },
                "required": ["role", "title", "task"]
            }),
        },
        ToolSpec {
            name: "get_subagent_status",
            description: "查询本轮对话派生的子 Agent 进程的当前执行状态（running、done、failed、cancelled）与最新进展输出摘要。缺省不混入历史轮次的旧子任务。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {"type": "string", "description": "可选：子 Agent ID；缺省时返回本轮对话派生的全部子 Agent 状态"}
                }
            }),
        },
        ToolSpec {
            name: "wait_subagents",
            description: "等待本轮对话派生（含恢复/驳回）的子 Agent 协作进程执行完毕，并自动获取汇总它们的执行结论、产出总结与改动文件清单。缺省只汇聚本轮对话的子任务，不会混入历史轮次的旧任务报告。在调用 spawn_subagent 派生子任务后，应紧接着调用本工具等待汇聚。若返回提示部分子 Agent 仍处于运行中或等待审批状态，严禁直接输出最终业务结论，必须再次调用本工具继续等待，直到所有子 Agent 均达到已完成交付状态。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subagent_ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "可选：要等待的子 Agent ID 列表；缺省时等待本轮对话派生的全部子 Agent"
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "最大等待超时秒数（默认 600 秒/10分钟，最大 3600 秒）"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "等待超时别名（兼容 timeout_seconds，默认 600 秒）"
                    }
                }
            }),
        },
        ToolSpec {
            name: "reject_subagent",
            description: "向指定子任务下达验收不通过的驳回指示并拉起子任务返工修复。当主架构师自检发现子任务代码有缺陷（如行数超标、逻辑漏洞、编译/测试不通过）时，严禁自己亲自动手修改子任务业务代码，必须调用本工具打回给子任务，并随后调用 wait_subagents 等待其整改交付。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {
                        "type": "string",
                        "description": "需要打回整改的子 Agent 会话 ID"
                    },
                    "feedback": {
                        "type": "string",
                        "description": "具体的整改要求与打回原因（包括缺陷文件、错误现象、改进标准）"
                    }
                },
                "required": ["subagent_id", "feedback"]
            }),
        },
        ToolSpec {
            name: "stop_subagent",
            description: "停止指定的正在运行的子 Agent 协作进程。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {"type": "string", "description": "要停止的子 Agent ID"}
                },
                "required": ["subagent_id"]
            }),
        },
        ToolSpec {
            name: "spawn_subprocess",
            description: "创建并启动一个独立的临时子进程并行执行特定任务（如探索、排查、独立测试等）。子进程拥有独立上下文与工具环境，物理工作区与主进程严格保持一致，执行完成后其成果直接内嵌在主对话流中呈现。外部用户无法干预子进程，任务完成后自动销毁/归档。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "role": {"type": "string", "description": "子任务角色定位，例如：技术调研、单元测试、独立排查"},
                    "title": {"type": "string", "description": "子任务简明标题，如 排查审批流程组件"},
                    "task": {"type": "string", "description": "分配给子进程的具体任务详细要求。如需处理特定子目录，请在此参数中明确说明目标目录相对路径与工作目标，建议任务简明聚焦"},
                    "relevant_files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "可选：主进程已知重点关注的文件路径列表（如 [\"src/auth.rs\"]），帮助子进程跳过全局盲目搜索"
                    },
                    "pinned_context": {
                        "type": "array",
                        "items": {"type": "object"},
                        "description": "可选：上下文图钉与行号锚点列表，例如 [{\"path\": \"src/auth.rs\", \"focus_lines\": [120, 150], \"intent\": \"在此处追加方法\"}]"
                    },
                    "acceptance_criteria": {
                        "type": "string",
                        "description": "可选：交付验收标准或验证命令（如 cargo test test_auth）"
                    },
                    "constraints": {
                        "type": "string",
                        "description": "可选：严格禁止项与负向约束（如 仅修改该文件，严禁修改已有外部接口入参）"
                    }
                },
                "required": ["role", "title", "task"]
            }),
        },
        ToolSpec {
            name: "wait_subprocesses",
            description: "等待一个或多个由你派生的临时子进程执行完毕，并自动汇总它们的执行结论与改动文件清单。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subprocess_ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "可选：要等待的子进程 ID列表；缺省时等待全部运行中的子进程"
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "最大等待超时秒数（默认 60 秒，最大 300 秒）"
                    }
                }
            }),
        },
        ToolSpec {
            name: "stop_subprocess",
            description: "强制停止指定的正在运行的临时子进程。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subprocess_id": {"type": "string", "description": "要停止的子进程 ID"}
                },
                "required": ["subprocess_id"]
            }),
        },
        ToolSpec {
            name: "resume_subprocess",
            description: "恢复推进指定处于中断、停止或失败状态的临时子进程，使其在当前已有断点处继续执行任务。",
            risk: Risk::Write,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "subprocess_id": {"type": "string", "description": "要恢复推进的子进程 ID（如 sub-...）"}
                },
                "required": ["subprocess_id"]
            }),
        },
        ToolSpec {
            name: "dispatch_collaborator",
            description: "向项目专属的常驻【项目协作者】（如前端专家、测试专家等）委派工作任务。协作者将在独立会话中基于其长远角色设定工作，完成后自动增量汇报主会话。注意：委派前请先调用 get_collaborators 确认其处于空闲状态。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "collaborator_id": {"type": "string", "description": "目标协作者 ID"},
                    "task": {"type": "string", "description": "分配给该协作者的具体任务与要求"},
                    "relevant_files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "可选：主进程已知重点关注的文件路径列表，帮助协作者跳过全局盲目搜索"
                    },
                    "pinned_context": {
                        "type": "array",
                        "items": {"type": "object"},
                        "description": "可选：上下文图钉与行号锚点列表"
                    },
                    "acceptance_criteria": {
                        "type": "string",
                        "description": "可选：交付验收标准或验证命令"
                    },
                    "constraints": {
                        "type": "string",
                        "description": "可选：严格禁止项与负向约束"
                    }
                },
                "required": ["collaborator_id", "task"]
            }),
        },
        ToolSpec {
            name: "wait_collaborators",
            description: "等待一个或多个协作者完成其当前轮次执行，并自动提取它们自上次汇报以来的增量成果与改动文件汇总回主会话。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "collaborator_ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "可选：要等待的协作者 ID 列表；缺省时等待所有运行中的协作者"
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "最大等待超时秒数（默认 90 秒，最大 300 秒）"
                    }
                }
            }),
        },
        ToolSpec {
            name: "get_collaborators",
            description: "查询当前项目已配置的所有协作者名录、角色专长、当前运行状态（idle 空闲 / busy 运行中）及最新产出摘要。",
            risk: Risk::ReadOnly,
            scope: ToolScope::MainOnly,
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolSpec {
            name: "generate_image",
            description: "根据提示词生成图像或图标。当用户需要绘制图片、插画、LOGO、应用图标、海报等视觉图像时调用。生成的图片将保存至本地并在界面直接展示。严禁编写 Python 脚本（如 PIL/matplotlib）绘制图标或图片，必须直接调用本工具。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "用于生成图片的详细提示词 (Prompt)，应尽量丰富画面细节、风格、构图与光影"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选：指定生图模型名称。缺省时系统自动匹配会话绑定的生图模型"
                    },
                    "size": {
                        "type": "string",
                        "description": "图片分辨率，如 1024x1024, 768x1344, 1344x768, 512x512 等，默认 1024x1024",
                        "enum": ["1024x1024", "768x1344", "1344x768", "512x512"]
                    },
                    "filename": {
                        "type": "string",
                        "description": "可选：指定生成的图片文件相对路径（如 assets/banner.png），缺省时自动保存在 generated_images 目录"
                    }
                },
                "required": ["prompt"]
            }),
        },
        ToolSpec {
            name: "recognize_image",
            description: "多模态视觉识别与图像理解工具。当需要查看、识别或分析本地图片文件（如 generated_images 目录中的生成图、项目图片资源、设计图、截图、相片等）的内容时调用。严禁使用 read_file 读取图片文件。系统将调用配置的视觉模型并返回深入的视觉理解分析结果。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "本地图片文件的路径（支持工作区相对路径或绝对路径，如 generated_images/happy-new-year.png 或 F:/.../image.png）"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "可选：对图片的识别分析提示词或具体问题（例如：“请提取图片中的所有文字”、“画面中有哪些主体元素？”等）。缺省时系统将全面描述并深入分析图片内容。"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选：指定用于识别的视觉模型名称。缺省时自动使用会话或全局配置的生效视觉模型。"
                    }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "judge_decision",
            description: "调用决策模型进行高精度二元判断。适用于评估条件是否满足、用户意图是否明确完整、方案是否可行、是否存在风险等对/错或真/假判断场景。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "state": {
                        "type": "string",
                        "description": "待判定或评估的业务命题、意图理解陈述、事实背景或方案说明"
                    },
                    "instruction": {
                        "type": "string",
                        "description": "可选：二元判断的核心命题或准则（例如：用户意图是否足够明确可直接执行交付？缺省时自动使用意图明确性与可行性准则）"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选：指定决策模型。缺省时自动使用会话或全局绑定的决策模型"
                    }
                },
                "required": ["state"]
            }),
        },
        ToolSpec {
            name: "choice_decision",
            description: "调用决策模型在多个备选项中做出最优选择与分类。适用于方案多选一、分类归因、路由分发等离散选择场景。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "state": {
                        "type": "string",
                        "description": "进行选择所依据的上下文背景、需求目标或当前环境信息"
                    },
                    "instruction": {
                        "type": "string",
                        "description": "选择与分类的目标或准则"
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可供选择的离散选项文本列表"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选：指定决策模型。缺省时自动使用会话或全局绑定的决策模型"
                    }
                },
                "required": ["state", "instruction", "options"]
            }),
        },
        ToolSpec {
            name: "score_decision",
            description: "调用决策模型对目标业务意图理解与交付边界进行量化百分制评分与多维度质检评估。用于第一层级意图理解与复杂需求方案准入审查。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "understanding": {
                        "type": "string",
                        "description": "对用户核心业务意向与诉求细节的简洁精准剖析（只描述用户要什么，严禁提及内部工具名、协作者或执行流水线）"
                    },
                    "plan": {
                        "type": "string",
                        "description": "业务交付目标与交付边界/合理默认假设（例如交付规格、视觉风格、默认尺寸等业务约定；严禁提及内部底层工具调用与协作者名录）"
                    },
                    "state": {
                        "type": "string",
                        "description": "可选：待评估的内容、方案或补充上下文"
                    },
                    "instruction": {
                        "type": "string",
                        "description": "可选：评分目标与评价维度说明（缺省时自动使用意图理解精准性与业务合理性审查准则）"
                    },
                    "rubric": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选：量化评分量表或打分标准参考项"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选：指定决策模型。缺省时自动使用会话或全局绑定的决策模型"
                    }
                }
            }),
        },
        // ---------- 临时空间专用（普通会话不下发，见 agent.rs run_once 的 specs 过滤） ----------
        ToolSpec {
            name: "temp_status",
            description: "查看当前临时空间状态：项目清单（key/名称/临时路径）、各项目变更文件数、已保存的快照。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({ "type": "object", "properties": {} }),
        },
        ToolSpec {
            name: "temp_changes",
            description: "列出临时空间中指定项目相对基线的全部变更文件（含增删行数）。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "项目 key 或名称（temp_status 可查），默认主项目"}
                }
            }),
        },
        ToolSpec {
            name: "temp_diff",
            description: "查看临时空间中单个变更文件的 diff（基线 vs 当前副本，±3 行上下文分块）。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "temp_changes 返回的相对路径"},
                    "project": {"type": "string", "description": "项目 key 或名称，默认主项目"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "temp_snapshot",
            description: "仅用于临时空间内部：为当前临时空间的修改状态保存备份快照（恢复点）。【注意：本工具不是创建临时空间，临时空间由用户在界面左侧栏发起】。在临时空间中做高风险或批量修改前，可用它留存备份快照，后续可通过 temp_restore 回滚到该状态。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "label": {"type": "string", "description": "快照/恢复点标签名（建议简短英文或数字，如 before-refactor）"}
                }
            }),
        },
        ToolSpec {
            name: "temp_restore",
            description: "把临时空间恢复到基线（丢弃全部未提交修改）或指定快照。只影响临时副本，不动原目录；已合并回原目录的内容不会被撤销。危险操作，需用户逐次审批。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "enum": ["baseline"], "description": "baseline = 恢复到基线"},
                    "snapshot": {"type": "string", "description": "快照名（temp_status 列出，可只写到时间戳前缀）；提供时优先生效"}
                }
            }),
        },
        ToolSpec {
            name: "temp_merge",
            description: "把临时空间的全部变更写回各项目原目录（冲突走 AI 智能合并）。不可逆且影响用户原始目录：务必在任务完成、验证通过并向用户说明后调用。",
            risk: Risk::Write,
            scope: ToolScope::Universal,
            schema: json!({ "type": "object", "properties": {} }),
        },
        ToolSpec {
            name: "lookup_tool",
            description: "查询工具（特别是扩展工具目录中的专业工具，如子任务编排、浏览器自动化、长期记忆等）的详细功能说明与完整 JSON 参数 Schema。当你需要调用未列出完整参数的工具且不确定字段时，请先调用此工具查询。",
            risk: Risk::ReadOnly,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "tool_name": {
                        "type": "string",
                        "description": "需要查询的工具名称，例如 'spawn_subagent', 'record_memory', 'browser_navigate' 等"
                    }
                },
                "required": ["tool_name"]
            }),
        },
        ToolSpec {
            name: "call_extended_tool",
            description: "按需调用扩展工具目录中的专业工具（如浏览器操作 browser_*、协作者委派 dispatch_collaborator、长期记忆 record_memory、网页抓取 fetch_web_page 等）。请将目标工具的参数放置在 `tool_params` 对象中传入。若不确定入参，可传 tool_params: {\"help\": true} 查看该工具的完整参数规范与使用说明。",
            risk: Risk::Execute,
            scope: ToolScope::Universal,
            schema: json!({
                "type": "object",
                "properties": {
                    "tool_name": {
                        "type": "string",
                        "description": "要调用的扩展工具名称，如 'browser_navigate', 'dispatch_collaborator', 'record_memory', 'fetch_web_page' 等"
                    },
                    "tool_params": {
                        "type": "object",
                        "description": "传递给扩展工具的入参对象。若传 {\"help\": true} 则直接返回该工具的入参规范与使用说明。"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "（兼容别名，推荐使用 tool_params）传递给扩展工具的入参对象。"
                    }
                },
                "required": ["tool_name"]
            }),
        },
    ]
}
