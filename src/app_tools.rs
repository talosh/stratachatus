//! App side of tool handling: which tools each caller gets, the permission
//! decision, and tools that need app state (todo, bg_status, bg_cancel,
//! tool_info). Stateless tools run in `crate::tools::exec`.

use std::sync::Arc;

use crate::api::types::{ToolCall, ToolDefinition};
use crate::app::App;
use crate::tools::catalog::{self, Catalog};
use crate::tools::exec::ExecEnv;
use crate::tools::policy::{Decision, Policy};

/// Who is calling a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    Main,
    /// Foreground subagent (its prompts go to the user).
    Subagent(usize),
}

/// Which tool set a conversation gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Main,
    /// Foreground subagents: no subagent / background tools of their own.
    Subagent,
    /// Background subagents: additionally no todo and no research.
    Background,
}

pub type UnattendedPolicy = Arc<dyn Fn(&str, &str) -> Decision + Send + Sync>;

/// agents-mcp tools that hand work to Claude Code or Codex (1-10 minutes).
const DELEGATE_TOOLS: &[&str] = &["claude_task", "claude_reply", "codex_task", "codex_reply"];

/// Added to their descriptions when chatus runs them in the background.
const BACKGROUND_NOTE: &str = " In this chat the call runs in the background: it returns at \
    once with a task label, and the result starts a turn of its own when it is done, so do \
    not wait or poll for it (bg_status shows progress, bg_cancel stops it). Claude and Codex \
    can work at the same time. Leave yourself a `handover` note for when the result comes \
    back, which may be after the chat was compacted.";

impl App {
    /// Every tool definition for `scope`, in a stable order.
    pub(crate) fn tool_definitions_for(&self, scope: Scope) -> Vec<ToolDefinition> {
        let mut defs = self.tool_registry.definitions();
        defs.extend(crate::web::definitions());
        let mut mcp = self.mcp_tool_defs.clone();
        mcp.sort_by(|a, b| a.function.name.cmp(&b.function.name));
        if scope == Scope::Main {
            for d in &mut mcp {
                if self.runs_in_background(&d.function.name) {
                    d.function.description.push_str(BACKGROUND_NOTE);
                    if let Some(props) = d
                        .function
                        .parameters
                        .get_mut("properties")
                        .and_then(|p| p.as_object_mut())
                    {
                        props.insert(
                            "handover".into(),
                            serde_json::json!({
                                "type": "string",
                                "description": "A note to yourself, given back with the result \
                                    (not sent to the agent): why you started it, what to do \
                                    with the result, what to check"
                            }),
                        );
                        props.insert(
                            "tags".into(),
                            serde_json::json!({
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Short words to find it by later with bg_status \
                                    (not sent to the agent): the strategy, the market, the question"
                            }),
                        );
                    }
                }
            }
        }
        defs.extend(mcp);
        defs.extend(self.todo_tool_definitions());
        let mut subagent = crate::subagent::tool_definition();
        if self.subagents_on() {
            defs.push(subagent);
        } else if self.delegates().is_some() {
            // Kept in the list (deferred by default, so the prompt prefix does
            // not change), but saying where to take the work instead.
            subagent.function.description = self.subagents_off_message();
            defs.push(subagent);
        }
        if self.memory.is_some() {
            defs.push(crate::memory::tool::definition());
        }
        // Only when the loop's entry lets the model wait (`wait:`).
        if scope == Scope::Main
            && let Some(most) = self.auto_entry().and_then(|e| e.wait)
        {
            defs.push(crate::autonomy::tool_definition(most));
        }
        let excluded: &[&str] = match scope {
            Scope::Main => &[],
            Scope::Subagent => &["subagent", "bg_run", "bg_status", "bg_cancel"],
            Scope::Background => &[
                "subagent",
                "bg_run",
                "bg_status",
                "bg_cancel",
                "todo",
                "research",
            ],
        };
        defs.retain(|d| !excluded.contains(&d.function.name.as_str()));
        defs
    }

    /// Whether the model gets the `subagent` tool. On a server that runs
    /// one request at a time, agents take turns and each turn re-reads its
    /// whole prompt (measured on strata: 433k tokens re-read for two agents,
    /// against ~80k one after the other), and the main chat is read again
    /// after them. `[tools] subagents` = "auto" (that rule), "on", "off".
    pub fn subagents_on(&self) -> bool {
        match self.config.tools.subagents.as_str() {
            "on" => true,
            "off" => false,
            _ => self.server_slots != Some(1),
        }
    }

    /// The MCP tool whose exposed name ends with `suffix` (mcp_<server>_<tool>).
    fn mcp_tool_named(&self, suffix: &str) -> Option<&String> {
        self.mcp_tool_map
            .keys()
            .filter(|n| n.ends_with(suffix))
            .min()
    }

    /// A Claude Code or Codex task (agents-mcp) that the main chat runs in
    /// the background even when called directly ([tools] delegate_background).
    pub fn runs_in_background(&self, name: &str) -> bool {
        self.config.tools.delegate_background
            && self
                .mcp_tool_map
                .get(name)
                .is_some_and(|(_, tool)| DELEGATE_TOOLS.contains(&tool.as_str()))
    }

    /// The same call as a bg_run of it, labelled "claude-1", "codex-2", ...
    pub fn as_background(&self, mut tc: ToolCall) -> ToolCall {
        let tool = self
            .mcp_tool_map
            .get(&tc.function.name)
            .map(|(_, t)| t.as_str())
            .unwrap_or("agent");
        let who = tool.split('_').next().unwrap_or("agent");
        // Numbered after every earlier task of this project too, so a label
        // names one task in bg_status's history.
        let used: std::collections::HashSet<String> =
            crate::tools::tasklog::load(&self.project_dir)
                .into_iter()
                .map(|e| e.label)
                .collect();
        let label = (1..)
            .map(|n| format!("{who}-{n}"))
            .find(|l| !self.bg_tasks.has(l) && !used.contains(l))
            .unwrap_or_default();
        let mut arguments: serde_json::Value =
            serde_json::from_str(&tc.function.arguments).unwrap_or_else(|_| serde_json::json!({}));
        // chatus's own field: kept for the result, not sent to the agent.
        let handover = arguments
            .as_object_mut()
            .and_then(|o| o.remove("handover"))
            .unwrap_or(serde_json::Value::Null);
        let tags = arguments
            .as_object_mut()
            .and_then(|o| o.remove("tags"))
            .filter(|t| t.is_array())
            .unwrap_or_else(|| serde_json::json!([]));
        tc.function.arguments = serde_json::json!({
            "label": label,
            "tool": tc.function.name,
            "arguments": arguments,
            "handover": handover,
            "tags": tags,
        })
        .to_string();
        tc.function.name = "bg_run".into();
        tc
    }

    /// Claude Code and Codex task tools (agents-mcp), if connected:
    /// "Claude Code (`mcp_agents_claude_task`)", ...
    fn delegates(&self) -> Option<Vec<String>> {
        let found: Vec<String> = [("_claude_task", "Claude Code"), ("_codex_task", "Codex")]
            .iter()
            .filter_map(|(suffix, who)| {
                self.mcp_tool_named(suffix)
                    .map(|n| format!("{who} (`{n}`)"))
            })
            .collect();
        (!found.is_empty()).then_some(found)
    }

    /// What a `subagent` call gets, and what its description says, when they
    /// are off: delegate to Claude Code or Codex (agents-mcp) if connected
    /// and their usage allows, else do the work in this chat.
    pub fn subagents_off_message(&self) -> String {
        let find = |suffix: &str| self.mcp_tool_named(suffix).map(|n| format!("`{n}`"));
        let why = if self.config.tools.subagents == "off" {
            "Subagents are off ([tools] subagents = \"off\")."
        } else {
            "Subagents are off on this server: it runs one request at a time, so agents \
             here take turns, each turn re-reads its whole prompt, and this chat waits for \
             them and is read again afterwards."
        };
        let Some(agents) = self.delegates() else {
            return format!("{why} Do the work in this chat, one step at a time.");
        };
        let status = find("_agents_status")
            .map(|n| {
                format!(
                    "call {n} first and pick one with room (below about 80% of its usage windows)"
                )
            })
            .unwrap_or_else(|| "pick one that has usage left".into());
        let start = if self.config.tools.delegate_background {
            "Calling it runs it in the background, so this chat is not blocked"
        } else {
            "Start it with bg_run (tool: that name, arguments: as for the tool), so this chat \
             is not blocked"
        };
        format!(
            "{why} Delegate the work to {} instead: {status}. {start}: its result starts a \
             turn of its own when it is done. Claude and Codex can work at the same time; \
             each runs in the project folder and does not see this conversation or \
             SYSTEM.md, so give it a self-contained prompt with the rules it must keep. If \
             none has room, or the task is small, do it in this chat, one step at a time.",
            agents.join(" or ")
        )
    }

    /// Said at the start when subagents are off.
    pub fn subagents_note(&self) -> Option<String> {
        if self.subagents_on() {
            return None;
        }
        let why = if self.config.tools.subagents == "off" {
            "Subagents are off ([tools] subagents = \"off\")".to_string()
        } else {
            "Subagents are off: this server runs one request at a time (/props total_slots = \
             1), where agents taking turns re-read their whole prompts ([tools] subagents = \
             \"on\" turns them on anyway)"
                .to_string()
        };
        Some(match self.delegates() {
            Some(d) => format!(
                "{why}. The model is pointed to {} instead, when there is usage left.",
                d.join(" and ")
            ),
            None => format!("{why}. Claude Code and Codex are not connected (agents-mcp)."),
        })
    }

    pub fn catalog(&self, scope: Scope) -> Catalog {
        let cfg = &self.config.tools;
        Catalog::new(
            self.tool_definitions_for(scope),
            catalog::deferral(&cfg.deferred, cfg.defer_mcp, &self.mcp_always_loaded),
        )
    }

    pub fn exec_env(&self) -> ExecEnv {
        ExecEnv {
            mcp_servers: Arc::new(self.mcp_servers.clone()),
            mcp_tool_map: Arc::new(self.mcp_tool_map.clone()),
            memory: self.memory.clone(),
        }
    }

    pub fn decide(&self, tool: &str, arguments: &str) -> Decision {
        let map = &self.mcp_tool_map;
        let server_of = |t: &str| map.get(t).map(|(s, _)| s.clone());
        Policy {
            yolo: self.yolo,
            rules: &self.permissions,
            project_dir: &self.project_dir,
            trusted_mcp: &self.mcp_trusted,
            mcp_server_of: &server_of,
        }
        .decide(tool, arguments)
    }

    /// A snapshot of the policy for background subagents: anything that
    /// would prompt is refused.
    pub fn unattended_policy(&self) -> UnattendedPolicy {
        let yolo = self.yolo;
        let rules = self.permissions.clone();
        let project = self.project_dir.clone();
        let trusted = self.mcp_trusted.clone();
        let map = self.mcp_tool_map.clone();
        Arc::new(move |tool: &str, arguments: &str| {
            let server_of = |t: &str| map.get(t).map(|(s, _)| s.clone());
            Policy {
                yolo,
                rules: &rules,
                project_dir: &project,
                trusted_mcp: &trusted,
                mcp_server_of: &server_of,
            }
            .decide_unattended(tool, arguments)
        })
    }

    /// The tool and arguments a permission decision is about: for bg_run
    /// the tool it would start.
    pub fn gate_target(name: &str, arguments: &str) -> (String, String) {
        if name == "bg_run"
            && let Ok(a) = crate::tools::background::BgRunTool::parse_args(arguments)
        {
            return (a.tool, a.arguments.to_string());
        }
        (name.to_string(), arguments.to_string())
    }

    /// Tools that need app state and answer at once. None: not one of them.
    pub fn run_state_tool(
        &mut self,
        name: &str,
        arguments: &str,
        scope: Scope,
    ) -> Option<(String, bool)> {
        Some(match name {
            "todo" | "todo_complete" | "wipe_todo" if scope != Scope::Background => {
                self.handle_todo(name, arguments)
            }
            catalog::TOOL_INFO => self.catalog(scope).info(arguments),
            crate::autonomy::NEXT_CYCLE if scope == Scope::Main => {
                self.handle_next_cycle(arguments)
            }
            "bg_status" if scope == Scope::Main => {
                let args =
                    serde_json::from_str::<crate::tools::background::BgStatusArgs>(arguments)
                        .unwrap_or_default();
                let project = self.project_dir.clone();
                let result = self.bg_tasks.query(&project, &args);
                self.bg_tasks.clear_acknowledged();
                (result, true)
            }
            "bg_cancel" if scope == Scope::Main => {
                match serde_json::from_str::<crate::tools::background::BgCancelArgs>(arguments) {
                    Ok(a) => match self.bg_tasks.cancel(&a.label) {
                        Ok(()) => {
                            let took = self.bg_tasks.get(&a.label).map(|t| t.started_at.elapsed());
                            let _ = self.write_task_record(&a.label, "cancelled", took, None);
                            (format!("Task '{}' cancelled.", a.label), true)
                        }
                        Err(e) => (e, false),
                    },
                    Err(e) => (
                        crate::tools::bad_arguments(&crate::tools::background::BgCancelTool, &e),
                        false,
                    ),
                }
            }
            _ => return None,
        })
    }

    /// The single `todo` tool (todo_complete / wipe_todo still accepted).
    /// Fields apply in order: clear, items, done.
    pub fn handle_todo(&mut self, name: &str, arguments: &str) -> (String, bool) {
        match name {
            "todo_complete" => {
                return match self.handle_todo_complete(arguments) {
                    Ok(m) => (m, true),
                    Err(m) => (m, false),
                };
            }
            "wipe_todo" => return (self.handle_wipe_todo(), true),
            _ => {}
        }
        let v: serde_json::Value = match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => return (format!("Invalid todo arguments: {e}"), false),
        };
        let mut out = Vec::new();
        if v.get("clear").and_then(|c| c.as_bool()) == Some(true) {
            out.push(self.handle_wipe_todo());
        }
        if v.get("items").is_some() {
            out.push(self.handle_todo_tool(arguments));
        }
        if let Some(i) = v.get("done").and_then(|d| d.as_u64()) {
            match self.handle_todo_complete(&format!("{{\"index\":{i}}}")) {
                Ok(m) => out.push(m),
                Err(m) => return (m, false),
            }
        }
        if out.is_empty() {
            return (
                "todo: give items (replace the list), done (index to complete) or clear".into(),
                false,
            );
        }
        (out.join("; "), true)
    }
}

impl App {
    /// What stands in front of every request, by part: the system messages,
    /// each MCP server's tools, the rest. Lines for /tools.
    pub(crate) fn tools_size_report(&self, deferred: &[String]) -> Vec<String> {
        use crate::api::context::short;
        use crate::compact::est_text_tokens;
        let size = |d: &ToolDefinition| serde_json::to_string(d).map_or(0, |j| est_text_tokens(&j));
        let mut per: std::collections::BTreeMap<&str, (usize, usize, u64)> = Default::default();
        for d in &self.mcp_tool_defs {
            let server = self
                .mcp_tool_map
                .get(&d.function.name)
                .map_or("?", |(s, _)| s.as_str());
            let e = per.entry(server).or_default();
            e.0 += 1;
            if deferred.contains(&d.function.name) {
                e.1 += 1;
            } else {
                e.2 += size(d);
            }
        }
        let mut lines = Vec::new();
        for (server, (n, held, tokens)) in &per {
            lines.push(if held == n {
                format!("  MCP {server}: {n} tools, deferred (by name only)")
            } else {
                format!(
                    "  MCP {server}: {n} tools, ≈{} tokens in every request{}",
                    short(*tokens),
                    if *held > 0 {
                        format!(" ({held} deferred)")
                    } else {
                        String::new()
                    }
                )
            });
        }
        let tools: u64 = self.all_tool_definitions().iter().map(size).sum();
        let system: u64 = self
            .conversation
            .iter()
            .take_while(|m| m.role == "system")
            .map(crate::compact::est_tokens)
            .sum();
        let mut out = vec![format!(
            "In front of every request: ≈{} tokens (system messages ≈{}, tool definitions ≈{}). \
             The server keeps it cached, but reads it again after a restart or for a new chat; \
             a change to it mid-chat makes it read the whole conversation again.",
            short(tools + system),
            short(system),
            short(tools)
        )];
        if !lines.is_empty() {
            out.push("Tool definitions by MCP server:".into());
            out.extend(lines);
        }
        out
    }

    /// Register a connected MCP server (or report its failure). `late`: the
    /// first request has already gone out, so the tool list changes.
    pub async fn handle_mcp_event(&mut self, ev: crate::event::AppEvent, late: bool) {
        use crate::app::ChatEntry;
        match ev {
            crate::event::AppEvent::McpConnected {
                server_name,
                entry,
                server,
            } => {
                let tools = server.lock().await.tools.clone();
                for tool in &tools {
                    let exposed = crate::mcp::exposed_name(&server_name, &tool.name);
                    self.mcp_tool_map
                        .insert(exposed.clone(), (server_name.clone(), tool.name.clone()));
                    if entry.always_load_tools {
                        self.mcp_always_loaded.insert(exposed.clone());
                    }
                    self.mcp_tool_defs.push(ToolDefinition {
                        tool_type: "function".into(),
                        function: crate::api::types::FunctionDefinition {
                            name: exposed,
                            description: tool.description.clone().unwrap_or_default(),
                            parameters: tool.input_schema.clone(),
                        },
                    });
                }
                if entry.trust {
                    self.mcp_trusted.insert(server_name.clone());
                }
                self.mcp_servers.insert(server_name.clone(), server);
                self.tool_count += tools.len();
                let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
                let mut msg = format!(
                    "MCP '{server_name}' connected: {}{}{}",
                    names.join(", "),
                    if entry.trust { " (trusted)" } else { "" },
                    if entry.always_load_tools || !self.config.tools.defer_mcp {
                        ""
                    } else {
                        " (deferred: tool_info/use_tool)"
                    }
                );
                if late && self.conversation.iter().any(|m| m.role != "system") {
                    msg.push_str(
                        ". It connected after the conversation started, so the tool list \
                         changed: the next request re-reads the whole conversation.",
                    );
                }
                self.messages.push(ChatEntry::System(msg));
                if late {
                    self.warm_prefix(); // tool list changed; only if no turns yet
                }
            }
            crate::event::AppEvent::McpError { server_name, error } => {
                self.messages.push(ChatEntry::System(format!(
                    "MCP '{server_name}' failed: {error}. Its entry is in {}; the next start of chatus \
                     tries again.",
                    crate::config::shown("mcp.json")
                )));
            }
            _ => {}
        }
    }
}

/// A project's .mcp.json is not started automatically: a cloned repository
/// could run any command that way.
pub fn project_mcp_notice(
    project_dir: &std::path::Path,
    global: &crate::config::mcp_config::McpConfig,
) -> Option<String> {
    let path = project_dir.join(".mcp.json");
    let cfg = crate::config::mcp_config::McpConfig::load(&path).ok()?;
    let mut names: Vec<&String> = cfg
        .mcp_servers
        .keys()
        .filter(|n| !global.mcp_servers.contains_key(*n))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    Some(format!(
        "{} defines MCP server(s) {}; they were not started (a repository could run any \
         command this way). To use them, copy them into {}.",
        path.display(),
        names
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        crate::config::shown("mcp.json")
    ))
}
