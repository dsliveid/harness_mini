pub mod command;
pub mod command_job;
pub mod file;
pub mod helpers;
pub mod registry;
pub mod search;
pub mod skills_memory_plan;
pub mod specs;
pub mod subagent;
pub mod temp;
#[cfg(test)]
pub mod tests;
pub mod types;
pub mod web;

// Re-export public types and functions
pub use command::{assign_pid_to_job, kill_process_tree};
pub use file::record_file_snapshot_raw;
pub use helpers::{inside_workspace, is_high_danger};
pub use registry::ToolRegistry;
pub use specs::tool_specs;
pub use types::{CanonicalToolCall, HostCtx, PartialCb, Risk, Tool, ToolCtx, ToolScope, ToolSpec, TEMP_TOOL_NAMES};

use serde_json::Value;
use std::sync::OnceLock;

static GLOBAL_REGISTRY: OnceLock<ToolRegistry> = OnceLock::new();

pub fn global_registry() -> &'static ToolRegistry {
    GLOBAL_REGISTRY.get_or_init(ToolRegistry::new)
}

pub async fn execute(
    name: &str,
    args: &Value,
    ctx: &ToolCtx,
    on_partial: PartialCb<'_>,
) -> Result<String, String> {
    global_registry().execute(name, args, ctx, on_partial).await
}

pub(crate) async fn dispatch_static(
    name: &str,
    args: &Value,
    ctx: &ToolCtx,
    on_partial: PartialCb<'_>,
) -> Result<String, String> {
    match name {
        "read_file" => file::read_file(args, ctx).await,
        "list_dir" => file::list_dir(args, ctx).await,
        "file_outline" => file::file_outline(args, ctx).await,
        "glob" => search::glob(args, ctx).await,
        "grep" => search::grep(args, ctx).await,
        "write_file" => file::write_file(args, ctx).await,
        "edit_file" => file::edit_file(args, ctx).await,
        "run_command" => command::run_command(args, ctx, on_partial).await,
        "wait_command" => command::wait_command(args, ctx).await,
        "poll_command" => command::poll_command(args, ctx).await,
        "kill_command" => command::kill_command(args, ctx).await,
        "list_command_jobs" => command::list_command_jobs(ctx).await,
        "fetch_web_page" => web::fetch_web_page(args, ctx).await,
        "browser_navigate" => crate::browser::browser_navigate(args, ctx).await,
        "browser_batch" => crate::browser::browser_batch(args, ctx).await,
        "browser_get_debug_state" => crate::browser::browser_get_debug_state(ctx).await,
        "browser_screenshot" => crate::browser::browser_screenshot(args, ctx).await,
        "browser_close" => crate::browser::browser_close(ctx).await,
        "save_browser_flow" => crate::browser::save_browser_flow(args, ctx).await,
        "load_browser_flow" => crate::browser::load_browser_flow(args, ctx).await,
        "list_browser_flows" => crate::browser::list_browser_flows(args, ctx).await,
        "browser_set_secret" => crate::browser::browser_set_secret(args, ctx).await,
        // ── 虚拟桌面（隐藏桌面隔离 + 抓图 + 注入）：9 个工具入口 ──
        // 全部委托 desktop::api，工具层只做路由，不掺业务判断。
        "desktop_probe" => crate::desktop::desktop_probe(args, ctx).await,
        "desktop_launch" => crate::desktop::desktop_launch(args, ctx).await,
        "desktop_snapshot" => crate::desktop::desktop_snapshot(args, ctx).await,
        "desktop_screenshot" => crate::desktop::desktop_screenshot(args, ctx).await,
        "desktop_batch" => crate::desktop::desktop_batch(args, ctx).await,
        "desktop_get_debug_state" => crate::desktop::desktop_get_debug_state(args, ctx).await,
        "desktop_close" => crate::desktop::desktop_close(args, ctx).await,
        "desktop_abort" => crate::desktop::desktop_abort(args, ctx).await,
        "desktop_list_sessions" => crate::desktop::desktop_list_sessions(args, ctx).await,
        "todo" => Ok("ok".to_string()),
        "list_skills" => skills_memory_plan::list_skills_tool(ctx).await,
        "save_skill" => skills_memory_plan::save_skill_tool(args, ctx).await,
        "run_skill" => skills_memory_plan::run_skill_tool(args, ctx, on_partial).await,
        "record_memory" => skills_memory_plan::record_memory_tool(args, ctx).await,
        "read_memory" => skills_memory_plan::read_memory_tool(args, ctx).await,
        "diagnose_session" => skills_memory_plan::diagnose_session_tool(args, ctx).await,
        "compact_context" => skills_memory_plan::compact_context_tool(args, ctx).await,
        "control_long_task" => skills_memory_plan::control_long_task_tool(args, ctx).await,
        "create_plan" => skills_memory_plan::create_plan_tool(args, ctx).await,
        "update_plan" => skills_memory_plan::update_plan_tool(args, ctx).await,
        "switch_plan" => skills_memory_plan::switch_plan_tool(args, ctx).await,
        "read_plan" => skills_memory_plan::read_plan_tool(args, ctx).await,
        "list_plans" => skills_memory_plan::list_plans_tool(args, ctx).await,
        "spawn_subagent" | "spawn_subprocess" => subagent::spawn_subagent_tool(args, ctx).await,
        "get_subagent_status" => subagent::get_subagent_status_tool(args, ctx).await,
        "wait_subagents" | "wait_subprocesses" => subagent::wait_subagents_tool(args, ctx).await,
        "stop_subagent" | "stop_subprocess" => subagent::stop_subagent_tool(args, ctx).await,
        "resume_subagent" | "resume_subprocess" => subagent::resume_subagent_tool(args, ctx).await,
        "reject_subagent" | "reject_subprocess" => subagent::reject_subagent_tool(args, ctx).await,
        "dispatch_collaborator" => subagent::dispatch_collaborator_tool(args, ctx).await,
        "wait_collaborators" => subagent::wait_collaborators_tool(args, ctx).await,
        "get_collaborators" => subagent::get_collaborators_tool(ctx).await,
        "generate_image" => skills_memory_plan::generate_image_tool(args, ctx).await,
        "recognize_image" => skills_memory_plan::recognize_image_tool(args, ctx).await,
        "judge_decision" => skills_memory_plan::judge_decision_tool(args, ctx).await,
        "choice_decision" => skills_memory_plan::choice_decision_tool(args, ctx).await,
        "score_decision" => skills_memory_plan::score_decision_tool(args, ctx).await,
        "temp_status" => temp::temp_status(ctx).await,
        "temp_changes" => temp::temp_changes(args, ctx).await,
        "temp_diff" => temp::temp_diff(args, ctx).await,
        "temp_snapshot" => temp::temp_snapshot(args, ctx).await,
        "temp_restore" => temp::temp_restore(args, ctx).await,
        "temp_merge" => temp::temp_merge(ctx).await,
        "lookup_tool" => {
            let target_name = args
                .get("tool_name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "缺少必需参数 `tool_name`".to_string())?;

            if let Some(s) = global_registry().get_tool_spec(target_name).await {
                Ok(registry::format_tool_doc(&s))
            } else {
                Err(format!("未找到工具 `{target_name}`。请核对工具名称是否正确。"))
            }
        },
        "call_extended_tool" => {
            let target_name = args
                .get("tool_name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "缺少必需参数 `tool_name`".to_string())?;
            let mut sub_args = args
                .get("tool_params")
                .or_else(|| args.get("arguments"))
                .or_else(|| args.get("payload"))
                .or_else(|| args.get("target_args"))
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));

            // 确定性拍平（Defensive Flattening）：
            // 1. 若 sub_args 内部由于模型幻觉继续嵌套 arguments/tool_params/payload，递归提取并合并至顶层
            if let Some(map) = sub_args.as_object_mut() {
                for nested_key in ["tool_params", "arguments", "payload", "target_args"] {
                    if let Some(nested_val) = map.remove(nested_key) {
                        if let Some(nested_map) = nested_val.as_object() {
                            for (k, v) in nested_map {
                                map.entry(k).or_insert(v.clone());
                            }
                        }
                    }
                }
            }

            // 2. 若模型将部分业务参数（如 title/task 等）放在顶层与 tool_name 平级，将其补充合并进 sub_args
            if let Some(args_map) = args.as_object() {
                if let Some(sub_map) = sub_args.as_object_mut() {
                    for (k, v) in args_map {
                        if k != "tool_name" && k != "tool_params" && k != "arguments" && k != "payload" && k != "target_args" {
                            sub_map.entry(k.clone()).or_insert(v.clone());
                        }
                    }
                }
            }

            if sub_args.get("help").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(s) = global_registry().get_tool_spec(target_name).await {
                    return Ok(registry::format_tool_doc(&s));
                } else {
                    return Err(format!("未在扩展工具目录中找到工具 `{target_name}`"));
                }
            }

            let exec_result = if target_name == "call_extended_tool" {
                Err("禁止嵌套递归调用 `call_extended_tool`".to_string())
            } else {
                Box::pin(execute(target_name, &sub_args, ctx, on_partial)).await
            };

            match exec_result {
                Ok(res) => Ok(res),
                Err(err) => {
                    if let Some(s) = global_registry().get_tool_spec(target_name).await {
                        Err(format!(
                            "执行失败: {}\n\n【工具 `{}` 参数规范与纠错指引】\n功能描述：{}\n参数 Schema：\n```json\n{}\n```\n请核对必填参数并修正后重试。",
                            err,
                            target_name,
                            s.description,
                            serde_json::to_string_pretty(&s.schema).unwrap_or_default()
                        ))
                    } else {
                        Err(format!("执行失败: {}", err))
                    }
                }
            }
        },
        _ => Err(format!("未知工具: {name}")),
    }
}
