//! App side of tool handling: which tools each caller gets, the permission
//! decision, and tools that need app state (todo, bg_status, bg_cancel,
//! tool_info). Stateless tools run in `crate::tools::exec`.

use std::sync::Arc;

use crate::api::types::ToolDefinition;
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

impl App {
    /// Every tool definition for `scope`, in a stable order.
    fn tool_definitions_for(&self, scope: Scope) -> Vec<ToolDefinition> {
        let mut defs = self.tool_registry.definitions();
        defs.extend(crate::web::definitions());
        let mut mcp = self.mcp_tool_defs.clone();
        mcp.sort_by(|a, b| a.function.name.cmp(&b.function.name));
        defs.extend(mcp);
        defs.extend(self.todo_tool_definitions());
        defs.push(crate::subagent::tool_definition());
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
            "bg_status" if scope == Scope::Main => {
                let label =
                    serde_json::from_str::<crate::tools::background::BgStatusArgs>(arguments)
                        .ok()
                        .and_then(|a| a.label);
                let result = match label {
                    Some(l) => self.bg_tasks.status_one(&l).unwrap_or_else(|e| e),
                    None => {
                        let s = self.bg_tasks.summary();
                        if s.is_empty() {
                            "No background tasks.".into()
                        } else {
                            format!("Background tasks:\n{s}")
                        }
                    }
                };
                self.bg_tasks.clear_acknowledged();
                (result, true)
            }
            "bg_cancel" if scope == Scope::Main => {
                match serde_json::from_str::<crate::tools::background::BgCancelArgs>(arguments) {
                    Ok(a) => match self.bg_tasks.cancel(&a.label) {
                        Ok(()) => (format!("Task '{}' cancelled.", a.label), true),
                        Err(e) => (e, false),
                    },
                    Err(e) => (format!("Invalid bg_cancel arguments: {e}"), false),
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
