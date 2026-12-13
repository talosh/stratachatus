//! Streamable HTTP transport: each request is a POST; the reply is JSON or
//! an SSE stream in which our response may follow notifications.
//!
//! A server may forget a session (restart, idle expiry) and answer 404 to a
//! request carrying its id. As the spec requires, we then start a new session
//! (initialize + initialized, no session id) and send the request once more.
//! A 404 means the server refused it before acting on it, so the retry cannot
//! run a tool call twice.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::{Client, StatusCode};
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

    /// One POST: (status, body, content type, whether it carried a session id).
    async fn send(&mut self, msg: &Value) -> Result<(StatusCode, String, String, bool)> {
        let mut req = self
            .http
            .post(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(msg);
        let had_session = self.session_id.is_some();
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
        Ok((status, body, ctype, had_session))
    }

    async fn post(&mut self, msg: &Value) -> Result<(String, String)> {
        let (status, body, ctype, had_session) = self.send(msg).await?;
        let initializing = msg.get("method").and_then(Value::as_str) == Some("initialize");
        if status == StatusCode::NOT_FOUND && had_session && !initializing {
            self.new_session()
                .await
                .context("the server forgot our session; starting a new one failed")?;
            let (status, body, ctype, _) = self.send(msg).await?;
            return checked(status, body, ctype);
        }
        checked(status, body, ctype)
    }

    /// Start a new session in place of one the server no longer knows.
    async fn new_session(&mut self) -> Result<()> {
        self.session_id = None;
        let id = self.next_id;
        self.next_id += 1;
        let init = serde_json::to_value(JsonRpcRequest::new(
            id,
            "initialize",
            Some(initialize_params()),
        ))?;
        let (status, body, ctype, _) = self.send(&init).await?;
        let (body, ctype) = checked(status, body, ctype)?;
        match find_response(&body, &ctype, id) {
            Some(Ok(_)) => {}
            Some(Err(e)) => bail!("MCP error {}: {}", e.code, e.message),
            None => bail!("no JSON-RPC response for initialize in the reply"),
        }
        let (status, body, ctype, _) = self
            .send(&notification("notifications/initialized", None))
            .await?;
        checked(status, body, ctype).map(|_| ())
    }
}

fn checked(status: StatusCode, body: String, ctype: String) -> Result<(String, String)> {
    if !status.is_success() {
        bail!("HTTP {status}: {}", crate::web::clip(body.trim(), 200));
    }
    Ok((body, ctype))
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

    /// A tiny server that forgets the first session after one tool call and
    /// records (method, session id) for every POST.
    async fn forgetful_server() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = log.clone();
        tokio::spawn(async move {
            let mut sessions = 0;
            let mut current = String::new(); // the session the server knows ("" = none)
            let mut calls = 0;
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break (String::new(), Vec::new());
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map(|v| v.trim().parse().unwrap())
                            .unwrap_or(0);
                        while buf.len() < i + 4 + len {
                            let n = sock.read(&mut chunk).await.unwrap();
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break (head, buf[i + 4..i + 4 + len].to_vec());
                    }
                };
                if head.is_empty() {
                    continue;
                }
                let msg: Value = serde_json::from_slice(&body).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_string();
                let sid = head
                    .lines()
                    .find_map(|l| l.strip_prefix("mcp-session-id:"))
                    .map(|v| v.trim().to_string())
                    .unwrap_or_default();
                seen.lock().unwrap().push((method.clone(), sid.clone()));
                let (status, extra, out) = match method.as_str() {
                    "initialize" => {
                        sessions += 1;
                        current = format!("s{sessions}");
                        let r =
                            serde_json::json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}});
                        (
                            "200 OK",
                            format!("Mcp-Session-Id: {current}\r\n"),
                            r.to_string(),
                        )
                    }
                    _ if current.is_empty() || sid != current => {
                        ("404 Not Found", String::new(), "Session not found".into())
                    }
                    "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                    _ => {
                        calls += 1;
                        if calls == 1 {
                            current.clear(); // forget the session after answering this call
                        }
                        let r = serde_json::json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"n": calls}});
                        ("200 OK", String::new(), r.to_string())
                    }
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        (url, log)
    }

    #[tokio::test]
    async fn starts_a_new_session_when_the_server_forgets_it() {
        let (url, log) = forgetful_server().await;
        let entry: McpServerEntry =
            serde_json::from_value(serde_json::json!({"url": url})).unwrap();
        let mut t = StreamableHttpTransport::new(&entry).unwrap();
        t.request("initialize", Some(initialize_params()))
            .await
            .unwrap();
        t.notify("notifications/initialized", None).await.unwrap();
        assert_eq!(
            t.request("tools/call", None).await.unwrap(),
            serde_json::json!({"n": 1})
        );
        // the server has forgotten s1: 404, new session s2, the call sent once more
        assert_eq!(
            t.request("tools/call", None).await.unwrap(),
            serde_json::json!({"n": 2})
        );
        let seen: Vec<(String, String)> = log.lock().unwrap().clone();
        let s = |m: &str, sid: &str| (m.to_string(), sid.to_string());
        assert_eq!(
            seen,
            vec![
                s("initialize", ""),
                s("notifications/initialized", "s1"),
                s("tools/call", "s1"),
                s("tools/call", "s1"),
                s("initialize", ""),
                s("notifications/initialized", "s2"),
                s("tools/call", "s2"),
            ]
        );
    }
}
