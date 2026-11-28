//! Streamable HTTP transport: each request is a POST; the reply is JSON or
//! an SSE stream in which our response may follow notifications.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::Value;

use crate::config::mcp_config::McpServerEntry;
use crate::mcp::McpTransport;
use crate::mcp::types::*;

pub struct StreamableHttpTransport {
    url: String,
    http: Client,
    headers: reqwest::header::HeaderMap,
    session_id: Option<String>,
    next_id: u64,
}

pub fn header_map(
    h: &std::collections::HashMap<String, String>,
) -> Result<reqwest::header::HeaderMap> {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in h {
        map.insert(
            reqwest::header::HeaderName::from_bytes(k.as_bytes())
                .with_context(|| format!("header {k}"))?,
            reqwest::header::HeaderValue::from_str(v).with_context(|| format!("header {k}"))?,
        );
    }
    Ok(map)
}

/// The response with `id` among the messages of a JSON or SSE body.
pub fn find_response(
    body: &str,
    content_type: &str,
    id: u64,
) -> Option<Result<Value, JsonRpcError>> {
    let messages: Vec<Value> = if content_type.contains("text/event-stream") {
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str(d.trim()).ok())
            .collect()
    } else {
        match serde_json::from_str::<Value>(body) {
            Ok(Value::Array(a)) => a,
            Ok(v) => vec![v],
            Err(_) => vec![],
        }
    };
    messages.iter().find_map(|m| match classify(m) {
        Some(Incoming::Response {
            id: Some(rid),
            result,
        }) if rid == id => Some(result),
        _ => None,
    })
}

impl StreamableHttpTransport {
    pub fn new(entry: &McpServerEntry) -> Result<Self> {
        Ok(Self {
            url: entry.url.clone().context("no url")?,
            http: Client::new(),
            headers: header_map(&entry.headers)?,
            session_id: None,
            next_id: 1,
        })
    }

    async fn post(&mut self, msg: &Value) -> Result<(String, String)> {
        let mut req = self
            .http
            .post(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(msg);
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        let resp = req.send().await.context("failed to send MCP request")?;
        if let Some(sid) = resp.headers().get("Mcp-Session-Id") {
            self.session_id = sid.to_str().ok().map(String::from);
        }
        let status = resp.status();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {}", crate::web::clip(body.trim(), 200));
        }
        Ok((body, ctype))
    }
}

#[async_trait]
impl McpTransport for StreamableHttpTransport {
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let (body, ctype) = self
            .post(&serde_json::to_value(JsonRpcRequest::new(
                id, method, params,
            ))?)
            .await?;
        match find_response(&body, &ctype, id) {
            Some(r) => r.map_err(|e| anyhow::anyhow!("MCP error {}: {}", e.code, e.message)),
            None => bail!("no JSON-RPC response for {method} in the reply"),
        }
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        self.post(&notification(method, params)).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_response_after_notifications_in_sse() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n\
                    event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(
            find_response(body, "text/event-stream", 7),
            Some(Ok(serde_json::json!({"ok": true})))
        );
        assert_eq!(find_response(body, "text/event-stream", 8), None);
        assert_eq!(
            find_response(
                r#"{"jsonrpc":"2.0","id":2,"result":1}"#,
                "application/json",
                2
            ),
            Some(Ok(serde_json::json!(1)))
        );
        assert!(
            header_map(&[("Authorization".to_string(), "Bearer x".to_string())].into()).is_ok()
        );
    }
}
