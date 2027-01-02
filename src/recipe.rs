//! Agent 的装配配方：主会话与 `subagent` 子代理共用同一套本地工具、护栏、确认、撤销与 MCP 网关；
//! 子代理独立上下文、同一工作目录，只把最终结论交回主对话。

use rig::prelude::*;
use rig_agent::agent::{Agent, MultiTurnStreamItem};
use rig_core::completion::ToolAnnotations;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_tools::workspace::Root;
use rig_tools::{Delete, Edit, List, Read, Search, Seen, Shell, Write};
use rig_agent::tool::server::ToolServerHandle;
use futures::StreamExt;
use std::path::PathBuf;

use crate::approval::Approval;
use crate::jobs::Jobs;
use crate::undo::Undo;
use crate::turn::{ContextHook, StatsHandle, SteerQueue};

#[derive(Clone)]
pub(crate) struct Recipe {
    pub(crate) client: rig::providers::openai::OpenAI,
    pub(crate) default_model: String,
    pub(crate) current_model: crate::models::CurrentModel,
    pub(crate) model_ids: Vec<String>,
    pub(crate) preamble: String,
    pub(crate) root: Root,
    pub(crate) cwd: PathBuf,
    pub(crate) handle: ToolServerHandle,
    pub(crate) max_turns: usize,
    pub(crate) max_tokens: Option<u64>,
    pub(crate) params: Option<serde_json::Value>,
    pub(crate) approval: Approval,
    pub(crate) undo: Undo,
    pub(crate) jobs: Jobs,
}

impl Recipe {
    /// 当前应使用的模型标签（`/model` 共享槽优先）；空则回落默认模型。
    pub(crate) fn selected_model(&self) -> String {
        let cur = self.current_model.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if cur.trim().is_empty() { self.default_model.clone() } else { cur }
    }

    /// 装配一个会话：`subagent == true` 时不挂 `subagent` 自己（避免无限套娃），
    /// 自带独立 `Seen` 与 context hook（统计/插话不串到主会话）。
    pub(crate) fn build(&self, subagent: bool) -> Agent {
        let model = self.selected_model();
        let root = self.root.clone();
        let seen = Seen::default();
        let mut shell = Shell::default();
        shell.launcher.cwd = Some(self.cwd.clone());
        let mut preamble_text = self.preamble.clone();
        if subagent {
            preamble_text.push_str("\n\n");
            preamble_text.push_str(include_str!("preamble_subagent.md").trim());
        }
        let approval = self.approval.clone();
        let undo = self.undo.clone();
        let mut builder = AgentBuilder::new(self.client.completion(&model))
            .preamble(&preamble_text)
            .add_hook(ContextHook::new(SteerQueue::default(), StatsHandle::default(), preamble_text.clone()).with_model(self.current_model.clone()).with_tools(self.handle.clone()))
            .tool_server_handle(self.handle.clone())
            .tool(Read { root: root.clone(), seen: seen.clone() })
            .tool(crate::safety::GuardedWrite { inner: Write { root: root.clone(), seen: seen.clone() }, approval: approval.clone(), undo: undo.clone() })
            .tool(crate::safety::GuardedEdit { inner: Edit { root: root.clone(), seen: seen.clone() }, approval: approval.clone(), undo: undo.clone() })
            .tool(crate::guard::GuardedSearch(Search { root: root.clone() }))
            .tool(crate::guard::GuardedList(List { root: root.clone() }))
            .tool(crate::safety::GuardedDelete { inner: Delete { root }, approval, undo })
            .dynamic_tool(crate::guard::shell_tool(shell, self.jobs.clone(), Some(self.approval.clone())))
            .dynamic_tool(crate::mcp_gateway(self.handle.clone()))
            .dynamic_tool(crate::webfetch::web_fetch_tool())
            .dynamic_tool(crate::webfetch::web_search_tool())
            .default_max_turns(self.max_turns);
        for tool in self.jobs.tools() { builder = builder.dynamic_tool(tool); }
        if !subagent { builder = builder.dynamic_tool(subagent_tool(self.clone())); }
        for id in &self.model_ids { builder = builder.model_route(id.clone(), self.client.completion(id)); }
        if let Some(n) = self.max_tokens { builder = builder.max_tokens(n); }
        if let Some(p) = self.params.clone() { builder = builder.additional_params(p); }
        builder.build()
    }
}

fn subagent_tool(recipe: Recipe) -> DynamicTool {
    DynamicTool::new(
        ToolName::new("subagent").expect("合法工具名"),
        "起一个独立上下文的子代理做一整块活：它有自己的思考和工具调用过程，只把最终结论交回主对话。要并行查几路时，在同一条回复里发多个 subagent 调用；传 background: true 可转后台运行并立即返回作业号，跑完自动汇报。",
        serde_json::json!({"type":"object","properties":{
            "task":{"type":"string","description":"交给子代理的完整任务：目标、范围、验收与需要回报什么"},
            "background":{"type":"boolean","description":"true＝转到后台运行，立即返回作业号，跑完自动续跑汇报"}
        },"required":["task"],"additionalProperties":false}),
        move |args| {
            let recipe = recipe.clone();
            Box::pin(async move {
                let task = args.get("task").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("").to_string();
                if task.is_empty() { return Err(ToolExecutionError::invalid_args("缺 task")); }
                let background = args.get("background").and_then(serde_json::Value::as_bool).unwrap_or(false);
                if background {
                    let short: String = task.lines().next().unwrap_or("").chars().take(48).collect();
                    let jobs = recipe.jobs.clone();
                    let id = jobs.spawn_task(&format!("subagent: {short}"), move |buf| async move {
                        let (status, out) = run_subagent(recipe, task).await;
                        *buf.lock().unwrap_or_else(|e| e.into_inner()) = out.into_bytes();
                        status
                    });
                    return Ok(ToolOutput::text(format!("{id} 已在后台启动子代理：{short}\n跑完会自动续跑汇报，也可用 job_output（id={id}）查结果或 job_kill 停止。")));
                }
                let (_, out) = run_subagent(recipe, task).await;
                Ok(ToolOutput::text(out))
            })
        },
    ).with_annotations(ToolAnnotations::default().with_title("Subagent").with_read_only(true))
}

async fn run_subagent(recipe: Recipe, task: String) -> (String, String) {
    let agent = recipe.build(true);
    let mut stream = agent.prompt(task).stream();
    while let Some(item) = stream.next().await {
        match item {
            Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                let out = resp.output();
                let out = if out.trim().is_empty() { "子代理结束，但没有给出文字结论".to_string() } else { out };
                return ("exited: 0".to_string(), out);
            }
            Ok(_) => {}
            Err(e) => return ("failed".to_string(), format!("子代理失败：{e}")),
        }
    }
    ("failed".to_string(), "子代理失败：流结束但没有最终结论".to_string())
}
