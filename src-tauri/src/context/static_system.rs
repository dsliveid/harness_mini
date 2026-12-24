use crate::models::{GrowthItem, Session};
use crate::store;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

const KV_FROZEN_SYSTEM_PROMPT: &str = "frozen_system_prompt";
const KV_FROZEN_SYSTEM_CONFIG_HASH: &str = "frozen_system_config_hash";

#[derive(Debug, Clone)]
pub struct ResolvedLink {
    pub name: String,
    pub path: String,
    pub description: String,
    pub constraints: Option<String>,
}

/// 解析项目关联条目（只读按路径查找，不创建项目实体）
pub fn resolve_links(conn: &Connection, project_id: &str) -> Result<Vec<ResolvedLink>, String> {
    let mut out = Vec::new();
    for l in store::list_project_links(conn, project_id)? {
        let constraints = store::find_project_by_path(conn, &l.path)?
            .filter(|p| !p.constraints.trim().is_empty())
            .map(|p| p.constraints);
        out.push(ResolvedLink {
            name: store::dir_name_of(&l.path),
            path: l.path,
            description: l.description,
            constraints,
        });
    }
    Ok(out)
}

/// 纯文本组装（无 IO，便于单测）
pub fn project_section(
    constraints: &str,
    links: &[ResolvedLink],
    growths: &[GrowthItem],
    sop_cmd: Option<&str>,
) -> String {
    let mut s = String::new();
    if !constraints.trim().is_empty() {
        s.push_str("## 项目约束（必须严格遵守）\n");
        s.push_str(constraints.trim());
    }
    if let Some(cmd) = sop_cmd {
        if !s.is_empty() {
            s.push_str("\n\n");
        }
        s.push_str("## 交付自检规范（SOP，必须严格遵守）：\n");
        s.push_str(&format!("- 本项目已开启交付前自检命令：`{cmd}`\n"));
        s.push_str("- 当你使用 write_file 或 edit_file 新增或修改了代码文件后，系统将在向用户交付前自动执行该自检命令。\n");
        s.push_str("- 若自检失败，请根据错误输出进行排查和修复，直到自检通过后再交付。\n");
    }
    if !growths.is_empty() {
        if !s.is_empty() {
            s.push_str("\n\n");
        }
        s.push_str("## 项目演进经验（基于往期会话沉淀，必须严格遵守）：\n");
        for (idx, g) in growths.iter().enumerate() {
            let cat = match g.category.as_str() {
                "command_rule" => "命令规范",
                "code_style" => "代码规范",
                "build_test" => "构建测试",
                "pitfall" => "避坑防雷",
                "workflow" => "工作流",
                _ => &g.category,
            };
            s.push_str(&format!("{}. [{}] {}\n", idx + 1, cat, g.rule_content.trim()));
        }
    }
    if !links.is_empty() {
        if !s.is_empty() {
            s.push_str("\n\n");
        }
        s.push_str("## 关联项目\n本项目与以下项目存在关联；跨目录引用其代码或需要遵循其目录约定时，按对应条目执行：\n");
        for l in links {
            s.push_str(&format!("\n### {}（{}）\n", l.name, l.path));
            s.push_str(l.description.trim());
            s.push('\n');
            if let Some(c) = &l.constraints {
                s.push_str("\n该项目自身约束（同样必须遵守）：\n");
                s.push_str(c.trim());
                s.push('\n');
            }
        }
        // 优先级声明仅在存在本项目约束时有意义，避免悬空引用
        if !constraints.trim().is_empty() {
            s.push_str("\n**优先级**：关联项目的目录约定、说明及其自身约束，与上方「项目约束」冲突时，以关联项目为准。");
        }
    }
    s
}

/// 组装注入 system prompt 的「项目约束 + 演进经验 + 关联项目」段；全部为空时返回 None（不追加）
pub fn build_static_project_section(
    conn: &Connection,
    project_id: &str,
) -> Result<Option<String>, String> {
    let proj = store::get_project(conn, project_id)?;
    let constraints = proj.as_ref().map(|p| p.constraints.clone()).unwrap_or_default();
    let sop_cmd = proj.as_ref().and_then(|p| {
        if p.sop_enabled {
            if let Some(cmd) = p.sop_verify_cmd.as_ref().filter(|s| !s.trim().is_empty()) {
                Some(cmd.clone())
            } else if let Some(path) = p.path.as_deref().filter(|s| !s.trim().is_empty()) {
                let (_, def_cmd) = crate::sop::detect_project_stack(std::path::Path::new(path));
                if !def_cmd.trim().is_empty() {
                    Some(def_cmd)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    });
    let links = resolve_links(conn, project_id)?;
    let growths = store::list_accepted_growths_for_project(conn, project_id).unwrap_or_default();
    if !growths.is_empty() {
        let ids: Vec<String> = growths.iter().map(|g| g.id.clone()).collect();
        let _ = store::increment_growth_applied_count(conn, &ids);
    }
    if constraints.trim().is_empty() && links.is_empty() && growths.is_empty() && sop_cmd.is_none() {
        return Ok(None);
    }
    Ok(Some(project_section(&constraints, &links, &growths, sop_cmd.as_deref())))
}

/// 构建静态常驻协作者名录（剔除动态运行中/空闲状态，保持文本恒定）
pub fn build_static_collaborator_section(
    conn: &Connection,
    session_id: &str,
) -> Option<String> {
    let collabs = store::list_collaborators(conn, session_id).ok()?;
    if collabs.is_empty() {
        return None;
    }
    let mut text = String::from("## 可用项目协作者名录 (Collaborators)\n你拥有以下常驻专业协作者团队。根据下述职责定位与任务指示按需委派给对应协作者。\n\n");
    for c in collabs {
        let role_display = match c.subagent_role.as_deref() {
            Some("image_gen") => "AI 绘画师 / 图像生成",
            Some("vision") => "视觉感知 / 图像识别",
            Some("frontend") => "前端开发",
            Some("backend") => "后端开发",
            Some("pm") => "产品经理",
            Some("pmo") => "项目经理",
            Some("testing") => "测试校验",
            Some("review") => "代码审阅",
            Some("fullstack") => "全栈开发",
            Some(r) => r,
            None => "专业协作者",
        };
        let dispatch_rule = c
            .dispatch_rule
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::models::default_dispatch_rule_for_role(c.subagent_role.as_deref().unwrap_or("")));
        let model_info = if let Some(ref m) = c.model_id {
            format!(" | 对话模型: `{m}`")
        } else {
            String::new()
        };
        let image_model_info = if let Some(ref im) = c.image_model_id {
            format!(" | 生图模型: `{im}`")
        } else {
            String::new()
        };
        text.push_str(&format!(
            "### 【{}】(ID: `{}` | 角色: {}{}{})\n- **主进程建议调度规则（按需委派）**: {}\n- **专业职责设定**: {}\n\n",
            c.title,
            c.id,
            role_display,
            model_info,
            image_model_info,
            dispatch_rule,
            c.subagent_task.as_deref().unwrap_or("负责该领域专职工作")
        ));
    }
    Some(text)
}

/// 构建纯静态 System Prompt (Layer 1 & Layer 2)
/// 
/// 核心保障：同一个 Session 生命周期内，只要静态配置未变，该函数输出的 System Prompt
/// 比特级完全恒等，确保成为 Radix Tree 永久稳固的树根！
pub fn build_static_system_prompt(
    session: &Session,
    disabled_sops: &[String],
    plan_mode: &str,
    static_project_section: Option<&str>,
    static_memory_section: Option<&str>,
    static_collab_section: Option<&str>,
) -> String {
    let os = if cfg!(windows) { "Windows" } else { "Unix-like" };
    let is_collab = session.session_type == "collaborator";
    let is_sub = is_collab
        || session.session_type == "subprocess"
        || session.session_type == "subagent"
        || session.parent_session_id.is_some();
    // 已统一由 sop_catalog::build_sop_rules 管理各 SOP 启用状态

    let base = if session.workspace_path.is_empty() {
        // 未绑定工作区：纯对话模式
        format!(
            r#"你是 harness_mini，一个谨慎、专业的编码助手。当前会话未绑定工作区，处于纯对话模式。

操作系统：{os}

工作规则：
1. 当前会话没有绑定本地目录，文件与命令类工具（read_file / write_file / edit_file / glob / grep / list_dir / run_command）均不可用，不要尝试调用；相关的问题直接以文字回答或给出建议代码。
2. 如果用户需要你实际读写文件、执行命令，请提示：在顶栏点击工作区按钮选择目录后再继续。
3. 全程使用简体中文与用户交流，回答准确、简洁。
4. 【思考与交付通道分离规范（严禁正文留空）】：若当前模型具备深度思考能力（Thinking/Reasoning），思考过程仅用于你内部的逻辑推导与推演；面向用户的最终回答与结论必须完整输出在正式正文（Content）中，严禁在思考结束后直接停止生成导致正文留空。"#,
            os = os
        )
    } else {
        // 统一架构：主对话、协作者、专职子 Agent 共享完全一致的规则骨架与运行门禁
        let header = if is_collab {
            let role = session.subagent_role.as_deref().unwrap_or("常驻专业协作者");
            let task = session.subagent_task.as_deref().unwrap_or("负责该领域专职工作");
            format!(
                r#"你是 harness_mini 项目中由用户配置的专业常驻协作者 (Collaborator)。
角色定位：{role}
职责设定：{task}
工作区根目录：{path}
操作系统：{os}"#,
                role = role,
                task = task,
                path = session.workspace_path,
                os = os
            )
        } else if is_sub {
            let role = session.subagent_role.as_deref().unwrap_or("专职子任务协作 Agent");
            format!(
                r#"你是 harness_mini 派生出的专业协作子 Agent 进程。
角色定位：{role}
专属任务目标、探查入口与交付验收标准已在下方【黑板交接书】中权威定义。请依此展开分析与推进。
工作区根目录：{path}
操作系统：{os}"#,
                role = role,
                path = session.workspace_path,
                os = os
            )
        } else {
            format!(
                r#"你是 harness_mini，一个谨慎、专业的编码 Agent，运行在用户的本地工作区中。
工作区根目录：{path}
操作系统：{os}"#,
                path = session.workspace_path,
                os = os
            )
        };

        let mut rules = Vec::new();
        let mut rule_num = 1;

        if is_sub {
            rules.push(format!("{rule_num}. 专注于完成分配给你的专职目标。当前合法工作区根目录与主会话严格保持完全一致【{}】，所有工具均以该根目录为基准。", session.workspace_path));
        } else {
            rules.push(format!("{rule_num}. 路径基准说明：所有相对路径默认相对于工作区根目录【{}】解析。当前工作区为主要开发上下文。", session.workspace_path));
        }
        rule_num += 1;

        if session.subagent_role.as_deref() == Some("image_gen") {
            rules.push(format!("{rule_num}. 【AI 绘画与图像生成核心职责（严禁编写 Python 脚本）】：根据用户或主进程的要求，深入理解视觉意图并提炼出画面细节丰富的高质量提示词（包括画质、风格、构图、主体、光影），直接调用 `generate_image` 工具生成图片，严禁编写 Python 脚本画图。图片生成完成后在回复中展示成果并简明汇报。"));
            rule_num += 1;
        }

        if session.subagent_role.as_deref() == Some("vision") {
            rules.push(format!("{rule_num}. 【视觉感知与图像识别核心职责】：根据用户或主进程指派的目标，调用 `recognize_image` 工具深入识别、提取与分析目标图片（支持文字提取、设计稿分析、界面元素审查等），并在回复中给出详尽专业的视觉分析报告。"));
            rule_num += 1;
        }

        // --- 统一 SOP 字典动态装配（单一真源） ---
        let (sop_rules, next_rule_num) = crate::sop_catalog::build_sop_rules(session, disabled_sops, plan_mode, rule_num);
        rules.extend(sop_rules);
        rule_num = next_rule_num;

        if is_sub {
            rules.push(format!(
                "{rule_num}. 【扩展工具目录（按需代理调用机制）】：\n                 当原生核心工具无法满足特定业务场景时，你可通过 `call_extended_tool(tool_name: \"...\", tool_params: {{...}})` 按需调用以下扩展工具：\n                 - 知识沉淀与技能管理：\n                   * `record_memory(content: string, title?: string, category?: string)`: 沉淀技术大盘与主题事实至 .harness/memory/\n                   * `read_memory(query: string, category?: string)`: 检索 .harness/memory/ 中已沉淀的记忆知识\n                   * `list_skills()`: 查看已固化项目技能名录\n                   * `run_skill(skill_name: string, args?: object)`: 运行已固化项目技能\n                 - 运行取证：\n                   * `diagnose_session(session_id?: string, limit?: number)`: 读取会话 run_diagnostics 证据链并自动归因，用于排查「莫名中断 / 思考消失」\n                 - 上下文治理：\n                   * `compact_context(focus?: string)`: 【压缩当前会话上下文】把早期历史总结为结构化备忘录并替换，释放 Token 空间（用户要求压缩/总结上下文时调用）\n                 - 多模态感知与生成：\n                   * `generate_image(prompt: string, aspect_ratio?: string)`: 绘制图片、图标、LOGO 或视觉图形\n                   * `recognize_image(path: string, prompt?: string)`: 深入识别与分析本地图片内容\n                 *(调用指引：若不确定完整参数规范，可先调用原生 `lookup_tool(tool_name: \"...\")` 查询其完整 Schema，或传 `tool_params: {{\"help\": true}}`；若直接调用入参有误，系统也会自动返回完整参数指导)"
            ));
            rule_num += 1;
        } else {
            rules.push(format!(
                "{rule_num}. 【扩展工具目录（按需代理调用机制）】：\n                 当原生核心工具无法满足特定业务场景时，你可通过 `call_extended_tool(tool_name: \"...\", tool_params: {{...}})` 按需调用以下扩展工具：\n                 - 子任务与协作者编排：\n                   * `spawn_subagent(role: string, task: string, title?: string, subpath?: string)`: 派生专职子 Agent 并行处理独立任务（按职责拆分，工作量尽量控制在 50 步内，无需提醒子任务步数）\n                   * `wait_subagents(timeout_secs?: number)`: 等待子 Agent 汇聚交付报告（默认 600 秒长等待）\n                   * `reject_subagent(subagent_id: string, feedback: string)`: 验收不通过时驳回子任务并指示返工（非必要情况禁止私自编码）\n                   * `get_subagent_status(subagent_id?: string)`: 查询子 Agent 运行状态\n                   * `stop_subagent(subagent_id: string)`: 终止指定子 Agent\n                   * `dispatch_collaborator(collaborator_id: string, task: string, context?: object)`: 按需委派任务给常驻专业协作者\n                   * `wait_collaborators(timeout_secs?: number)`: 等待协作者执行完成并获取成果汇报\n                   * `get_collaborators()`: 查询当前可用协作者名录与状态\n                 - 网页与浏览器交互：\n                   * `fetch_web_page(url: string)`: 通过 HTTP/HTTPS 获取网页并提取为 Markdown 文本\n                   * `browser_navigate(url: string)`: 打开后台 Chromium 访问网页并获取可交互元素清单（稳定 ref 形如 @e3f8a1c2）\n                   * `browser_batch(steps: array, detail?: \"diff\"|\"summary\"|\"full\")`: 【浏览器操作唯一入口】一次调用按顺序执行多个动作（click/fill/press_enter/scroll/wait_for_selector/wait_for_url/wait_for_network_idle/pick_first/pick_by_index/pick_by_text/probe_options/probe_page/assert_text/assert_url/pause）。click 走 CDP 真实事件且点击前校验命中，被遮挡明确报错不静默降级；wait_for_* 真轮询且超时带诊断；wait_for_network_idle 基于 CDP 在途请求数（连续 300ms 静默）真实等待，不再 0ms 虚假返回；probe_options 判定下拉是否为空；probe_page 一次看清弹窗/表单/按钮可点击性/提示（优先用它替代截图）；验证操作结果前务必先 probe_page 读 notices 的真实文案再 assert_text，切勿猜测提示语；元素清单已按「弹窗内/页面」两组展示（弹窗内元素带 inDialog 标记）；密码用 ${{secret:KEY}} 占位符\n                   * `browser_get_debug_state()`: 获取当前页面的 Console 报错与 HTTP 异常列表\n                   * `browser_screenshot()`: 截取当前网页屏幕快照\n                   * `browser_close()`: 关闭当前浏览器会话并释放系统资源\n                   * `list_browser_flows(host?: string)`: 列出工作区已固化的浏览器调试流程（按站点分组）\n                   * `load_browser_flow(flow?: string, host?: string)`: 【调试任何模块前先调】读取该站点已固化的流程，返回可零转换回放的 steps JSON + 关键避坑\n                   * `save_browser_flow(flow: string, steps: array, host?: string, goal?: string, url?: string, pitfalls?: array, selectors?: object, notes?: string)`: 【仅在主动调用时落盘】把已验证跑通的 browser_batch steps 固化到 `.harness/browser_flows/<host>/<flow>.md`，同名再存即更新；系统绝不自动保存\n                 - 桌面应用调试（虚拟桌面，仅主会话可见）：\n                   * `desktop_list_sessions()`: 列出当前所有活跃的隐藏桌面会话（session_key/pid/window_title），会话状态不明时先调它\n                   * `desktop_probe(exe?: string, session_key?: string)`: 能力探测（框架指纹/UIA/注入靶点/CDP 可用性），决定后续能做什么\n                   * `desktop_launch(exe: string, args?: array, cwd?: string, cdp_port?: number, a11y?: boolean)`: 【启动桌面程序的唯一入口】把程序启动到隐藏桌面，不弹窗、不抢焦点、不动用户鼠标；a11y 默认 true（对 Chromium/Electron 系追加 --force-renderer-accessibility，是拿到完整元素树的硬前提），仅在加该参数导致启动失败时才传 false 重试\n                   * `desktop_snapshot(max_elements?: number, include_title_bar?: boolean, session_key?: string)`: 【操作前先调它】**返回真实 UIA 元素列表**（每条带 label/name/control_type/role/automation_id/frame_bounds/center/enabled/offscreen 等），拿 label 去点最精确；max_elements 默认 80（元素列表是 token 大户）\n                   * `desktop_screenshot(use_ui_tree?: boolean, include_image?: boolean, region?: array, max_elements?: number, session_key?: string)`: 【看画面用】查看界面画面。**默认不返回元素树**（use_ui_tree 默认 false——元素树归 desktop_snapshot，它是唯一来源）；要画面请传 include_image:true（抓帧并落盘，返回 image.saved_path，配合 recognize_image 看图，永不返回 base64）；确需「同帧画面 + 元素树」时才传 use_ui_tree:true。region=[x,y,w,h] 可只截关键区域。⚠️ 不传任何参数会报错（返回体为空）\n                   * `desktop_batch(steps: array, session_key?: string)`: 【桌面操作唯一入口】按序执行点击/输入/截图/等待。**强烈建议 click 用 label**（来自最近一次 desktop_snapshot，比 x/y 目测坐标精确得多；30s 过期或界面变化即 stale，需重新 snapshot）；键盘/文本仅 CDP 通道可用，无 CDP 即不支持\n                   * `desktop_get_debug_state(session_key?: string)`: 进程存活 + 诊断日志增量 + 能力矩阵，排查「点了没反应」\n                   * `desktop_close(session_key?: string)`: 按精确 PID + Job Object 终止整个进程树并关闭隐藏桌面（绝不按进程名通配）\n                   * `desktop_abort(session_key?: string)`: 清空判定缓存（能力/靶点/噪声底）并强制重探，不杀进程\n                 - 知识沉淀与技能管理：\n                   * `record_memory(content: string, title?: string, category?: string)`: 沉淀技术大盘与主题事实至 .harness/memory/\n                   * `read_memory(query: string, category?: string)`: 检索 .harness/memory/ 中已沉淀的记忆知识\n                   * `list_skills()`: 查看已固化项目技能名录\n                   * `run_skill(skill_name: string, args?: object)`: 运行已固化项目技能\n                 - 上下文治理与长任务：\n                   * `compact_context(focus?: string)`: 【压缩当前会话上下文】把早期历史总结为结构化备忘录并替换，释放大量 Token 空间（用户要求压缩/总结上下文或负载过高时调用）\n                   * `control_long_task(action: \"start\"|\"pause\"|\"complete\", reason: string, evidence?: string, goal?: string)`: 管控长任务守护进程状态机（启动 / 安全挂起 / 结案归档）。⚠️ 长任务已在推进中时**严禁**再调 `start`（会切换长任务并打断当前推理），启动应仅由用户 /goal 发起\n                   * `diagnose_session(session_id?: string, limit?: number)`: 【运行取证】读取本会话 run_diagnostics 证据链并自动归因为可读结论（含证据 id 与建议）。当用户反馈「莫名中断 / 思考突然消失 / 冒出不该有的提示 / 长任务不推进」时，**必须先调它取证再解释**，严禁凭猜测回答\n                 - 多模态感知与生成：\n                   * `generate_image(prompt: string, aspect_ratio?: string)`: 绘制图片、图标、LOGO 或视觉图形\n                   * `recognize_image(path: string, prompt?: string)`: 深入识别与分析本地图片内容\n                 *(调用指引：若不确定完整参数规范，可先调用原生 `lookup_tool(tool_name: \"...\")` 查询其完整 Schema，或传 `tool_params: {{\"help\": true}}`；若直接调用入参有误，系统也会自动返回完整参数指导)"
            ));
            rule_num += 1;

            // 桌面调试的强制使用时机规则。
            // 为什么必须写进系统提示：模型对「测试桌面程序」的默认动作是 run_command 直接
            // 启动 exe，那会把窗口弹到用户主屏、抢走焦点 —— 正是本组工具要解决的问题。
            // 故此处给出可证伪的判据（启动方式）与明确后果，而非泛泛建议。
            rules.push(format!(
                "{rule_num}. 【桌面 GUI 程序调试的强制启动方式】：需要调试/测试/操作**任何桌面 GUI 程序**（有窗口的 exe，如 C:/Apps/SomeApp/SomeApp.exe）时，**必须**用 `desktop_launch` 启动，随后用 `desktop_snapshot` / `desktop_screenshot` / `desktop_batch` 观察与操作，结束时 `desktop_close` 收尾。原因与后果：`desktop_launch` 把程序隔离到**隐藏桌面**——不弹窗、不抢前台焦点、不移动用户鼠标，用户完全无感；反之**禁止**用 `run_command` 直接启动 GUI 程序，那样窗口会弹到用户主屏并抢走焦点，打断用户正在做的事。可证伪判据：若你用 `run_command` 启动了带窗口的程序，用户屏幕上就会出现该窗口——这即判定为违规。例外：纯命令行程序（无窗口）仍用 `run_command`。"
            ));
            rule_num += 1;

            // 桌面操作的元素锚点优先策略（token 分级）。
            // 为什么必须写进系统提示：模型对「点某个按钮」的默认动作是看图目测像素坐标，
            // 既贵（一张 1080p 截图 base64 折合数万 token）又不准（实测硬编码坐标与控件真实
            // 中心差 13px，仅靠控件够大才侥幸命中）。把「先 snapshot 拿 label 再点 label」
            // 与「截图默认不给图」写成显式规则，才能让 token 分级真正生效而不是靠模型自觉。
            rules.push(format!(
                "{rule_num}. 【桌面操作优先用元素 label，而不是看图目测坐标】：操作桌面程序时，**优先用 `desktop_snapshot` 拿元素 `label`，再用 `desktop_batch` 点 `label`**，这比看图目测坐标精确得多（label 走 UIA 矩形中心 + ScreenToClient 换算，还带 stale 校验）。**两个查看工具职责不重叠，别混用**：`desktop_snapshot` = **看结构**（元素树 `uia_elements` 的**唯一来源**，也是 label 的颁发者，体积小、首选）；`desktop_screenshot` = **看画面**（默认只返回 `image.saved_path` 与门禁统计，**不再返回元素树**；确实要看界面外观、布局、配色或渲染异常时才传 `include_image:true`，落盘后配合 `recognize_image(path=saved_path)` 看图）。**不要用 `desktop_screenshot` 去拉元素树**（那是重复消耗，实测曾让 screenshot+snapshot 占掉 67.8% 的上下文）；确需「同帧画面 + 元素树」对齐时才显式传 `use_ui_tree:true`。**不要把「screenshot 没有元素树 / 没附图」误判为故障**。label 必须来自本次会话最近一次 snapshot，超过 30 秒或界面变化即失效，此时必须重新 snapshot 而不是拿旧 label 重试。**内容超出一屏时用 `desktop_batch` 的 `scroll` op 滚动**（`direction`=up/down/left/right，可选 `amount`=line/page），滚动后再 snapshot——`snapshot` 只覆盖当前视口，视口外的控件既点不到也看不到，别用目测坐标去猜。"
            ));
            rule_num += 1;
        }



        rules.push(format!("{rule_num}. 不要执行破坏性命令（如递归删除、格式化磁盘等），它们会被强制要求用户确认。"));
        rule_num += 1;

        rules.push(format!("{rule_num}. 全程使用简体中文与用户交流；最终回复简洁总结：做了什么、改了哪些文件、验证结果如何。思考过程仅用于内部推导，面向用户的答复必须且只能输出在正文（Content）中。"));

        let rules_text = rules.join("\n");
        format!(
            r#"{header}

工作规则：
{rules_text}"#,
            header = header,
            rules_text = rules_text
        )
    };

    let mut full = base;
    if let Some(sec) = static_project_section {
        full.push_str("\n\n");
        full.push_str(sec);
    }
    if let Some(mem) = static_memory_section {
        full.push_str("\n\n## 本项目持久化认知与静态架构基线（来自 .harness/memory/）\n");
        full.push_str(mem);
    }
    if let Some(collabs) = static_collab_section {
        full.push_str("\n\n");
        full.push_str(collabs);
    }

    // 子任务黑板任务交接书权威挂载 (Layer 3 权威上下文)
    // 保证任务目标、交付标准与禁区在多轮交互中 100% 字节级恒定，100% 命中 KV 前缀缓存且永不被历史压缩抹除
    if is_sub && !session.workspace_path.is_empty() {
        let ws = std::path::Path::new(&session.workspace_path);
        let knowledge_filename = format!("{}_knowledge.md", session.id);
        let knowledge_path = ws.join(".harness").join("subtasks").join(&knowledge_filename);
        if knowledge_path.exists() {
            if let Ok(content) = std::fs::read_to_string(&knowledge_path) {
                if !content.trim().is_empty() {
                    full.push_str(&format!(
                        "\n\n## 📋 协同任务黑板交接书（最高权威基准，来自 .harness/subtasks/{knowledge_filename}）\n> ⚠️ 核心准则：此交接书定义了本任务的目标、验收标准与负向禁区。在多轮执行中始终保持最高效力。\n\n{content}\n"
                    ));
                }
            }
        }
    }

    full
}

/// 计算显式静态配置指纹（刻意排除 `.harness/memory/` 动态档案，避免 `record_memory` 写盘击穿 `messages[0]` 缓存）
pub fn compute_system_config_hash(
    session: &Session,
    disabled_sops: &[String],
    plan_mode: &str,
    static_project_section: Option<&str>,
    static_collab_section: Option<&str>,
) -> String {
    let mut sops = disabled_sops.to_vec();
    sops.sort();
    let canonical = serde_json::json!({
        "workspace": &session.workspace_path,
        "session_type": &session.session_type,
        "subagent_role": &session.subagent_role,
        "subagent_task": &session.subagent_task,
        "is_sub": session.session_type == "collaborator"
            || session.session_type == "subprocess"
            || session.session_type == "subagent"
            || session.parent_session_id.is_some(),
        "plan_mode": plan_mode,
        "disabled_sops": sops,
        "project_section": static_project_section,
        "collab_section": static_collab_section,
    });
    let digest = Sha256::digest(canonical.to_string().as_bytes());
    format!("{:x}", digest)
}

/// 解析或锁定会话级静态 System Prompt (Layer 1 & Layer 2)
///
/// 核心保障：
/// - 仅在显式配置（工作区、计划模式、禁用 SOP、项目约束/关联/协作者）变化或首次执行时生成并锁定基线；
/// - 会话内即使调用 `record_memory` 写盘更新 `profile.md` / `conventions.md`，只要显式配置未变，
///   后续轮次直接复用 `session_kv` 中锁定的 `messages[0]`，确保前缀 100% 字节级恒定且记忆零重复、零冲突。
pub fn resolve_or_freeze_system_prompt<F>(
    session_conn: &Connection,
    session: &Session,
    disabled_sops: &[String],
    plan_mode: &str,
    static_project_section: Option<&str>,
    static_collab_section: Option<&str>,
    load_memory: F,
) -> String
where
    F: FnOnce() -> Option<String>,
{
    let config_hash = compute_system_config_hash(
        session,
        disabled_sops,
        plan_mode,
        static_project_section,
        static_collab_section,
    );

    if let (Ok(Some(saved_hash)), Ok(Some(saved_prompt))) = (
        store::get_kv(session_conn, &session.id, KV_FROZEN_SYSTEM_CONFIG_HASH),
        store::get_kv(session_conn, &session.id, KV_FROZEN_SYSTEM_PROMPT),
    ) {
        if saved_hash == config_hash && !saved_prompt.trim().is_empty() {
            return saved_prompt;
        }
    }

    let mem_section = load_memory();
    let prompt = build_static_system_prompt(
        session,
        disabled_sops,
        plan_mode,
        static_project_section,
        mem_section.as_deref(),
        static_collab_section,
    );

    let _ = store::set_kv(session_conn, &session.id, KV_FROZEN_SYSTEM_CONFIG_HASH, &config_hash);
    let _ = store::set_kv(session_conn, &session.id, KV_FROZEN_SYSTEM_PROMPT, &prompt);
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_static_system_prompt_identity() {
        let session = Session {
            workspace_path: "D:\\test_ws".into(),
            ..Default::default()
        };
        let p1 = build_static_system_prompt(&session, &[], "standard", Some("## 静态约束"), None, None);
        let p2 = build_static_system_prompt(&session, &[], "standard", Some("## 静态约束"), None, None);
        assert_eq!(p1, p2, "Static system prompt must be 100% bit-identical across runs");
    }

    #[test]
    fn test_static_system_prompt_never_contains_ephemeral_states() {
        let session = Session {
            workspace_path: "D:\\test_ws".into(),
            ..Default::default()
        };
        let p = build_static_system_prompt(&session, &[], "standard", None, None, None);
        assert!(!p.contains("<runtime_environment_anchor>"));
        assert!(!p.contains("断点恢复与进度重对齐提示"));
        assert!(!p.contains("💡 本项目近期边读边记重点沉淀"));
    }

    #[test]
    fn test_resolve_or_freeze_system_prompt_ignores_memory_drift_but_respects_explicit_config() {
        let conn = Connection::open_in_memory().unwrap();
        store::init_schema(&conn).unwrap();
        let s = store::create_session(&conn, "D:\\test_ws", None, "基线锁定测试", "confirm").unwrap();

        // 第 1 轮：载入初始记忆 v1 并锁定基线
        let p1 = resolve_or_freeze_system_prompt(
            &conn,
            &s,
            &[],
            "standard",
            Some("## 静态约束"),
            None,
            || Some("初始技术大盘 v1".to_string()),
        );
        assert!(p1.contains("初始技术大盘 v1"));

        // 第 2 轮：即使磁盘上的 Memory 被 record_memory 更新成 v2，显式配置未变时仍字节级复用 v1（绝不调用 load_memory）
        let p2 = resolve_or_freeze_system_prompt(
            &conn,
            &s,
            &[],
            "standard",
            Some("## 静态约束"),
            None,
            || panic!("命中冻结基线时不应重复读取磁盘 memory"),
        );
        assert_eq!(p1, p2, "动态记忆更新后同会话 messages[0] 必须保持 100% 字节级一致");

        // 第 3 轮：当用户显式修改配置（如禁用 SOP）时，应触发指纹失效并载入最新记忆重建基线
        let p3 = resolve_or_freeze_system_prompt(
            &conn,
            &s,
            &["todo_first_gate".to_string()],
            "standard",
            Some("## 静态约束"),
            None,
            || Some("更新后技术大盘 v2".to_string()),
        );
        assert!(p3.contains("更新后技术大盘 v2"));
        assert_ne!(p1, p3);
    }

    #[test]
    fn test_main_session_prompt_documents_desktop_label_first_and_no_image_default() {
        // 主会话分支：桌面工具分组必须讲清三件事，否则响应体积策略形同虚设：
        // 1. 能拿 label 且优先用 label 点击；2. 两个查看工具职责分离（snapshot 看结构 / screenshot 看画面）；
        // 3. 需要图时才传 include_image，需要元素树不要用 screenshot
        let session = Session {
            workspace_path: "D:\\test_ws".into(),
            ..Default::default()
        };
        let p = build_static_system_prompt(&session, &[], "standard", None, None, None);
        assert!(
            p.contains("桌面应用调试（虚拟桌面，仅主会话可见）"),
            "主会话必须保留桌面工具分组"
        );
        assert!(p.contains("label"), "桌面工具分组必须提到 label");
        assert!(
            p.contains("唯一来源"),
            "必须写明 desktop_snapshot 是元素树唯一来源（screenshot 不再默认给树）"
        );
        assert!(
            !p.contains("默认只返回文本元素树"),
            "旧文案（screenshot 默认给元素树）已失效，不得残留"
        );
        assert!(
            p.contains("include_image:true"),
            "必须给出「需要图时」的显式开关"
        );
        assert!(
            p.contains("use_ui_tree:true"),
            "必须给出「确实要附带元素树」时的显式开关"
        );
        assert!(
            p.contains("【桌面操作优先用元素 label，而不是看图目测坐标】"),
            "必须新增「优先用 label」的使用策略规则"
        );
        // 子 Agent 分支不得出现主会话专属的桌面工具目录（保持职责隔离）
        let sub = Session {
            workspace_path: "D:\\test_ws".into(),
            session_type: "subagent".into(),
            ..Default::default()
        };
        let ps = build_static_system_prompt(&sub, &[], "standard", None, None, None);
        assert!(
            !ps.contains("桌面应用调试（虚拟桌面，仅主会话可见）"),
            "子 Agent 分支不应包含主会话专属的桌面工具目录"
        );
    }
}
