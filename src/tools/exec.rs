//! The one place that runs tools that need no app state: shell, file tools,
//! grep, web tools, MCP tools, memory. Used by the main conversation, foreground
//! subagents, bg_run and background subagents. App-state tools (todo,
//! bg_*, subagent, tool_info) are handled by their callers.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};

use crate::mcp::McpServer;
use crate::tools::Tool;
use crate::tools::filesystem::{
    EditFileTool, GrepTool, ListFilesTool, ReadFileTool, WriteFileTool,
};

/// Shared handles a tool run may need. Cheap to clone.
#[derive(Clone, Default)]
pub struct ExecEnv {
    pub mcp_servers: Arc<HashMap<String, Arc<Mutex<McpServer>>>>,
    /// Exposed name (mcp_<server>_<tool>) -> (server, tool).
    pub mcp_tool_map: Arc<HashMap<String, (String, String)>>,
    /// For the memory tool; None when memory is off.
    pub memory: Option<Arc<crate::memory::MemoryService>>,
}

pub fn is_stateless(name: &str) -> bool {
    matches!(
        name,
        "shell" | "read_file" | "write_file" | "edit_file" | "list_files" | "grep"
    ) || name == crate::memory::tool::NAME
        || crate::web::handles(name)
        || name.starts_with("mcp_")
}

/// Run a stateless tool for bg_run: a shell command may run for hours.
pub async fn run_background(
    name: &str,
    arguments: &str,
    env: &ExecEnv,
    live: Option<mpsc::UnboundedSender<String>>,
) -> (String, bool) {
    if name != "shell" {
        return run(name, arguments, env, live).await;
    }
    let Some(command) = crate::tools::shell::extract_command(arguments) else {
        return (
            "shell: arguments must be {\"command\": \"...\"}".into(),
            false,
        );
    };
    let timeout = crate::tools::shell::extract_bg_timeout(arguments);
    let out = crate::tools::shell::run(&command, timeout, live).await;
    (out.text, out.success)
}

/// Run a stateless tool. `live` receives shell output lines as they arrive.
/// Returns (text for the model, success).
pub async fn run(
    name: &str,
    arguments: &str,
    env: &ExecEnv,
    live: Option<mpsc::UnboundedSender<String>>,
) -> (String, bool) {
    let result = match name {
        "shell" => {
            let Some(command) = crate::tools::shell::extract_command(arguments) else {
                return (
                    "shell: arguments must be {\"command\": \"...\"}".into(),
                    false,
                );
            };
            let timeout = crate::tools::shell::extract_timeout(arguments);
            let out = crate::tools::shell::run(&command, timeout, live).await;
            return (out.text, out.success);
        }
        "read_file" => ReadFileTool.execute(arguments).await,
        "write_file" => WriteFileTool.execute(arguments).await,
        "edit_file" => EditFileTool.execute(arguments).await,
        "list_files" => ListFilesTool.execute(arguments).await,
        "grep" => GrepTool.execute(arguments).await,
        n if crate::web::handles(n) => crate::web::execute(n, arguments).await,
        crate::memory::tool::NAME => {
            return crate::memory::tool::execute(env.memory.as_deref(), arguments).await;
        }
        n if n.starts_with("mcp_") => return run_mcp(n, arguments, env, live).await,
        other => return (format!("Unknown tool: {other}"), false),
    };
    match result {
        Ok(text) => (text, true),
        Err(e) => (format!("{e:#}"), false),
    }
}

/// `live`: the server's progress messages, as they come (a background
/// task's output).
async fn run_mcp(
    name: &str,
    arguments: &str,
    env: &ExecEnv,
    live: Option<mpsc::UnboundedSender<String>>,
) -> (String, bool) {
    let Some((server, tool)) = env.mcp_tool_map.get(name) else {
        return (format!("Unknown MCP tool: {name}"), false);
    };
    let Some(srv) = env.mcp_servers.get(server) else {
        return (format!("MCP server '{server}' is not connected"), false);
    };
    let args: serde_json::Value =
        serde_json::from_str(arguments).unwrap_or(serde_json::Value::Object(Default::default()));
    // A transport that can, takes several calls at once: the lock is held
    // only to get its handle, so a long call (a Claude or Codex task) does
    // not hold up others to the same server.
    let caller = srv.lock().await.tool_caller();
    let out = match caller {
        Some(c) => c.call_tool_watched(tool, args, live).await,
        None => srv.lock().await.call_tool(tool, args).await,
    };
    match out {
        Ok(out) => (out, true),
        Err(e) => (format!("{e:#}"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatches_and_reports_failures() {
        let env = ExecEnv::default();
        let (out, ok) = run("shell", r#"{"command":"echo hi; exit 2"}"#, &env, None).await;
        assert!(!ok && out.contains("hi") && out.contains("(exit code 2)"));
        let (out, ok) = run("read_file", r#"{"path":"/nonexistent/x"}"#, &env, None).await;
        assert!(!ok && out.contains("No such file"));
        let (out, ok) = run("nope", "{}", &env, None).await;
        assert!(!ok && out.contains("Unknown tool"));
        let (out, ok) = run("mcp_x_y", "{}", &env, None).await;
        assert!(!ok && out.contains("Unknown MCP tool"));
        let (out, ok) = run("shell", r#"{"cmd":"ls"}"#, &env, None).await;
        assert!(!ok && out.contains("must be"));
    }

    #[test]
    fn stateless_set() {
        for n in ["shell", "grep", "web_fetch", "research", "mcp_a_b"] {
            assert!(is_stateless(n), "{n}");
        }
        for n in ["todo", "bg_run", "subagent", "tool_info", "use_tool"] {
            assert!(!is_stateless(n), "{n}");
        }
    }
}
