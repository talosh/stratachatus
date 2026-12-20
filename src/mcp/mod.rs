//! MCP client. Transports only move JSON-RPC messages; the protocol
//! (initialize + initialized, paginated tools/list, tool filters, timeouts,
//! result rendering) lives here once.

pub mod http;
pub mod sse;
pub mod stdio;
pub mod types;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::Value;

use crate::config::mcp_config::McpServerEntry;
use types::McpToolInfo;

#[allow(clippy::double_must_use)]
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Send a request and wait for its result (Err for a JSON-RPC error).
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value>;
    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()>;
    /// A handle that sends requests without holding the server, so several
    /// may be in flight at once. None: requests go one at a time.
    fn concurrent(&self) -> Option<Arc<dyn McpCaller>> {
        None
    }
}

/// Sends requests on a transport that answers them in any order.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait McpCaller: Send + Sync {
    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value>;
}

/// Calls a server's tools without holding its lock (see
/// [`McpServer::tool_caller`]).
#[derive(Clone)]
pub struct ToolCaller {
    name: String,
    timeout: Duration,
    caller: Arc<dyn McpCaller>,
}

impl ToolCaller {
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<String> {
        let params = Some(serde_json::json!({"name": tool_name, "arguments": arguments}));
        let v = within(
            &self.name,
            self.timeout,
            "tools/call",
            self.caller.request("tools/call", params),
        )
        .await?;
        types::render_call_result(v)
    }
}

/// `fut`, or an error naming the server when it takes longer than `timeout`.
async fn within(
    server: &str,
    timeout: Duration,
    method: &str,
    fut: impl std::future::Future<Output = Result<Value>>,
) -> Result<Value> {
    match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => bail!(
            "MCP server '{server}' did not answer {method} within {} s",
            timeout.as_secs()
        ),
    }
}

pub struct McpServer {
    pub name: String,
    pub transport: Box<dyn McpTransport>,
    /// Tools after include/exclude filtering (server-side names).
    pub tools: Vec<McpToolInfo>,
    pub timeout: Duration,
    /// Where a stdio server's stderr and notifications go.
    pub log_path: Option<PathBuf>,
}

/// Where server logs go: <cache>/chatus/mcp/<name>.log
pub fn log_path(name: &str) -> Option<PathBuf> {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dirs::cache_dir().map(|d| d.join("chatus/mcp").join(format!("{safe}.log")))
}

/// Name the model sees: mcp_<server>_<tool>, [A-Za-z0-9_-] only, at most 64
/// characters (the OpenAI function-name limit).
pub fn exposed_name(server: &str, tool: &str) -> String {
    let raw = format!("mcp_{server}_{tool}");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

impl McpServer {
    #[cfg(not(tarpaulin_include))]
    pub async fn connect(name: String, entry: &McpServerEntry) -> Result<Self> {
        let timeout = entry.timeout();
        let log = log_path(&name);
        let transport: Box<dyn McpTransport> = match entry.detected_transport() {
            "stdio" => Box::new(stdio::StdioTransport::spawn(entry, log.as_deref())?),
            "sse" => Box::new(
                tokio::time::timeout(timeout, sse::SseTransport::connect(entry))
                    .await
                    .context("SSE connect timed out")??,
            ),
            "streamable-http" | "http" => Box::new(http::StreamableHttpTransport::new(entry)?),
            other => bail!(
                "cannot tell how to reach this server (transport '{other}'): give command or url"
            ),
        };
        let mut server = Self {
            name,
            transport,
            tools: Vec::new(),
            timeout,
            log_path: log,
        };
        server
            .handshake(entry)
            .await
            .map_err(|e| match &server.log_path {
                Some(p) if p.exists() => e.context(format!("server log: {}", p.display())),
                _ => e,
            })?;
        Ok(server)
    }

    async fn handshake(&mut self, entry: &McpServerEntry) -> Result<()> {
        self.request("initialize", Some(types::initialize_params()))
            .await
            .context("initialize")?;
        self.transport
            .notify("notifications/initialized", None)
            .await
            .context("notifications/initialized")?;
        let mut cursor: Option<String> = None;
        let mut tools = Vec::new();
        for _ in 0..50 {
            let params = cursor.as_ref().map(|c| serde_json::json!({"cursor": c}));
            let v = self
                .request("tools/list", params)
                .await
                .context("tools/list")?;
            let page: types::McpToolsResult =
                serde_json::from_value(v).context("tools/list result")?;
            tools.extend(page.tools);
            match page.next_cursor.filter(|c| !c.is_empty()) {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        tools.retain(|t| entry.wants_tool(&t.name));
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        self.tools = tools;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        within(
            &self.name,
            self.timeout,
            method,
            self.transport.request(method, params),
        )
        .await
    }

    /// A handle for calling tools while others are in flight, if the
    /// transport allows it (stdio does). The server's lock is needed only
    /// to get it.
    pub fn tool_caller(&self) -> Option<ToolCaller> {
        Some(ToolCaller {
            name: self.name.clone(),
            timeout: self.timeout,
            caller: self.transport.concurrent()?,
        })
    }

    pub async fn call_tool(&mut self, tool_name: &str, arguments: Value) -> Result<String> {
        let v = self
            .request(
                "tools/call",
                Some(serde_json::json!({"name": tool_name, "arguments": arguments})),
            )
            .await?;
        types::render_call_result(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposed_names_are_valid_function_names() {
        assert_eq!(
            exposed_name("searxng", "web_url_read"),
            "mcp_searxng_web_url_read"
        );
        assert_eq!(exposed_name("my server", "a.b/c"), "mcp_my_server_a_b_c");
        assert_eq!(exposed_name(&"s".repeat(80), "t").len(), 64);
    }
}
