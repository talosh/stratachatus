//! `/btw <question>`: a side question about the conversation, answered in a
//! panel under the chat while the main work goes on. Nothing is added to the
//! conversation. The request is the conversation as it stands (complete tool
//! rounds only) plus the question, built like a normal turn so the server's
//! prompt cache is reused; strata is asked not to keep it as a conversation
//! (`strata_checkpoint: false`), so it does not displace the main chat.

use std::time::Instant;

use tokio::sync::mpsc;

use crate::api::client::{ApiClient, StreamEvent};
use crate::api::types::{Message, PromptProgress};
use crate::app::App;
use crate::event::AppEvent;

/// Cap on the side answer's thinking (the budget is not part of the prompt,
/// so lowering it keeps the cache).
const BTW_THINK_BUDGET: u32 = 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Sent; the server is still on other work (one request at a time).
    Waiting,
    Reading(PromptProgress),
    Thinking,
    Writing,
    Done,
    Failed(String),
}

pub struct Btw {
    pub id: u64,
    pub question: String,
    pub answer: String,
    /// Characters of reasoning so far (shown as an estimate of tokens).
    pub thinking_chars: usize,
    pub wanted_tool: bool,
    pub phase: Phase,
    pub started: Instant,
    task: Option<tokio::task::AbortHandle>,
}

impl Btw {
    pub fn finished(&self) -> bool {
        matches!(self.phase, Phase::Done | Phase::Failed(_))
    }
}

impl Drop for Btw {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

/// The conversation up to its last complete point: an assistant message
/// whose tool calls do not all have results yet is dropped with its partial
/// results, so the request is valid in the middle of a tool round.
pub fn complete_prefix(conv: &[Message]) -> Vec<Message> {
    let mut end = conv.len();
    if let Some(i) = conv.iter().rposition(|m| {
        m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
    }) {
        let calls = conv[i].tool_calls.as_ref().map_or(0, Vec::len);
        let results = conv[i + 1..].iter().filter(|m| m.role == "tool").count();
        if results < calls {
            end = i;
        }
    }
    conv[..end].to_vec()
}

pub fn question_text(q: &str) -> String {
    format!(
        "[Side question from the user while you work. Answer it briefly from what you \
         already know of this conversation. Do not call tools. This exchange is not \
         kept: afterwards you continue exactly where you were.]\n\n{q}"
    )
}

impl App {
    pub fn start_btw(&mut self, arg: Option<&str>) -> Option<String> {
        let Some(q) = arg.map(str::trim).filter(|q| !q.is_empty()) else {
            return Some(
                "Usage: /btw <question> — a side question about this conversation, answered \
                 below the chat without interrupting the model (Esc closes it)."
                    .into(),
            );
        };
        let mut messages = complete_prefix(&self.conversation);
        messages.push(Message {
            role: "user".into(),
            content: Some(question_text(q)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        let mut request = self.build_request(messages, None);
        request.reasoning_budget_tokens = Some(
            request
                .reasoning_budget_tokens
                .map_or(BTW_THINK_BUDGET, |b| b.min(BTW_THINK_BUDGET)),
        );

        self.btw_seq += 1;
        let id = self.btw_seq;
        let tx = self.event_tx.clone();
        let client = ApiClient::new(self.api_client.server().clone());
        let handle = tokio::spawn(async move {
            let (stx, mut srx) = mpsc::unbounded_channel();
            let forward = async {
                while let Some(event) = srx.recv().await {
                    let _ = tx.send(AppEvent::Btw { id, event });
                }
            };
            let extra = serde_json::json!({ "strata_checkpoint": false });
            let (sent, ()) = tokio::join!(client.chat_stream_with(request, extra, stx), forward);
            if let Err(e) = sent {
                let _ = tx.send(AppEvent::BtwFailed {
                    id,
                    error: format!("{e:#}"),
                });
            }
        });
        // Replaces (and so cancels) an earlier one.
        self.btw = Some(Btw {
            id,
            question: q.to_string(),
            answer: String::new(),
            thinking_chars: 0,
            wanted_tool: false,
            phase: Phase::Waiting,
            started: Instant::now(),
            task: Some(handle.abort_handle()),
        });
        self.scroll_top = None;
        None
    }

    pub fn handle_btw_event(&mut self, id: u64, event: StreamEvent) {
        let Some(b) = self.btw.as_mut().filter(|b| b.id == id) else {
            return;
        };
        if b.finished() {
            return;
        }
        match event {
            StreamEvent::PromptProgress(pp) => {
                if matches!(b.phase, Phase::Waiting | Phase::Reading(_)) {
                    b.phase = Phase::Reading(pp);
                }
            }
            StreamEvent::Reasoning(t) => {
                b.thinking_chars += t.len();
                b.phase = Phase::Thinking;
            }
            StreamEvent::Token(t) => {
                if !t.is_empty() {
                    b.answer.push_str(&t);
                    b.phase = Phase::Writing;
                }
            }
            StreamEvent::ToolCallDelta(_) => b.wanted_tool = true,
            StreamEvent::Usage(_) => {}
            StreamEvent::Done => {
                b.phase = Phase::Done;
                b.task = None;
            }
        }
    }

    pub fn handle_btw_failed(&mut self, id: u64, error: String) {
        if let Some(b) = self.btw.as_mut().filter(|b| b.id == id) {
            b.phase = Phase::Failed(error);
            b.task = None;
        }
    }

    /// Esc: close the panel (and stop the request if it still runs).
    pub fn close_btw(&mut self) -> bool {
        self.btw.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{FunctionCall, ToolCall};

    fn msg(role: &str) -> Message {
        Message {
            role: role.into(),
            content: Some("x".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn calls(n: usize) -> Message {
        let mut m = msg("assistant");
        m.tool_calls = Some(
            (0..n)
                .map(|i| ToolCall {
                    id: format!("c{i}"),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: "shell".into(),
                        arguments: "{}".into(),
                    },
                })
                .collect(),
        );
        m
    }

    #[test]
    fn incomplete_tool_round_is_left_out() {
        let conv = vec![msg("system"), msg("user"), calls(2), msg("tool")];
        assert_eq!(complete_prefix(&conv).len(), 2);
        let conv = vec![
            msg("system"),
            msg("user"),
            calls(2),
            msg("tool"),
            msg("tool"),
        ];
        assert_eq!(complete_prefix(&conv).len(), 5);
        let conv = vec![msg("system"), msg("user"), msg("assistant")];
        assert_eq!(complete_prefix(&conv).len(), 3);
    }

    #[tokio::test]
    async fn events_fill_the_panel_and_stale_ones_are_ignored() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app =
            crate::app::App::new(Default::default(), Default::default(), tx, None).unwrap();
        // No real server: port 9 refuses connections.
        app.api_client
            .set_server(crate::config::settings::ServerConfig {
                name: "none".into(),
                url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
            });
        app.start_btw(Some("what file?"));
        let id = app.btw.as_ref().unwrap().id;
        app.handle_btw_event(id + 1, StreamEvent::Token("stale".into()));
        app.handle_btw_event(id, StreamEvent::Reasoning("hmm".into()));
        assert_eq!(app.btw.as_ref().unwrap().phase, Phase::Thinking);
        app.handle_btw_event(id, StreamEvent::Token("main.rs".into()));
        app.handle_btw_event(id, StreamEvent::Done);
        let b = app.btw.as_ref().unwrap();
        assert_eq!((b.answer.as_str(), b.finished()), ("main.rs", true));
        let len = app.conversation.len();
        assert!(app.close_btw() && app.btw.is_none());
        assert_eq!(app.conversation.len(), len, "nothing kept");
        assert!(app.start_btw(None).is_some(), "usage without a question");
    }
}
