use anyhow::{Context, Result};
use futures::StreamExt;
use reqwest::Client;
use tokio::sync::mpsc;

use crate::api::stream::parse_sse_line;
use crate::api::types::*;
use crate::config::settings::ServerConfig;

#[derive(Clone)]
pub struct ApiClient {
    http: Client,
    server: ServerConfig,
}

impl ApiClient {
    pub fn new(server: ServerConfig) -> Self {
        Self {
            http: Client::new(),
            server,
        }
    }

    pub fn server(&self) -> &ServerConfig {
        &self.server
    }

    pub fn set_server(&mut self, server: ServerConfig) {
        self.server = server;
    }

    #[cfg(not(tarpaulin_include))]
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.server.url);
        let mut req = self.http.get(&url);
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }
        let resp: ModelsResponse = req
            .send()
            .await
            .context("failed to connect to server")?
            .json()
            .await
            .context("failed to parse models response")?;
        Ok(resp.data.into_iter().map(|m| m.id).collect())
    }

    #[cfg(not(tarpaulin_include))]
    async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        let mut req = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(10));
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }
        Ok(req.send().await?.error_for_status()?.json().await?)
    }

    /// Context window for `model`, with the endpoint it came from:
    /// `/models` first, then llama.cpp's `/props`. None if neither says.
    #[cfg(not(tarpaulin_include))]
    pub async fn context_limit(&self, model: &str) -> Option<(u64, &'static str)> {
        use crate::api::context;
        let url = self.server.url.trim_end_matches('/');
        if let Ok(v) = self.get_json(&format!("{url}/models")).await
            && let Some(n) = context::limit_from_models(&v, model)
        {
            return Some((n, "/models"));
        }
        let root = context::server_root(url);
        if let Ok(v) = self.get_json(&format!("{root}/props")).await
            && let Some(n) = context::limit_from_props(&v)
        {
            return Some((n, "/props"));
        }
        None
    }

    #[cfg(not(tarpaulin_include))]
    pub async fn chat_stream(
        &self,
        request: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        let url = format!("{}/chat/completions", self.server.url);
        let mut req = self.http.post(&url).json(&request_body(&request)?);
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }
        let response = req.send().await.context("failed to connect to server")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("API error {status}: {body}");
        }

        let mut stream = response.bytes_stream();
        let mut reader = SseReader::default();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(_) if reader.finished => break, // the reply itself is complete
                Err(e) => return Err(e).context("stream read error"),
            };
            reader.feed(&chunk, &tx)?;
        }
        reader.end(&tx)
    }
}

/// Turns the bytes of a reply into events. Works on bytes until a line is
/// complete: a network chunk may end in the middle of a character.
#[derive(Default)]
struct SseReader {
    buf: Vec<u8>,
    /// A finish_reason arrived (Done was sent).
    finished: bool,
    /// The "[DONE]" line arrived.
    done_line: bool,
}

impl SseReader {
    fn feed(&mut self, chunk: &[u8], tx: &mpsc::UnboundedSender<StreamEvent>) -> Result<()> {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.line(&String::from_utf8_lossy(&line), tx)?;
        }
        Ok(())
    }

    /// The connection closed.
    fn end(mut self, tx: &mpsc::UnboundedSender<StreamEvent>) -> Result<()> {
        let rest = std::mem::take(&mut self.buf);
        self.line(&String::from_utf8_lossy(&rest), tx)?;
        if !self.finished {
            // Without either end marker the reply was cut off; what there is
            // of a tool call must not be run.
            if !self.done_line {
                anyhow::bail!("the connection closed before the reply was complete");
            }
            let _ = tx.send(StreamEvent::Done);
        }
        Ok(())
    }

    fn line(&mut self, line: &str, tx: &mpsc::UnboundedSender<StreamEvent>) -> Result<()> {
        let Some(resp) = parse_sse_line(line) else {
            if let Some(data) = line.trim().strip_prefix("data:").map(str::trim) {
                if data == "[DONE]" {
                    self.done_line = true;
                } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(data)
                    && let Some(e) = v.get("error").filter(|e| !e.is_null())
                {
                    let msg = e.get("message").and_then(|m| m.as_str());
                    anyhow::bail!("server error: {}", msg.map_or(e.to_string(), String::from));
                }
            }
            return Ok(());
        };
        for choice in &resp.choices {
            if let Some(ref delta) = choice.delta {
                if let Some(ref r) = delta.reasoning_content
                    && !r.is_empty()
                {
                    let _ = tx.send(StreamEvent::Reasoning(r.clone()));
                }
                if let Some(ref content) = delta.content {
                    let _ = tx.send(StreamEvent::Token(content.clone()));
                }
                for tc in delta.tool_calls.iter().flatten() {
                    let _ = tx.send(StreamEvent::ToolCallDelta(tc.clone()));
                }
            }
            if choice.finish_reason.is_some() && !self.finished {
                let _ = tx.send(StreamEvent::Done);
                self.finished = true;
            }
        }
        if let Some(usage) = resp.usage {
            let _ = tx.send(StreamEvent::Usage(usage));
        }
        Ok(())
    }
}

/// The JSON body for a chat request. Streaming requests ask for the usage
/// chunk explicitly (OpenAI `stream_options.include_usage`); strata usually
/// sends it anyway, but once in a tool loop it did not and the context gauge
/// went stale. Not part of the rendered prompt, so the cache is unaffected.
pub fn request_body(request: &crate::api::types::ChatRequest) -> Result<serde_json::Value> {
    let mut body = serde_json::to_value(request)?;
    if request.stream {
        body["stream_options"] = serde_json::json!({"include_usage": true});
    }
    Ok(body)
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Token(String),
    /// Reasoning streamed in its own field (`reasoning_content`).
    Reasoning(String),
    ToolCallDelta(DeltaToolCall),
    Usage(crate::api::types::Usage),
    Done,
}

#[cfg(test)]
mod tests {

    #[test]
    fn streaming_body_requests_usage() {
        let mut r = crate::api::types::ChatRequest {
            model: "m".into(),
            messages: vec![],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
        };
        let b = request_body(&r).unwrap();
        assert_eq!(b["stream_options"]["include_usage"], true);
        r.stream = false;
        assert!(request_body(&r).unwrap().get("stream_options").is_none());
    }
    use super::*;

    #[test]
    fn api_client_new_and_server() {
        let server = ServerConfig {
            name: "Test".into(),
            url: "http://localhost:8080/v1".into(),
            api_key: None,
        };
        let client = ApiClient::new(server);
        assert_eq!(client.server().name, "Test");
        assert_eq!(client.server().url, "http://localhost:8080/v1");
        assert!(client.server().api_key.is_none());
    }

    #[test]
    fn api_client_set_server() {
        let server1 = ServerConfig {
            name: "Server1".into(),
            url: "http://localhost:8080/v1".into(),
            api_key: None,
        };
        let server2 = ServerConfig {
            name: "Server2".into(),
            url: "http://remote:9090/v1".into(),
            api_key: Some("sk-secret".into()),
        };
        let mut client = ApiClient::new(server1);
        assert_eq!(client.server().name, "Server1");

        client.set_server(server2);
        assert_eq!(client.server().name, "Server2");
        assert_eq!(client.server().url, "http://remote:9090/v1");
        assert_eq!(client.server().api_key.as_deref(), Some("sk-secret"));
    }

    fn read(chunks: &[&[u8]]) -> (Result<()>, Vec<StreamEvent>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut r = SseReader::default();
        let mut res = Ok(());
        for c in chunks {
            res = res.and_then(|()| r.feed(c, &tx));
        }
        let res = res.and_then(|()| r.end(&tx));
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        (res, evs)
    }

    const HI: &str = "data: {\"id\":\"a\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Привіт 🦀\"},\"finish_reason\":FIN}]}\n\n";

    #[test]
    fn characters_split_between_chunks_survive() {
        let msg = HI.replace("FIN", "\"stop\"");
        for cut in 0..msg.len() {
            let (a, b) = msg.as_bytes().split_at(cut);
            let (res, evs) = read(&[a, b]);
            assert!(res.is_ok());
            assert!(
                matches!(&evs[..], [StreamEvent::Token(t), StreamEvent::Done] if t == "Привіт 🦀"),
                "cut at {cut}: {evs:?}"
            );
        }
    }

    #[test]
    fn cut_off_reply_is_an_error_not_done() {
        let msg = HI.replace("FIN", "null");
        let (res, evs) = read(&[msg.as_bytes()]);
        assert!(res.is_err());
        assert!(!evs.iter().any(|e| matches!(e, StreamEvent::Done)));
        // [DONE] without a finish_reason is a normal end.
        let (res, evs) = read(&[msg.as_bytes(), b"data: [DONE]\n\n"]);
        assert!(res.is_ok());
        assert!(matches!(evs.last(), Some(StreamEvent::Done)));
    }

    #[test]
    fn error_inside_the_stream_is_reported() {
        let (res, _) = read(&[b"data: {\"error\":{\"message\":\"out of memory\"}}\n\n"]);
        assert!(res.unwrap_err().to_string().contains("out of memory"));
    }
}
