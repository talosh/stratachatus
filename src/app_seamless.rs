//! When a server that compacts the conversation itself refuses it.
//!
//! strata's seamless compaction knows a conversation by a hash of its
//! messages (role, content, tool calls; not thinking). Its compactions apply
//! only while the history it is sent starts with the messages it compacted.
//! Changing one old message (shortening a tool output, a summary of our own)
//! makes every compaction stop matching, and the next request is the whole
//! history: on 25 Dec 2026 that was 9.65M tokens, and the chat never
//! recovered. So when such a server refuses a request, nothing is changed
//! here: the same history goes out again after [`DELAYS`] (its compaction
//! may finish meanwhile, or fall back to one made without the model). After
//! the last try, continuous operation and scheduled messages are held and
//! the user is told; the history stays as it is.

use std::time::{Duration, Instant};

use crate::app::{App, ChatEntry};

/// Waits before each new try. Strata's compactions take minutes.
pub const DELAYS: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// Tries made after the first refusal.
    pub tries: usize,
    /// When the next goes out; None while one is in flight.
    pub due: Option<Instant>,
}

impl App {
    /// The server refused the history (for its size, or failed on it).
    pub(crate) fn seamless_refused(&mut self, error: &str) {
        self.waiting_for_response = false;
        self.prompt_progress = None;
        self.server_wait = None;
        let tries = self.seamless_retry.map_or(0, |r| r.tries);
        let why = self.refusal_reason(error);
        let Some(&wait) = DELAYS.get(tries) else {
            let text = format!(
                "The server still could not take the conversation after {tries} more tries \
                 ({why}). Nothing in the history was changed. Continuous operation and scheduled \
                 messages are held: /schedule start goes on once the server can compact again \
                 (the header shows its compactions), or start a new chat."
            );
            self.auto.failed(&text);
            self.stop_turn();
            self.unqueue_input();
            self.messages.push(ChatEntry::System(text));
            self.auto_hold("the server cannot take the conversation");
            self.pause_scheduled();
            return;
        };
        self.seamless_retry = Some(Retry {
            tries,
            due: Some(Instant::now() + wait),
        });
        // The turn goes on: nothing else starts while it waits.
        self.turn_busy = true;
        self.messages.push(ChatEntry::System(format!(
            "The server could not take the conversation ({why}). The history stays as it is \
             (the server knows it by its messages): sending it again in {} (try {} of {}).",
            crate::live::clock(wait),
            tries + 1,
            DELAYS.len()
        )));
    }

    /// From the idle tick: send the same history again when it is time.
    pub(crate) fn seamless_retry_tick(&mut self) {
        self.seamless_retry_at(Instant::now());
    }

    pub(crate) fn seamless_retry_at(&mut self, now: Instant) {
        let Some(r) = self.seamless_retry else {
            return;
        };
        if r.due.is_none_or(|due| now < due) || self.waiting_for_response {
            return;
        }
        self.seamless_retry = Some(Retry {
            tries: r.tries + 1,
            due: None,
        });
        self.messages.push(ChatEntry::System(format!(
            "Sending the conversation again, unchanged (try {} of {}).",
            r.tries + 1,
            DELAYS.len()
        )));
        self.request_next();
    }

    /// Scheduled messages wait too: each would only be refused again.
    pub(crate) fn pause_scheduled(&mut self) {
        if let Some(s) = self.scheduler.as_mut()
            && !s.paused
        {
            s.paused = true;
            self.messages.push(ChatEntry::System(
                "Scheduled messages paused: /schedule start or /schedule resume sends them again."
                    .into(),
            ));
        }
    }

    /// What the server said, short, with the reason its last compaction
    /// failed when its status gives one.
    fn refusal_reason(&self, error: &str) -> String {
        let said = serde_json::from_str::<serde_json::Value>(
            error
                .get(error.find('{').unwrap_or(error.len())..)
                .unwrap_or(""),
        )
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| error.to_string());
        let mut said: String = said.chars().take(200).collect();
        if let Some(f) = self
            .seamless
            .status
            .as_ref()
            .and_then(|s| s.last_failure.as_deref())
            .filter(|f| !f.trim().is_empty())
        {
            said.push_str(&format!("; its last compaction failed: {}", f.trim()));
        }
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    const REFUSED: &str = "API error 400 Bad Request: {\"error\":{\"type\":\"invalid_request_error\",\
        \"message\":\"request exceeds the context window: prompt (3654789 tokens) leaves no room \
        to answer in the context (147456); requests are never truncated\"}}";

    fn msg(role: &str, content: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    /// A long seamless chat whose history is far over the window, with
    /// large old tool outputs (what used to be dropped to make room).
    fn oversized() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = AppConfig::default();
        cfg.context.auto_compact = true;
        let mut app = App::new(cfg, McpConfig::default(), tx, None).unwrap();
        app.context_limit = Some((32_768, "test"));
        for i in 0..40 {
            app.conversation.push(msg("user", &format!("check {i}")));
            let mut m = msg("assistant", "looking");
            m.reasoning_content = Some("thinking ".repeat(500));
            app.conversation.push(m);
            app.conversation
                .push(msg("tool", &"book row ".repeat(2_000)));
        }
        app.context_used = Some((9_651_585, false));
        app.usage_conv_len = app.conversation.len();
        app
    }

    fn contents(app: &App) -> Vec<(String, Option<String>)> {
        app.conversation
            .iter()
            .map(|m| (m.role.clone(), m.content.clone()))
            .collect()
    }

    fn notes(app: &App) -> String {
        app.messages
            .iter()
            .filter_map(|m| match m {
                ChatEntry::System(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn a_refused_history_is_sent_again_unchanged_then_held() {
        let mut app = oversized();
        let before = contents(&app);
        assert!(app.hand_to_server(true));
        assert!(app.oversize_sent);

        let t0 = Instant::now();
        app.handle_stream_failed(REFUSED.into());
        assert_eq!(contents(&app), before, "nothing changed");
        assert!(app.compaction.is_none(), "no summary of our own");
        assert_eq!(
            app.seamless_retry.map(|r| r.tries),
            Some(0),
            "{}",
            notes(&app)
        );
        assert!(app.busy(), "the turn waits");
        assert!(notes(&app).contains("request exceeds the context window: prompt (3654789"));
        assert!(notes(&app).contains("try 1 of 3"));

        // Not before its time.
        app.seamless_retry_at(t0 + Duration::from_secs(10));
        assert_eq!(app.seamless_retry.unwrap().tries, 0);

        // Each try: the same history (here sent the way request_next sends
        // it on such a server), refused again.
        for n in 1..=3 {
            let r = app.seamless_retry.unwrap();
            app.seamless_retry = Some(Retry {
                tries: r.tries + 1,
                due: None,
            });
            assert!(app.hand_to_server(true));
            assert_eq!(contents(&app), before, "try {n}");
            app.handle_stream_failed(REFUSED.into());
            assert_eq!(contents(&app), before, "after try {n}");
        }
        assert_eq!(app.seamless_retry, None);
        assert!(!app.busy());
        assert!(
            notes(&app).contains("after 3 more tries"),
            "{}",
            notes(&app)
        );
        assert!(notes(&app).contains("Nothing in the history was changed"));
    }

    #[tokio::test]
    async fn the_tick_sends_it_when_due() {
        let mut app = oversized();
        let t0 = Instant::now();
        app.seamless_retry = Some(Retry {
            tries: 1,
            due: Some(t0 + Duration::from_secs(120)),
        });
        app.seamless_retry_at(t0 + Duration::from_secs(60));
        assert!(app.seamless_retry.unwrap().due.is_some());
        app.seamless_retry_at(t0 + Duration::from_secs(121));
        assert_eq!(
            app.seamless_retry,
            Some(Retry {
                tries: 2,
                due: None
            })
        );
        assert!(notes(&app).contains("unchanged (try 2 of 3)"));
    }

    #[tokio::test]
    async fn a_reply_or_a_stop_ends_the_retries() {
        let mut app = oversized();
        app.seamless_retry = Some(Retry {
            tries: 1,
            due: None,
        });
        app.stop_turn();
        assert_eq!(app.seamless_retry, None);
    }

    #[tokio::test]
    async fn any_failure_of_a_handed_over_history_is_retried_not_compacted_here() {
        for error in [
            "API error 500 Internal Server Error: compaction failed",
            "API error 504 Gateway Timeout: ",
            "stream read error: connection reset by peer",
        ] {
            let mut app = oversized();
            let before = contents(&app);
            assert!(app.hand_to_server(true));
            app.handle_stream_failed(error.into());
            assert_eq!(contents(&app), before, "{error}");
            assert!(app.compaction.is_none(), "{error}");
            assert!(app.seamless_retry.is_some(), "{error}");
        }
    }

    #[tokio::test]
    async fn elsewhere_room_is_still_made_as_before() {
        // Not a server that owns the history: old tool outputs may go.
        let mut app = oversized();
        app.context_used = None;
        let before = contents(&app);
        assert!(app.drop_old_detail());
        assert_ne!(contents(&app), before);
    }
}
