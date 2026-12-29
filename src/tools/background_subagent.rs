use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use crate::api::client::{ApiClient, StreamEvent};
use crate::api::types::*;
use crate::app_tools::UnattendedPolicy;
use crate::config::settings::ServerConfig;
use crate::event::AppEvent;
use crate::subagent::AgentSpec;
use crate::tools::catalog::{Catalog, TOOL_INFO};
use crate::tools::exec::{self, ExecEnv};
use crate::tools::policy::Decision;

/// Everything a background subagent needs, snapshotted when it starts.
#[derive(Clone)]
pub struct Context {
    pub server: ServerConfig,
    pub model: String,
    /// Tools for background subagents (no todo, subagent, bg_*, research).
    pub catalog: Arc<Catalog>,
    pub env: ExecEnv,
    /// Same rules as the foreground, but anything that would prompt is
    /// refused: nobody is there to answer.
    pub decide: UnattendedPolicy,
    /// (token budget, save directory) for tool outputs.
    pub output_limits: (u64, Option<std::path::PathBuf>),
    /// The main chat's thinking level and budget.
    pub reasoning_effort: Option<String>,
    pub reasoning_budget: Option<u32>,
}

/// Run one or more subagents to completion inside a background task.
///
/// Each agent gets its own conversation and streams from the LLM in a loop,
/// executing tool calls directly (no event-loop round-trip) until the model
/// produces a final text response.  Progress tokens are forwarded via
/// `BackgroundTaskOutput`; the combined result is sent as
/// `BackgroundTaskDone` when all agents finish.
#[cfg(not(tarpaulin_include))]
pub async fn run_background_subagents(
    agents: Vec<AgentSpec>,
    ctx: Context,
    tx: mpsc::UnboundedSender<AppEvent>,
    label: String,
    mut abort_rx: oneshot::Receiver<()>,
) {
    let run_agents = async {
        // A JoinSet: cancelling drops it, which stops the agents.
        let mut set = tokio::task::JoinSet::new();
        for (i, agent) in agents.into_iter().enumerate() {
            set.spawn(run_single_agent(
                i,
                agent,
                ctx.clone(),
                tx.clone(),
                label.clone(),
            ));
        }

        let mut agent_results: Vec<(usize, Vec<String>, bool)> = Vec::new();
        while let Some(r) = set.join_next().await {
            agent_results.push(
                r.unwrap_or_else(|e| (usize::MAX, vec![format!("[agent failed: {e}]")], false)),
            );
        }
        agent_results.sort_by_key(|(idx, ..)| *idx);
        let success = agent_results.iter().any(|r| r.2);

        let mut combined = String::new();
        for (i, (_, parts, _)) in agent_results.iter().enumerate() {
            combined.push_str(&format!("[agent-{} result]\n", i));
            combined.push_str(&parts.join("\n"));
            combined.push_str("\n\n");
        }
        (combined.trim().to_string(), success)
    };

    tokio::select! {
        (result, success) = run_agents => {
            let _ = tx.send(AppEvent::BackgroundTaskDone { label, result, success });
        }
        _ = &mut abort_rx => {} // cancelled: already recorded
    }
}

/// One tool call inside a background subagent: unwrap use_tool, apply the
/// unattended policy, run, cap the output.
pub async fn run_tool(ctx: &Context, tc: &ToolCall, label: &str) -> (ToolCall, String, bool) {
    let tc = match ctx.catalog.unwrap_use_tool(tc) {
        Ok(Some(inner)) => inner,
        Ok(None) => tc.clone(),
        Err(e) => return (tc.clone(), e, false),
    };
    let (name, args) = (tc.function.name.as_str(), tc.function.arguments.as_str());
    let (out, ok) = if name == TOOL_INFO {
        ctx.catalog.info(args)
    } else if ctx.catalog.find(name).is_none() || !exec::is_stateless(name) {
        (
            format!("{name} is not available in background subagents"),
            false,
        )
    } else {
        match (ctx.decide)(name, args) {
            Decision::Allow => exec::run(name, args, &ctx.env, None).await,
            Decision::Deny(reason) => (reason, false),
            Decision::Ask { .. } => unreachable!("unattended policy never asks"),
        }
    };
    let (max_tokens, dir) = &ctx.output_limits;
    let out = crate::app_context::fit_output(out, label, *max_tokens, dir.as_deref());
    (tc, out, ok)
}

/// Run a single agent through the stream-tool-loop cycle until it produces
/// a final text response with no tool calls.
#[cfg(not(tarpaulin_include))]
async fn run_single_agent(
    index: usize,
    agent: AgentSpec,
    ctx: Context,
    tx: mpsc::UnboundedSender<AppEvent>,
    label: String,
) -> (usize, Vec<String>, bool) {
    let mut conversation = Vec::new();
    if let Some(ref sys) = agent.system {
        conversation.push(Message {
            role: "system".into(),
            content: Some(sys.clone()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
    }
    conversation.push(Message {
        role: "user".into(),
        content: Some(agent.prompt.clone()),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    });

    let tool_defs = ctx.catalog.request_tools();
    let mut result_parts: Vec<String> = Vec::new();

    loop {
        let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
        let client = ApiClient::new(ctx.server.clone());
        let request = ChatRequest {
            model: ctx.model.clone(),
            messages: conversation.clone(),
            stream: true,
            tools: (!tool_defs.is_empty()).then(|| tool_defs.clone()),
            think: true,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: ctx.reasoning_effort.clone(),
            reasoning_budget_tokens: ctx.reasoning_budget,
            wire: None,
        };
        let mut streaming_buffer = String::new();
        let mut assembling_tool_calls: HashMap<u32, ToolCall> = HashMap::new();
        let collect = async {
            while let Some(event) = stream_rx.recv().await {
                match event {
                    StreamEvent::Reasoning(_)
                    | StreamEvent::Usage(_)
                    | StreamEvent::PromptProgress(_)
                    | StreamEvent::ServerWait(_)
                    | StreamEvent::Sent { .. }
                    | StreamEvent::Accepted
                    | StreamEvent::Beat
                    | StreamEvent::ServerContext(_)
                    | StreamEvent::Done => {}
                    StreamEvent::Token(text) => {
                        streaming_buffer.push_str(&text);
                        let _ = tx.send(AppEvent::BackgroundTaskOutput {
                            label: label.clone(),
                            chunk: text,
                        });
                    }
                    StreamEvent::ToolCallDelta(delta) => {
                        let entry =
                            assembling_tool_calls
                                .entry(delta.index)
                                .or_insert_with(|| ToolCall {
                                    id: String::new(),
                                    call_type: "function".into(),
                                    function: FunctionCall {
                                        name: String::new(),
                                        arguments: String::new(),
                                    },
                                });
                        if let Some(id) = delta.id {
                            entry.id = id;
                        }
                        if let Some(ref fc) = delta.function {
                            if let Some(ref name) = fc.name {
                                entry.function.name.push_str(name);
                            }
                            if let Some(ref args) = fc.arguments {
                                entry.function.arguments.push_str(args);
                            }
                        }
                    }
                }
            }
        };
        let (sent, ()) = tokio::join!(client.chat_stream(request, stream_tx), collect);
        if let Err(e) = sent {
            if !streaming_buffer.is_empty() {
                result_parts.push(streaming_buffer);
            }
            result_parts.push(format!("[agent failed: {e:#}]"));
            return (index, result_parts, false);
        }

        let mut sorted: Vec<(u32, ToolCall)> = assembling_tool_calls.into_iter().collect();
        sorted.sort_by_key(|(idx, _)| *idx);
        let tool_calls: Vec<ToolCall> = sorted.into_iter().map(|(_, tc)| tc).collect();

        if !streaming_buffer.is_empty() {
            result_parts.push(streaming_buffer.clone());
        }
        if tool_calls.is_empty() {
            if !streaming_buffer.is_empty() {
                conversation.push(Message {
                    role: "assistant".into(),
                    content: Some(streaming_buffer),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }
            break;
        }
        conversation.push(Message {
            role: "assistant".into(),
            content: (!streaming_buffer.is_empty()).then_some(streaming_buffer),
            tool_calls: Some(tool_calls.clone()),
            tool_call_id: None,
            reasoning_content: None,
        });

        for tc in &tool_calls {
            let _ = tx.send(AppEvent::BackgroundTaskOutput {
                label: label.clone(),
                chunk: format!(
                    "\u{2699} {}: {}\n",
                    tc.function.name,
                    truncate_args(&tc.function.arguments, 120)
                ),
            });
            let (_, output, _ok) = run_tool(&ctx, tc, &format!("{label}-agent{index}")).await;
            conversation.push(Message {
                role: "tool".into(),
                content: Some(output),
                tool_calls: None,
                tool_call_id: Some(tc.id.clone()),
                reasoning_content: None,
            });
        }
    }

    (index, result_parts, true)
}

/// Truncate a string for display in progress messages.
fn truncate_args(s: &str, max_len: usize) -> String {
    match s.char_indices().nth(max_len) {
        None => s.to_string(),
        Some((i, _)) => format!("{}...", &s[..i]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_args_short_string() {
        assert_eq!(truncate_args("hello", 10), "hello");
    }

    #[test]
    fn truncate_args_exact_length() {
        assert_eq!(truncate_args("12345", 5), "12345");
    }

    fn ctx_with(decide: UnattendedPolicy) -> Context {
        use crate::tools::Tool;
        let defs = vec![
            crate::tools::shell::ShellTool.to_definition(),
            crate::tools::filesystem::ReadFileTool.to_definition(),
        ];
        Context {
            server: ServerConfig {
                name: "x".into(),
                url: "http://127.0.0.1:9".into(),
                api_key: None,
            },
            model: "m".into(),
            catalog: Arc::new(Catalog::new(defs, |_| false)),
            env: ExecEnv::default(),
            decide,
            output_limits: (0, None),
            reasoning_effort: None,
            reasoning_budget: None,
        }
    }

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "c".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    #[tokio::test]
    async fn background_tools_follow_the_policy() {
        let deny_shell: UnattendedPolicy = Arc::new(|t: &str, _a: &str| {
            if t == "shell" {
                Decision::Deny("needs approval".into())
            } else {
                Decision::Allow
            }
        });
        let ctx = ctx_with(deny_shell);
        let (_, out, ok) =
            run_tool(&ctx, &call("shell", r#"{"command":"echo hacked"}"#), "t").await;
        assert!(!ok && out == "needs approval", "{out}");
        let (_, out, ok) =
            run_tool(&ctx, &call("read_file", r#"{"path":"/nonexistent"}"#), "t").await;
        assert!(!ok && out.contains("No such file"));
        let (_, out, ok) = run_tool(&ctx, &call("subagent", "{}"), "t").await;
        assert!(!ok && out.contains("not available in background"));
        let (_, out, ok) = run_tool(&ctx, &call("write_file", "{}"), "t").await;
        assert!(
            !ok && out.contains("not available"),
            "not in the catalog: {out}"
        );
    }

    #[test]
    fn truncate_args_long_string() {
        let result = truncate_args("hello world", 5);
        assert_eq!(result, "hello...");
    }
}
