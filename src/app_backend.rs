//! The server changes under a running chatus.
//!
//! The owner restarts the server with another context size, or puts another
//! model on the same port (Qwen4 and Mistral Nemo on 8080). A chatus that keeps
//! the old size compacts at the wrong point: at 147,456 its last resort starts
//! a summary of its own at 135,291 tokens, while a server of 196,608 tokens
//! compacts at 118,784 and lets the prompt grow to 178,913 meanwhile. So:
//! - every strata reply names the context window (`X-Strata-Context`): a new
//!   value is taken at once, for the next threshold check already, and the
//!   model's name and thinking levels are looked up again;
//! - after a request that found no server (a restart), or a 502/503, the
//!   server is looked up again as soon as its `/health` answers, and when the
//!   periodic health check sees it come back;
//! - nothing known is forgotten while a lookup runs: without a window the
//!   threshold falls back to `compact_at_tokens` (92,000), and a request in
//!   that moment would start a summary;
//! - the running turn goes on (`change_context_backend` would stop it).

use std::time::Duration;

use crate::api::client::{self, ApiClient};
use crate::app::{App, ChatEntry};
use crate::event::AppEvent;

/// How often, and how long, `/health` is asked after the server went away.
const BACK_EVERY: Duration = Duration::from_secs(2);
const BACK_FOR: Duration = Duration::from_secs(30 * 60);

impl App {
    /// A reply named the server's context window.
    pub(crate) fn learn_server_context(&mut self, n: u64) {
        let was = self.context_limit.map(|(w, _)| w);
        if was == Some(n) {
            return;
        }
        self.context_limit = Some((n, "X-Strata-Context"));
        let Some(w) = was else {
            return;
        };
        self.messages.push(ChatEntry::System(format!(
            "The server's context is now {} tokens (was {}): its compaction and chatus's last \
             resort follow it from this request on.",
            crate::api::context::grouped(n),
            crate::api::context::grouped(w)
        )));
        self.relearn_backend();
    }

    /// Look the server up again (window, model, levels, compaction) and keep
    /// what is known until it answers.
    pub(crate) fn relearn_backend(&mut self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (client, tx) = (
            ApiClient::new(self.api_client.server().clone()),
            self.event_tx.clone(),
        );
        let (server, model) = (self.active_server_name.clone(), self.active_model.clone());
        rt.spawn(async move {
            let b = client::lookup_backend(&client, &model).await;
            let _ = tx.send(AppEvent::ContextLimit {
                server,
                model,
                limit: b.limit,
                slots: b.slots,
                info: b.info,
            });
        });
    }

    /// A main request found no server (or a 502/503, or its stream broke
    /// off): once `/health` answers again, look it up again. One watch at a
    /// time.
    pub(crate) fn relearn_when_back(&mut self) {
        if self
            .backend_watch
            .as_ref()
            .is_some_and(|h| !h.is_finished())
        {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (client, tx) = (
            ApiClient::new(self.api_client.server().clone()),
            self.event_tx.clone(),
        );
        let (server, model) = (self.active_server_name.clone(), self.active_model.clone());
        self.backend_watch = Some(rt.spawn(async move {
            let since = std::time::Instant::now();
            while !client::health_answers(&client).await {
                if since.elapsed() > BACK_FOR {
                    return;
                }
                tokio::time::sleep(BACK_EVERY).await;
            }
            let b = client::lookup_backend(&client, &model).await;
            let _ = tx.send(AppEvent::ContextLimit {
                server,
                model,
                limit: b.limit,
                slots: b.slots,
                info: b.info,
            });
        }));
    }

    /// What a lookup found. A lookup that got no window (the server did not
    /// answer) changes nothing that is known: the threshold would fall back
    /// to `compact_at_tokens` meanwhile.
    pub fn apply_context_limit(
        &mut self,
        limit: Option<(u64, &'static str)>,
        slots: Option<u32>,
        info: crate::api::context::ModelInfo,
    ) {
        if limit.is_none() && self.context_limit.is_some() {
            return;
        }
        if let (Some((n, _)), Some((w, _))) = (limit, self.context_limit)
            && n != w
            && self.conversation.iter().any(|m| m.role != "system")
        {
            self.messages.push(ChatEntry::System(format!(
                "The server's context is now {} tokens (was {}).",
                crate::api::context::grouped(n),
                crate::api::context::grouped(w)
            )));
        }
        self.context_limit = limit;
        self.server_slots = slots.or(self.server_slots);
        self.apply_model_info(info);
    }

    /// The periodic health check: a server that comes back may be another one.
    pub fn health_checked(&mut self, healthy: bool) {
        let back = healthy && self.server_healthy == Some(false);
        self.server_healthy = Some(healthy);
        if back {
            self.relearn_backend();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    fn app() -> App {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap()
    }

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    /// A seamless chat of 150,000 tokens with a reply on its way.
    fn busy_chat(window: u64) -> App {
        let mut a = app();
        a.context_limit = Some((window, "/models"));
        a.conversation.push(msg("user", "scan"));
        a.context_used = Some((150_000, false));
        a.usage_conv_len = a.conversation.len();
        a.turn_busy = true;
        a.streaming_reply = true;
        a.waiting_for_response = true;
        a
    }

    #[test]
    fn a_larger_window_from_the_reply_needs_no_summary_and_the_turn_goes_on() {
        let mut a = busy_chat(147_456);
        let over = |a: &App| {
            a.compact_threshold_for(true)
                .is_some_and(|t| a.estimate_prompt_tokens() >= t)
        };
        assert_eq!(a.compact_threshold_for(true), Some(135_291));
        assert!(over(&a), "with the old window it would summarise");
        a.handle_stream_event(client::StreamEvent::ServerContext(196_608));
        assert_eq!(a.context_limit, Some((196_608, "X-Strata-Context")));
        assert_eq!(a.compact_threshold_for(true), Some(183_460));
        assert!(!over(&a));
        assert!(
            a.turn_busy && a.streaming_reply && a.waiting_for_response,
            "the running turn goes on"
        );
        assert!(a.messages.iter().any(|m| matches!(
            m,
            ChatEntry::System(s) if s.contains("196,608") && s.contains("147,456")
        )));
        // the same value again says nothing
        let n = a.messages.len();
        a.handle_stream_event(client::StreamEvent::ServerContext(196_608));
        assert_eq!(a.messages.len(), n);
    }

    #[test]
    fn a_smaller_window_brings_the_threshold_down() {
        let mut a = busy_chat(196_608);
        assert_eq!(a.compact_threshold_for(true), Some(183_460));
        a.handle_stream_event(client::StreamEvent::ServerContext(147_456));
        assert_eq!(a.compact_threshold_for(true), Some(135_291));
        assert!(a.turn_busy, "the turn goes on");
    }

    #[test]
    fn a_lookup_that_got_nothing_keeps_the_window() {
        let mut a = busy_chat(196_608);
        a.apply_context_limit(None, None, Default::default());
        assert_eq!(a.context_limit, Some((196_608, "/models")));
        a.apply_context_limit(Some((147_456, "/models")), Some(1), Default::default());
        assert_eq!(a.context_limit, Some((147_456, "/models")));
        assert_eq!(a.server_slots, Some(1));
        // a fresh lookup (start, /server) begins from nothing: none is none
        let mut b = app();
        b.apply_context_limit(None, None, Default::default());
        assert_eq!(b.context_limit, None);
    }

    #[test]
    fn errors_that_may_mean_another_server() {
        for e in [
            "failed to connect to server",
            "API error 502 Bad Gateway: ",
            "API error 503 Service Unavailable: loading",
            "error decoding response body",
            "connection closed before message completed",
        ] {
            assert!(client::backend_gone(e), "{e}");
        }
        assert!(!client::backend_gone(
            "API error 400 Bad Request: request exceeds the context window"
        ));
    }

    #[tokio::test]
    async fn a_server_that_comes_back_with_another_window_is_learnt() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        // health, then /models (and /props, /health of the lookup), all from one script.
        // No seamless in /health: what it says is process-wide, and the other
        // tests run with it off.
        let served = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = if path.ends_with("/models") {
                    r#"{"data":[{"id":"mistral_nemo","max_model_len":196608,"reasoning_efforts":["off","low","high","xhigh"],"thinking_off":true}]}"#.to_string()
                } else if path.ends_with("/health") {
                    r#"{"status":"ok","max_context":196608}"#.to_string()
                } else {
                    "{}".to_string()
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let client = ApiClient::new(crate::config::settings::ServerConfig {
            name: "t".into(),
            url,
            api_key: None,
        });
        assert!(client::health_answers(&client).await);
        let b = client::lookup_backend(&client, "strata-q6").await;
        assert_eq!(b.limit, Some((196_608, "/models")));
        assert_eq!(b.info.served.as_deref(), Some("mistral_nemo"));
        let mut a = busy_chat(147_456);
        a.active_model = "strata-q6".into();
        a.apply_context_limit(b.limit, b.slots, b.info);
        assert_eq!(a.context_limit, Some((196_608, "/models")));
        assert_eq!(a.active_model, "mistral_nemo", "the model's name follows");
        assert!(a.turn_busy);
        served.abort();
    }
}
