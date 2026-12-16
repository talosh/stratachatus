use std::collections::HashMap;

use crate::api::types::*;

/// What a subagent is doing, for the status line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// Request sent; the server is busy with other work (one at a time).
    Waiting,
    Reading(PromptProgress),
    Thinking,
    Writing,
    Tools,
    Done,
}

#[derive(Debug, Clone)]
pub struct SubagentState {
    pub index: usize,
    pub conversation: Vec<Message>,
    pub streaming_buffer: String,
    pub assembling_tool_calls: HashMap<u32, ToolCall>,
    pub pending_tool_calls: Vec<ToolCall>,
    pub output_bytes: usize,
    pub output_tail: String,
    pub result_parts: Vec<String>,
    pub done: bool,
    pub phase: Phase,
    pub phase_since: std::time::Instant,
    /// Reasoning characters in the current request.
    pub think_chars: usize,
    /// Watches the thinking of the request in flight for loops.
    pub guard: crate::loop_guard::LoopGuard,
    /// Requests cut for their thinking in a row, none completing between.
    pub cuts: u32,
    /// Counts requests: events of one that was cut are dropped.
    pub request: u64,
    /// The request in flight.
    pub task: Option<tokio::task::AbortHandle>,
}

impl SubagentState {
    pub fn new(index: usize, system: Option<&str>, prompt: &str) -> Self {
        let mut conversation = Vec::new();
        if let Some(sys) = system {
            conversation.push(Message {
                role: "system".into(),
                content: Some(sys.to_string()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
        conversation.push(Message {
            role: "user".into(),
            content: Some(prompt.to_string()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        Self {
            index,
            conversation,
            streaming_buffer: String::new(),
            assembling_tool_calls: HashMap::new(),
            pending_tool_calls: Vec::new(),
            output_bytes: 0,
            output_tail: String::new(),
            result_parts: Vec::new(),
            done: false,
            phase: Phase::Waiting,
            phase_since: std::time::Instant::now(),
            think_chars: 0,
            guard: Default::default(),
            cuts: 0,
            request: 0,
            task: None,
        }
    }

    /// Move to `phase`; the timer restarts only when the kind changes.
    pub fn set_phase(&mut self, phase: Phase) {
        if std::mem::discriminant(&self.phase) != std::mem::discriminant(&phase) {
            self.phase_since = std::time::Instant::now();
        }
        self.phase = phase;
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct SubagentArgs {
    pub agents: Vec<AgentSpec>,
}

#[derive(Debug, serde::Deserialize)]
pub struct AgentSpec {
    pub prompt: String,
    pub system: Option<String>,
}

pub fn parse_args(arguments: &str) -> Result<SubagentArgs, String> {
    let args = serde_json::from_str::<SubagentArgs>(arguments)
        .map_err(|e| format!("Invalid subagent arguments: {e}"))?;
    if args.agents.is_empty() {
        return Err("Invalid subagent arguments: agents is empty".into());
    }
    Ok(args)
}

pub fn tool_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".into(),
        function: FunctionDefinition {
            name: "subagent".into(),
            description: "Spawn one or more subagents to handle tasks concurrently. Each subagent gets its own conversation and can use all available tools.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "agents": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "prompt": {
                                    "type": "string",
                                    "description": "The task prompt for this subagent"
                                },
                                "system": {
                                    "type": "string",
                                    "description": "Optional system instruction for this subagent"
                                }
                            },
                            "required": ["prompt"]
                        },
                        "description": "List of subagents to spawn. All run concurrently."
                    }
                },
                "required": ["agents"]
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_single_agent() {
        let json = r#"{"agents":[{"prompt":"do something"}]}"#;
        let args = parse_args(json).unwrap();
        assert_eq!(args.agents.len(), 1);
        assert_eq!(args.agents[0].prompt, "do something");
        assert!(args.agents[0].system.is_none());
    }

    #[test]
    fn parse_multiple_agents_with_system() {
        let json = r#"{"agents":[{"prompt":"task A","system":"you are A"},{"prompt":"task B"}]}"#;
        let args = parse_args(json).unwrap();
        assert_eq!(args.agents.len(), 2);
        assert_eq!(args.agents[0].system.as_deref(), Some("you are A"));
        assert!(args.agents[1].system.is_none());
    }

    #[test]
    fn parse_invalid_json() {
        let result = parse_args("not json");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid subagent arguments"));
    }

    #[test]
    fn subagent_state_new_with_system() {
        let state = SubagentState::new(0, Some("be helpful"), "do X");
        assert_eq!(state.index, 0);
        assert_eq!(state.conversation.len(), 2);
        assert_eq!(state.conversation[0].role, "system");
        assert_eq!(state.conversation[0].content.as_deref(), Some("be helpful"));
        assert_eq!(state.conversation[1].role, "user");
        assert_eq!(state.conversation[1].content.as_deref(), Some("do X"));
        assert!(!state.done);
    }

    #[test]
    fn subagent_state_new_without_system() {
        let state = SubagentState::new(1, None, "do Y");
        assert_eq!(state.conversation.len(), 1);
        assert_eq!(state.conversation[0].role, "user");
    }

    #[test]
    fn tool_definition_has_correct_name() {
        let def = tool_definition();
        assert_eq!(def.function.name, "subagent");
        assert_eq!(def.tool_type, "function");
    }
}
