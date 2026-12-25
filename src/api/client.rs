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

    /// How many requests the server runs at once, from /props `total_slots`
    /// (llama.cpp, strata). None: not reported, or no answer within 3 s.
    pub async fn total_slots(&self) -> Option<u32> {
        let root = crate::api::context::server_root(self.server.url.trim_end_matches('/'));
        let url = format!("{root}/props");
        let v = tokio::time::timeout(std::time::Duration::from_secs(3), self.get_json(&url))
            .await
            .ok()?
            .ok()?;
        crate::api::context::slots_from_props(&v)
    }

    /// Context window for `model`, with the endpoint it came from:
    /// `/models` first, then llama.cpp's `/props`. None if neither says.
    /// Also what `/models` says of the model (its levels, its own name).
    #[cfg(not(tarpaulin_include))]
    pub async fn context_limit(
        &self,
        model: &str,
    ) -> (Option<(u64, &'static str)>, crate::api::context::ModelInfo) {
        use crate::api::context;
        let url = self.server.url.trim_end_matches('/');
        let mut info = context::ModelInfo::default();
        if let Ok(v) = self.get_json(&format!("{url}/models")).await {
            info = context::info_from_models(&v, model);
            if let Some(n) = context::limit_from_models(&v, model) {
                return (Some((n, "/models")), info);
            }
        }
        let root = context::server_root(url);
        if let Ok(v) = self.get_json(&format!("{root}/props")).await
            && let Some(n) = context::limit_from_props(&v)
        {
            return (Some((n, "/props")), info);
        }
        (None, info)
    }

    #[cfg(not(tarpaulin_include))]
    pub async fn chat_stream(
        &self,
        request: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        self.chat_stream_with(request, serde_json::Value::Null, tx)
            .await
    }

    /// `chat_stream` with server-specific fields (an object) added to the
    /// body; left out for servers that reject unknown fields.
    #[cfg(not(tarpaulin_include))]
    pub async fn chat_stream_with(
        &self,
        request: ChatRequest,
        extra: serde_json::Value,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        self.stream_request(request, extra, tx, false).await
    }

    /// Summary text is usable only after a normal stop. In particular,
    /// [DONE] alone cannot distinguish a length-limited partial summary.
    pub async fn summary_stream(
        &self,
        request: ChatRequest,
        no_tools: bool,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        let extra = serde_json::json!({"strata_checkpoint": false});
        self.stream_request_as(request, extra, tx, true, no_tools)
            .await
    }

    async fn stream_request(
        &self,
        request: ChatRequest,
        extra: serde_json::Value,
        tx: mpsc::UnboundedSender<StreamEvent>,
        summary: bool,
    ) -> Result<()> {
        self.stream_request_as(request, extra, tx, summary, false)
            .await
    }

    /// `no_tools`: the tools stay declared but may not be called. Standard
    /// OpenAI, so it is sent to every server.
    async fn stream_request_as(
        &self,
        request: ChatRequest,
        extra: serde_json::Value,
        tx: mpsc::UnboundedSender<StreamEvent>,
        summary: bool,
        no_tools: bool,
    ) -> Result<()> {
        let url = format!("{}/chat/completions", self.server.url);
        let mut body = full_body(&self.server.url, &request, extra)?;
        if no_tools {
            body["tool_choice"] = "none".into();
        }
        let bytes = match &request.wire {
            Some(wire) => crate::api::wire::splice(body, wire)?,
            None => serde_json::to_vec(&body)?,
        };
        let mut req = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        req = upload(req, bytes, &tx);
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }
        if !summary {
            req = with_seamless(req);
        }
        let sent = std::time::Instant::now();
        let response = req.send().await.context("failed to connect to server")?;
        let _ = tx.send(StreamEvent::Accepted);
        if !summary
            && let Some(h) = response
                .headers()
                .get(SEAMLESS_HEADER)
                .and_then(|v| v.to_str().ok())
        {
            *LAST_SEAMLESS.lock().unwrap() = Some(h.to_string());
        }

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("API error {status}: {body}");
        }

        let mut stream = response.bytes_stream();
        let mut reader = SseReader {
            sent: Some(sent),
            ..Default::default()
        };
        let mut usage_by = None;
        loop {
            let next = match usage_by {
                Some(deadline) if !reader.done_sent => {
                    match tokio::time::timeout_at(deadline, stream.next()).await {
                        Ok(next) => next,
                        Err(_) => {
                            reader.done(&tx);
                            continue;
                        }
                    }
                }
                _ => stream.next().await,
            };
            let Some(chunk) = next else { break };
            let chunk = match chunk {
                Ok(c) => c,
                Err(_) if reader.finished => break, // the reply itself is complete
                Err(e) => return Err(e).context("stream read error"),
            };
            reader.feed(&chunk, &tx)?;
            if reader.finished && usage_by.is_none() {
                usage_by = Some(tokio::time::Instant::now() + USAGE_GRACE);
            }
        }
        reader.end(&tx)?;
        if summary && !reader.normal_stop {
            return Err(SummaryIncomplete {
                finish: reader.finish.clone(),
            }
            .into());
        }
        Ok(())
    }
}

/// Pieces of a large body go out one at a time, so its upload can be shown
/// (a 75 MB conversation takes a moment even on a local link). The length is
/// given: the server gets an ordinary body, not a chunked one.
const UPLOAD_PIECE: usize = 1 << 20;

fn upload(
    req: reqwest::RequestBuilder,
    bytes: Vec<u8>,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> reqwest::RequestBuilder {
    let total = bytes.len() as u64;
    if bytes.len() <= UPLOAD_PIECE {
        let _ = tx.send(StreamEvent::Sent { sent: total, total });
        return req.body(bytes);
    }
    let bytes = bytes::Bytes::from(bytes);
    let tx = tx.clone();
    let pieces = (0..bytes.len())
        .step_by(UPLOAD_PIECE)
        .map(move |at| bytes.slice(at..(at + UPLOAD_PIECE).min(bytes.len())));
    let mut sent = 0u64;
    let stream = futures::stream::iter(pieces).map(move |piece| {
        sent += piece.len() as u64;
        let _ = tx.send(StreamEvent::Sent { sent, total });
        Ok::<_, std::io::Error>(piece)
    });
    req.header(reqwest::header::CONTENT_LENGTH, total)
        .body(reqwest::Body::wrap_stream(stream))
}

/// The server answered, but the summary stopped for another reason than a
/// normal end (output cap, tool call): the model's fault, not the link's.
#[derive(Debug)]
pub struct SummaryIncomplete {
    /// The server's finish_reason, if it sent one.
    pub finish: Option<String>,
}

impl std::fmt::Display for SummaryIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.finish.as_deref() {
            Some("length") => f.write_str(
                "the summary reached its output cap before it ended \
                 ([context] summary_max_tokens)",
            ),
            Some("tool_calls") => f.write_str("the model called a tool instead of summarising"),
            Some(other) => write!(f, "summary ended without a normal stop ({other})"),
            None => f.write_str("summary ended without a normal stop"),
        }
    }
}

impl std::error::Error for SummaryIncomplete {}

/// Turns the bytes of a reply into events. Works on bytes until a line is
/// complete: a network chunk may end in the middle of a character.
/// How long a finished reply waits for its usage chunk.
const USAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct SseReader {
    buf: Vec<u8>,
    /// A finish_reason arrived.
    finished: bool,
    /// Done has been sent. It waits for the usage chunk, which strata sends
    /// after the finish_reason: a request that follows the reply before its
    /// count arrives would size the whole uncompacted history.
    done_sent: bool,
    normal_stop: bool,
    finish: Option<String>,
    /// The "[DONE]" line arrived.
    done_line: bool,
    /// When the request went out, and the first and last output arrived:
    /// the clock for servers that send no `timings`.
    sent: Option<std::time::Instant>,
    first: Option<std::time::Instant>,
    last: Option<std::time::Instant>,
}

impl SseReader {
    pub(crate) fn feed(
        &mut self,
        chunk: &[u8],
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.line(&String::from_utf8_lossy(&line), tx)?;
        }
        Ok(())
    }

    fn done(&mut self, tx: &mpsc::UnboundedSender<StreamEvent>) {
        if !std::mem::replace(&mut self.done_sent, true) {
            let _ = tx.send(StreamEvent::Done);
        }
    }

    /// The connection closed.
    fn end(&mut self, tx: &mpsc::UnboundedSender<StreamEvent>) -> Result<()> {
        let rest = std::mem::take(&mut self.buf);
        self.line(&String::from_utf8_lossy(&rest), tx)?;
        if !self.finished {
            // Without either end marker the reply was cut off; what there is
            // of a tool call must not be run.
            if !self.done_line {
                anyhow::bail!("the connection closed before the reply was complete");
            }
        }
        self.done(tx);
        Ok(())
    }

    fn line(&mut self, line: &str, tx: &mpsc::UnboundedSender<StreamEvent>) -> Result<()> {
        if let Some(secs) = line.trim().strip_prefix(": strata-seamless waiting ") {
            let _ = tx.send(StreamEvent::ServerWait(secs.parse().unwrap_or(0)));
            return Ok(());
        }
        if line.starts_with(':') {
            let _ = tx.send(StreamEvent::Beat);
            return Ok(());
        }
        if let Some(data) = line.trim().strip_prefix("data:").map(str::trim) {
            if data == "[DONE]" {
                self.done_line = true;
                if self.finished {
                    self.done(tx);
                }
            } else if data.contains("\"error\"")
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(data)
                && let Some(e) = v.get("error").filter(|e| !e.is_null())
            {
                if self.finished {
                    self.done(tx); // the reply itself is complete
                }
                let msg = e.get("message").and_then(|m| m.as_str());
                anyhow::bail!("server error: {}", msg.map_or(e.to_string(), String::from));
            }
        }
        let Some(resp) = parse_sse_line(line) else {
            return Ok(());
        };
        if let Some(pp) = resp.prompt_progress {
            let _ = tx.send(StreamEvent::PromptProgress(pp));
        }
        let mut output = false;
        for choice in &resp.choices {
            if let Some(ref delta) = choice.delta {
                if let Some(ref r) = delta.reasoning_content
                    && !r.is_empty()
                {
                    output = true;
                    let _ = tx.send(StreamEvent::Reasoning(r.clone()));
                }
                if let Some(ref content) = delta.content {
                    output |= !content.is_empty();
                    let _ = tx.send(StreamEvent::Token(content.clone()));
                }
                for tc in delta.tool_calls.iter().flatten() {
                    output = true;
                    let _ = tx.send(StreamEvent::ToolCallDelta(tc.clone()));
                }
            }
            if choice.finish_reason.is_some() && !self.finished {
                self.normal_stop = choice.finish_reason.as_deref() == Some("stop");
                self.finish = choice.finish_reason.clone();
                self.finished = true;
            }
        }
        if output {
            let now = std::time::Instant::now();
            self.first.get_or_insert(now);
            self.last = Some(now);
        }
        if let Some(mut usage) = resp.usage {
            usage.speed = resp
                .timings
                .as_ref()
                .and_then(Speed::from_timings)
                .or_else(|| Speed::measured(&usage, self.sent?, self.first?, self.last?));
            let _ = tx.send(StreamEvent::Usage(usage));
            if self.finished {
                self.done(tx);
            }
        }
        Ok(())
    }
}

/// The body sent to `url`: the request, `return_progress` for streaming,
/// and `extra` fields, the last two only where unknown fields are accepted.
/// Strata's seamless compaction: a strata server that reports `"seamless"` in /health compacts the conversation in the
/// background when the request carries this header, and sends the compacted form to the model; other servers ignore
/// it. `CHATUS_SEAMLESS=0` leaves it out. Summary requests never carry it.
pub const SEAMLESS_HEADER: &str = "X-Strata-Seamless";

/// `[context] keep_thoughts`, told to the server with each opted-in request: it leaves out older thinking the same way.
pub const KEEP_THOUGHTS_HEADER: &str = "X-Strata-Keep-Thoughts";
static KEEP_THOUGHTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(2);

pub fn set_keep_thoughts(n: usize) {
    KEEP_THOUGHTS.store(n, std::sync::atomic::Ordering::Relaxed);
}

fn seamless_headers(
    req: reqwest::RequestBuilder,
    on: bool,
    keep: usize,
) -> reqwest::RequestBuilder {
    if !on {
        return req;
    }
    req.header(SEAMLESS_HEADER, "1")
        .header(KEEP_THOUGHTS_HEADER, keep.to_string())
}

/// The opt-in and its settings, for every request that must see the same prompt.
pub fn with_seamless(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let keep = KEEP_THOUGHTS.load(std::sync::atomic::Ordering::Relaxed);
    seamless_headers(req, seamless_on(), keep)
}

#[cfg(test)]
mod seamless_header_tests {
    #[test]
    fn opted_in_requests_say_how_many_thoughts_to_keep() {
        let build = |on, keep| {
            super::seamless_headers(reqwest::Client::new().post("http://localhost/x"), on, keep)
                .build()
                .unwrap()
        };
        for keep in [0, 1, 5] {
            let r = build(true, keep);
            assert_eq!(r.headers()[super::SEAMLESS_HEADER], "1");
            assert_eq!(r.headers()[super::KEEP_THOUGHTS_HEADER], keep.to_string());
        }
        assert!(build(false, 2).headers().is_empty());
    }
}

static SERVER_SEAMLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SERVER_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SERVER_OVERSIZE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_SEAMLESS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The header goes out only to a server whose /health says it compacts (`"seamless": "opt-in"` or `"all"`),
/// and not with `CHATUS_SEAMLESS=0`.
pub fn seamless_on() -> bool {
    SERVER_SEAMLESS.load(std::sync::atomic::Ordering::Relaxed)
        && std::env::var("CHATUS_SEAMLESS").map_or(true, |v| v != "0")
}

/// Does the server hold a request that is nearly too long until it has compacted the conversation? Then a summary
/// of our own is the last resort.
pub fn server_waits() -> bool {
    seamless_on() && SERVER_WAITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Can the server compact a conversation that is already larger than the context window?
pub fn server_takes_oversize() -> bool {
    server_waits() && SERVER_OVERSIZE.load(std::sync::atomic::Ordering::Relaxed)
}

/// What the server said about the active server's compaction (from /health), set by the context-limit lookup.
pub fn set_server_seamless(on: bool) {
    SERVER_SEAMLESS.store(on, std::sync::atomic::Ordering::Relaxed);
    if !on {
        SERVER_WAITS.store(false, std::sync::atomic::Ordering::Relaxed);
        SERVER_OVERSIZE.store(false, std::sync::atomic::Ordering::Relaxed);
        *LAST_SEAMLESS.lock().unwrap() = None;
    }
}

/// The last reply's `X-Strata-Seamless` header ("on", or "compacted; replaced=N; prompt=M", plus "job=..."), for /usage.
pub fn last_seamless() -> Option<String> {
    LAST_SEAMLESS.lock().unwrap().clone()
}

/// Does the server at `url` (an OpenAI base URL) compact opted-in conversations in the background?
#[cfg(not(tarpaulin_include))]
pub async fn probe_seamless(client: &ApiClient) -> bool {
    let root =
        crate::api::context::server_root(client.server().url.trim_end_matches('/')).to_string();
    match client.get_json(&format!("{root}/health")).await {
        Ok(v) => {
            let on = matches!(
                v.get("seamless").and_then(|s| s.as_str()),
                Some("opt-in") | Some("all")
            );
            let waits = on && v.get("seamless_wait").and_then(|w| w.as_bool()) == Some(true);
            SERVER_WAITS.store(waits, std::sync::atomic::Ordering::Relaxed);
            let oversize = v.get("seamless_oversize").and_then(|w| w.as_bool()) == Some(true);
            SERVER_OVERSIZE.store(waits && oversize, std::sync::atomic::Ordering::Relaxed);
            on
        }
        Err(_) => false,
    }
}

fn full_body(
    url: &str,
    request: &ChatRequest,
    extra: serde_json::Value,
) -> Result<serde_json::Value> {
    let mut body = request_body(request)?;
    if wants_progress(url) {
        if request.stream {
            body["return_progress"] = serde_json::Value::Bool(true);
        }
        if let serde_json::Value::Object(fields) = extra {
            for (k, v) in fields {
                body[k] = v;
            }
        }
    }
    Ok(body)
}

/// Ask for prompt reading progress (`return_progress`, llama.cpp and strata;
/// others ignore it) except where unknown fields are rejected.
fn wants_progress(url: &str) -> bool {
    !url.contains("api.openai.com")
}

/// The JSON body for a chat request. Streaming requests ask for the usage
/// chunk explicitly (OpenAI `stream_options.include_usage`); strata usually
/// sends it anyway, but once in a tool loop it did not and the context gauge
/// went stale. Not part of the rendered prompt, so the cache is unaffected.
pub fn request_body(request: &crate::api::types::ChatRequest) -> Result<serde_json::Value> {
    let mut body = serde_json::to_value(request)?;
    // pictures tools returned (marker lines) go out as image_url parts
    crate::api::media::expand(&mut body);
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
    /// How far the server is in reading the prompt (before the first token).
    PromptProgress(PromptProgress),
    /// The server holds the request until it has compacted the conversation;
    /// seconds waited so far.
    ServerWait(u64),
    /// `sent` of the body's `total` bytes are out.
    Sent {
        sent: u64,
        total: u64,
    },
    /// The server answered (status and headers).
    Accepted,
    /// A keep-alive comment: the server is there.
    Beat,
    Done,
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_waiting_comment_says_how_long_and_other_comments_are_beats() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut r = super::SseReader::default();
        r.feed(b": keep-alive\n\n: strata-seamless waiting 15\n\n", &tx)
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(super::StreamEvent::Beat)));
        assert!(matches!(
            rx.try_recv(),
            Ok(super::StreamEvent::ServerWait(15))
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_reply_ends_even_if_the_server_holds_the_stream_open_without_usage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0; 4096]).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
                .await
                .unwrap();
            // Keep-alives only: no usage, no [DONE], no close.
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if sock.write_all(b": keep-alive\n\n").await.is_err() {
                    break;
                }
            }
        });
        let client = super::ApiClient::new(crate::config::settings::ServerConfig {
            name: "test".into(),
            url,
            api_key: None,
        });
        let request = crate::api::types::ChatRequest {
            model: "m".into(),
            messages: vec![],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            reasoning_effort: None,
            chat_template_kwargs: None,
            reasoning_budget_tokens: None,
            wire: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            client
                .stream_request_as(request, serde_json::Value::Null, tx, false, false)
                .await
        });
        let done = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while let Some(ev) = rx.recv().await {
                match ev {
                    super::StreamEvent::Done => return true,
                    super::StreamEvent::Sent { .. }
                    | super::StreamEvent::Accepted
                    | super::StreamEvent::Beat => {}
                    _ => return false,
                }
            }
            false
        })
        .await;
        task.abort();
        server.abort();
        assert_eq!(done, Ok(true));
    }

    /// A large body goes out in pieces that are counted, with its length
    /// given: the server sees an ordinary body, not a chunked one.
    #[tokio::test]
    async fn a_large_body_is_counted_out_with_its_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            let mut buf = vec![0; 1 << 16];
            let (head, length) = loop {
                let n = sock.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
                if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .expect("a length")
                        .trim()
                        .parse()
                        .unwrap();
                    got.drain(..end + 4);
                    break (head, length);
                }
            };
            while got.len() < length {
                let n = sock.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                .await
                .unwrap();
            (
                head,
                serde_json::from_slice::<serde_json::Value>(&got).is_ok(),
            )
        });
        let client = super::ApiClient::new(crate::config::settings::ServerConfig {
            name: "test".into(),
            url,
            api_key: None,
        });
        let request = crate::api::types::ChatRequest {
            model: "m".into(),
            messages: vec![crate::api::types::Message {
                role: "user".into(),
                content: Some("x".repeat(3 << 20)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            reasoning_effort: None,
            chat_template_kwargs: None,
            reasoning_budget_tokens: None,
            wire: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client
            .stream_request_as(request, serde_json::Value::Null, tx, false, false)
            .await
            .unwrap();
        let (head, whole) = server.await.unwrap();
        assert!(!head.contains("transfer-encoding"), "{head}");
        assert!(whole, "the body arrived whole");
        let mut sent = Vec::new();
        let mut accepted_after_sent = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                super::StreamEvent::Sent { sent: s, total } => sent.push((s, total)),
                super::StreamEvent::Accepted => {
                    accepted_after_sent = sent.last().is_some_and(|(s, t)| s == t)
                }
                _ => {}
            }
        }
        assert!(sent.len() >= 3, "{sent:?}");
        assert!(sent.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(accepted_after_sent);
    }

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
            wire: None,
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

    #[test]
    fn prompt_progress_chunks_become_events() {
        let (res, evs) = read(&[
            b"data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null}],\"prompt_progress\":{\"total\":5000,\"cache\":1000,\"processed\":3000,\"time_ms\":4000}}\n",
            b"data: {\"choices\":[],\"prompt_progress\":{\"total\":10,\"cache\":0,\"processed\":5,\"time_ms\":1}}\n",
            b"data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n",
            b"data: [DONE]\n",
        ]);
        res.unwrap();
        let pp = match &evs[0] {
            StreamEvent::PromptProgress(p) => *p,
            e => panic!("{e:?}"),
        };
        assert_eq!(pp.fraction(), 0.5);
        assert_eq!(pp.eta_secs(), Some(4));
        assert!(matches!(evs[1], StreamEvent::PromptProgress(_)));
        assert!(matches!(&evs[2], StreamEvent::Token(t) if t == "Hi"));
    }

    #[test]
    fn usage_carries_the_server_timings_or_the_client_clock() {
        let usage = |evs: &[StreamEvent]| {
            evs.iter()
                .find_map(|e| match e {
                    StreamEvent::Usage(u) => Some(u.clone()),
                    _ => None,
                })
                .unwrap()
        };
        let (res, evs) = read(&[
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n",
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":2,\"total_tokens\":102},\"timings\":{\"prompt_n\":100,\"prompt_per_second\":800.5,\"predicted_n\":2,\"predicted_per_second\":40.0}}\n",
            b"data: [DONE]\n",
        ]);
        res.unwrap();
        let s = usage(&evs).speed.unwrap();
        assert_eq!(
            (s.prefill_rate, s.gen_rate, s.measured),
            (Some(800.5), Some(40.0), false)
        );

        // No timings and no request clock (the test reader): no speed.
        let (_, evs) = read(&[
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1,\"total_tokens\":11}}\n",
        ]);
        assert!(usage(&evs).speed.is_none());
    }

    #[test]
    fn a_cut_off_summary_says_why() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut r = SseReader::default();
        r.feed(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"1. Primary\"},\"finish_reason\":\"length\"}]}\n",
            &tx,
        )
        .unwrap();
        assert!(!r.normal_stop);
        let e = SummaryIncomplete { finish: r.finish };
        assert!(e.to_string().contains("output cap"), "{e}");
        let e = SummaryIncomplete {
            finish: Some("tool_calls".into()),
        };
        assert!(e.to_string().contains("called a tool"), "{e}");
    }

    #[test]
    fn progress_is_not_asked_of_openai() {
        assert!(super::wants_progress("http://127.0.0.1:8080/v1"));
        assert!(!super::wants_progress("https://api.openai.com/v1"));
    }

    #[test]
    fn body_carries_progress_and_extra_fields_except_to_openai() {
        let r = crate::api::types::ChatRequest {
            model: "m".into(),
            messages: vec![],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            reasoning_budget_tokens: Some(1024),
            wire: None,
        };
        let extra = serde_json::json!({"strata_checkpoint": false});
        let b = super::full_body("http://127.0.0.1:8080/v1", &r, extra.clone()).unwrap();
        assert_eq!(b["return_progress"], true);
        assert_eq!(b["strata_checkpoint"], false);
        assert_eq!(b["reasoning_budget_tokens"], 1024);
        assert_eq!(b["stream_options"]["include_usage"], true);
        let b = super::full_body("https://api.openai.com/v1", &r, extra).unwrap();
        assert!(b.get("return_progress").is_none() && b.get("strata_checkpoint").is_none());
        let b = super::full_body("http://x/v1", &r, serde_json::Value::Null).unwrap();
        assert!(b.get("strata_checkpoint").is_none());
    }
}
