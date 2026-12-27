//! The one place that runs tools that need no app state: shell, file tools,
//! grep, web tools, MCP tools, memory. Used by the main conversation, foreground
//! subagents, bg_run and background subagents. App-state tools (todo,
//! bg_*, subagent, tool_info) are handled by their callers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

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
    ended(name, None, async {
        let out = crate::tools::shell::run(&command, timeout, live).await;
        (out.text, out.success)
    })
    .await
}

/// How long a tool without a limit of its own may take. Shell, MCP tools and
/// `research` have theirs.
fn time_limit(name: &str) -> Option<Duration> {
    if name == crate::web::RESEARCH || !crate::web::handles(name) {
        return match name {
            "read_file" | "write_file" | "edit_file" | "list_files" | "grep" => {
                Some(Duration::from_secs(120))
            }
            n if n == crate::memory::tool::NAME => Some(Duration::from_secs(120)),
            _ => None,
        };
    }
    // Several requests (search backends, the fallback), then the conversion.
    Some(Duration::from_secs(
        crate::web::setup().web.timeout_secs * 5 + 30,
    ))
}

/// `work`, which always ends with a result: a crash or a wait beyond `limit`
/// is one too. The turn waits for it.
async fn ended(
    name: &str,
    limit: Option<Duration>,
    work: impl Future<Output = (String, bool)>,
) -> (String, bool) {
    let work = crate::guard::caught(work);
    let done = match limit {
        Some(t) => match tokio::time::timeout(t, work).await {
            Ok(done) => done,
            Err(_) => {
                return (
                    format!("{name} gave no result within {} s: given up", t.as_secs()),
                    false,
                );
            }
        },
        None => work.await,
    };
    done.unwrap_or_else(|e| {
        (
            format!("{name} crashed ({e}). The same call will most likely crash again."),
            false,
        )
    })
}

/// Run a stateless tool. `live` receives shell output lines as they arrive.
/// Returns (text for the model, success), also when the tool crashes or
/// hangs.
pub async fn run(
    name: &str,
    arguments: &str,
    env: &ExecEnv,
    live: Option<mpsc::UnboundedSender<String>>,
) -> (String, bool) {
    ended(name, time_limit(name), run_tool(name, arguments, env, live)).await
}

async fn run_tool(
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

    #[tokio::test]
    async fn a_tool_that_crashes_or_hangs_still_has_a_result() {
        let (out, ok) = ended("web_fetch", None, async { panic!("boom") }).await;
        assert!(
            !ok && out.contains("web_fetch crashed") && out.contains("boom"),
            "{out}"
        );
        let (out, ok) = ended("read_file", Some(Duration::from_millis(20)), async {
            std::future::pending().await
        })
        .await;
        assert!(!ok && out.contains("no result within"), "{out}");
        // what has no limit of its own has one here
        for n in ["web_fetch", "web_search", "read_file", "edit_file", "grep"] {
            assert!(time_limit(n).is_some(), "{n}");
        }
        for n in ["shell", "research", "mcp_a_b"] {
            assert!(time_limit(n).is_none(), "{n}");
        }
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
