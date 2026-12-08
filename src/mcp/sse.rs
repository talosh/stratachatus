//! Legacy HTTP+SSE transport: GET opens a long-lived event stream; its first
//! `endpoint` event gives the URL to POST requests to; replies arrive later
//! as `message` events on the stream and are routed to waiters by id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::config::mcp_config::McpServerEntry;
use crate::mcp::McpTransport;
use crate::mcp::types::*;

type Waiters = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, JsonRpcError>>>>>;

pub struct SseTransport {
    messages_url: String,
    http: Client,
    headers: reqwest::header::HeaderMap,
    waiters: Waiters,
    reader: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Parse complete SSE events out of `buf`; returns (event name, data).
pub fn take_events(buf: &mut String) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Some(end) = buf.find("\n\n").or_else(|| buf.find("\r\n\r\n")) {
        let block: String = buf.drain(..end).collect();
        let sep = if buf.starts_with("\r\n\r\n") { 4 } else { 2 };
        buf.drain(..sep.min(buf.len()));
        let mut event = "message".to_string();
        let mut data = Vec::new();
        for line in block.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(e) = line.strip_prefix("event:") {
                event = e.trim().to_string();
            } else if let Some(d) = line.strip_prefix("data:") {
                data.push(d.strip_prefix(' ').unwrap_or(d).to_string());
            }
        }
        if !data.is_empty() {
            out.push((event, data.join("\n")));
        }
    }
    out
}

/// Resolve the endpoint event's (possibly relative) URL against the SSE URL.
pub fn resolve_endpoint(sse_url: &str, endpoint: &str) -> String {
    match reqwest::Url::parse(sse_url).and_then(|base| base.join(endpoint)) {
        Ok(u) => u.to_string(),
        Err(_) => endpoint.to_string(),
    }
}

impl SseTransport {
    pub async fn connect(entry: &McpServerEntry) -> Result<Self> {
        let url = entry.url.clone().context("no url")?;
        let http = Client::new();
        let headers = crate::mcp::http::header_map(&entry.headers)?;
        let resp = http
            .get(&url)
            .headers(headers.clone())
            .header("Accept", "text/event-stream")
            .send()
            .await
            .context("failed to connect to SSE endpoint")?;
        if !resp.status().is_success() {
            bail!("SSE endpoint returned HTTP {}", resp.status());
        }
        let waiters: Waiters = Arc::default();
        let (endpoint_tx, endpoint_rx) = oneshot::channel::<String>();
        let reader = {
            let waiters = waiters.clone();
            let http = http.clone();
            let headers = headers.clone();
            let url = url.clone();
            tokio::spawn(async move {
                let mut stream = resp.bytes_stream();
                let mut buf = String::new();
                let mut raw: Vec<u8> = Vec::new();
                let mut endpoint_tx = Some(endpoint_tx);
                let mut post_url: Option<String> = None;
                while let Some(Ok(chunk)) = stream.next().await {
                    raw.extend_from_slice(&chunk);
                    buf.push_str(&crate::api::stream::take_utf8(&mut raw));
                    for (event, data) in take_events(&mut buf) {
                        if event == "endpoint" {
                            let u = resolve_endpoint(&url, data.trim());
                            post_url = Some(u.clone());
                            if let Some(tx) = endpoint_tx.take() {
                                let _ = tx.send(u);
                            }
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(&data) else {
                            continue;
                        };
                        match classify(&v) {
                            Some(Incoming::Response {
                                id: Some(id),
                                result,
                            }) => {
                                if let Some(w) = waiters.lock().unwrap().remove(&id) {
                                    let _ = w.send(result);
                                }
                            }
                            Some(Incoming::Request { id, method }) => {
                                if let Some(u) = &post_url {
                                    let _ = http
                                        .post(u)
                                        .headers(headers.clone())
                                        .json(&reply_to(&id, &method))
                                        .send()
                                        .await;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                // Stream ended: fail everyone still waiting.
                waiters.lock().unwrap().clear();
            })
        };
        let messages_url = endpoint_rx
            .await
            .context("SSE stream closed before sending its endpoint")?;
        Ok(Self {
            messages_url,
            http,
            headers,
            waiters,
            reader,
            next_id: 1,
        })
    }
}

#[async_trait]
impl McpTransport for SseTransport {
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().unwrap().insert(id, tx);
        let resp = self
            .http
            .post(&self.messages_url)
            .headers(self.headers.clone())
            .json(&JsonRpcRequest::new(id, method, params))
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                self.waiters.lock().unwrap().remove(&id);
                return Err(e).context("failed to send MCP request");
            }
        };
        // Some servers answer in the POST body instead of on the stream.
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await.unwrap_or_default();
        if let Some(r) = crate::mcp::http::find_response(&body, &ctype, id) {
            self.waiters.lock().unwrap().remove(&id);
            return r.map_err(|e| anyhow::anyhow!("MCP error {}: {}", e.code, e.message));
        }
        match rx.await {
            Ok(r) => r.map_err(|e| anyhow::anyhow!("MCP error {}: {}", e.code, e.message)),
            Err(_) => bail!("SSE stream closed before the reply to {method}"),
        }
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        self.http
            .post(&self.messages_url)
            .headers(self.headers.clone())
            .json(&notification(method, params))
            .send()
            .await
            .context("failed to send MCP notification")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events_across_chunks() {
        let mut buf = String::from("event: endpoint\ndata: /messages?session=1\n\nevent: mess");
        let ev = take_events(&mut buf);
        assert_eq!(
            ev,
            vec![("endpoint".to_string(), "/messages?session=1".to_string())]
        );
        assert_eq!(buf, "event: mess");
        buf.push_str("age\ndata: {\"a\":1}\n\n: comment\n\n");
        assert_eq!(
            take_events(&mut buf),
            vec![("message".to_string(), "{\"a\":1}".to_string())]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn endpoint_resolution() {
        assert_eq!(
            resolve_endpoint("http://h:1/sse", "/messages?s=2"),
            "http://h:1/messages?s=2"
        );
        assert_eq!(
            resolve_endpoint("http://h:1/a/sse", "http://other/x"),
            "http://other/x"
        );
    }
}
