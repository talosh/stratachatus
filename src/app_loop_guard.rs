//! Cutting a reply whose thinking goes in circles (see `crate::loop_guard`)
//! and asking again with a note that says so, for the main chat and for
//! subagents. What was thought stays on screen but not in the conversation:
//! the model sees only the note. After `[thinking] max_cuts` cuts in a row
//! the turn ends instead, as a failed one (in continuous operation the next
//! cycle follows after the usual pause for errors).

use crate::api::types::Message;
use crate::app::{App, ChatEntry};
use crate::autonomy::Origin;
use crate::loop_guard::{self, Verdict};

/// Bytes of the thinking's end quoted in the note when it ran too long.
const ENDING: usize = 1_500;

fn user(content: String) -> Message {
    Message {
        role: "user".into(),
        content: Some(content),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

impl App {
    /// Whether the reply so far is inside an inline `<think>` (servers that
    /// send thinking as text). `text` was just added to it.
    pub(crate) fn inline_thinking(&mut self, text: &str) -> bool {
        let buf = &self.streaming_buffer;
        // A tag may have begun in the piece before.
        let mut from = buf.len().saturating_sub(text.len() + "</think>".len());
        while !buf.is_char_boundary(from) {
            from -= 1;
        }
        let recent = &buf[from..];
        match (recent.rfind("<think>"), recent.rfind("</think>")) {
            (Some(open), Some(close)) => self.inline_think = open > close,
            (Some(_), None) => self.inline_think = true,
            (None, Some(_)) => self.inline_think = false,
            (None, None) => {}
        }
        self.inline_think
    }

    /// Cut the reply in flight and ask again, or end the turn.
    pub(crate) fn cut_thinking(&mut self, verdict: Verdict) {
        if let Some(task) = self.stream_task.take() {
            task.abort();
        }
        // What the cut request still sends is dropped.
        self.request_seq += 1;
        let chars = self.loop_guard.chars;
        let ending = self.loop_guard.ending(ENDING).to_string();
        let (note, line) = loop_guard::nudge(&verdict, chars, &ending);

        let shown = std::mem::take(&mut self.streaming_buffer);
        self.show_streamed(&shown);
        self.reasoning_buffer.clear();
        self.reasoning_open = false;
        self.inline_think = false;
        self.in_thinking = false;
        self.thinking_buffer.clear();
        self.assembling_tool_calls.clear();
        self.waiting_for_response = false;
        self.prompt_progress = None;
        self.server_wait = None;

        let most = self.config.thinking.max_cuts;
        self.loop_cuts += 1;
        if self.loop_cuts > most {
            self.loop_cuts = 0;
            self.messages.push(ChatEntry::System(format!(
                "{line} That makes {} in a row: the turn is stopped.",
                most + 1
            )));
            self.auto.failed("thinking went in circles");
            self.turn_busy = false;
            return;
        }
        self.messages.push(ChatEntry::System(format!(
            "{line} (cut {} of {most} before the turn stops)",
            self.loop_cuts
        )));
        let mut text = note;
        if self.auto.turn_origin() == Origin::Continuation
            && let Some(e) = self.auto_entry()
        {
            text = format!(
                "[Continuous operation \"{}\" · cycle {} · continued · {}]\n{text}",
                e.name,
                self.auto.cycle,
                crate::system_prompt::now_to_the_second()
            );
        }
        self.messages.push(ChatEntry::Hidden(text.clone()));
        let content = self.stamp(text);
        self.conversation.push(user(content));
        self.request_next();
    }

    /// A reply's tool results are all in: whether the turn goes in circles
    /// (see `crate::stuck`). After a few such replies the last result says
    /// how a turn ends; after more the turn is ended here, and true is
    /// returned: no further request is sent.
    pub(crate) fn turn_cannot_end(&mut self) -> bool {
        match crate::stuck::verdict(&self.conversation) {
            crate::stuck::Verdict::Go => false,
            crate::stuck::Verdict::Warn(n) => {
                let last = self.conversation.len().saturating_sub(1);
                if self.conversation.last().is_some_and(|m| m.role == "tool") {
                    self.conversation.update(last, |m| {
                        let content = m.content.get_or_insert_default();
                        content.push_str("\n\n");
                        content.push_str(&crate::stuck::warning(n));
                    });
                    self.messages.push(ChatEntry::System(format!(
                        "{n} replies in a row only ran echo or repeated themselves: the model \
                         is told how a turn ends."
                    )));
                }
                false
            }
            crate::stuck::Verdict::Stop(n) => {
                self.messages.push(ChatEntry::System(format!(
                    "{n} replies in a row only ran echo or repeated themselves: the turn is \
                     ended (the model could not end it)."
                )));
                if self.auto_entry().is_some() {
                    self.auto.ended_note = Some(format!(
                        "Your last turn (cycle {}) did not end by itself: chatus ended it after \
                         {n} replies in a row that only ran echo or said again what you had \
                         already said. Tool calls never end a turn.",
                        self.auto.cycle
                    ));
                }
                self.turn_busy = false;
                true
            }
        }
    }

    /// The same for subagent `index`: ask it again, or end it as failed.
    pub(crate) fn cut_subagent_thinking(&mut self, index: usize, verdict: Verdict) {
        let most = self.config.thinking.max_cuts;
        let state = &mut self.subagent_states[index];
        if let Some(task) = state.task.take() {
            task.abort();
        }
        state.request += 1;
        let chars = state.guard.chars;
        let ending = state.guard.ending(ENDING).to_string();
        let (note, line) = loop_guard::nudge(&verdict, chars, &ending);
        state.streaming_buffer.clear();
        state.assembling_tool_calls.clear();
        state.cuts += 1;
        if state.cuts > most {
            let cuts = state.cuts;
            self.handle_subagent_failed(index, format!("{line} ({cuts} in a row)"));
            return;
        }
        state.conversation.push(user(note));
        self.messages.push(ChatEntry::System(format!(
            "agent-{index}: {line} (cut {} of {most})",
            state.cuts
        )));
        self.start_subagent_streaming(index);
    }

    /// Whether events of subagent request `request` are still wanted.
    pub fn subagent_request_current(&self, index: usize, request: u64) -> bool {
        self.subagent_states
            .get(index)
            .is_some_and(|s| s.request == request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::client::StreamEvent;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;
    use crate::loop_guard::LoopGuard;

    const STUTTER: &str = "OK.\n\nLet me do it.\n\nI'll call the shell tool.\n\nCalling now.\n\n";

    fn app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        app.conversation.push(user("check the tape".into()));
        app
    }

    /// Stream `piece` as reasoning until the reply is cut; how many went.
    fn think_until_cut(app: &mut App, piece: &str) -> usize {
        let seq = app.request_seq;
        for n in 1..2_000 {
            app.handle_stream_event(StreamEvent::Reasoning(piece.into()));
            if app.request_seq != seq {
                return n;
            }
        }
        panic!("not cut");
    }

    fn notes(app: &App) -> usize {
        let cut = |m: &&Message| {
            m.role == "user"
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("[chatus] Your reasoning was cut off"))
        };
        app.conversation.iter().filter(cut).count()
    }

    #[tokio::test]
    async fn a_looping_reply_is_cut_and_asked_again_then_the_turn_stops() {
        let mut app = app();
        app.loop_guard = LoopGuard::new(0, true);
        app.turn_busy = true;
        let before = app.conversation.len();
        let n = think_until_cut(&mut app, STUTTER);
        assert!(n * STUTTER.len() > loop_guard::SUSTAIN, "{n}");
        // Shown, but the conversation has only the note after the question.
        assert!(app.messages.iter().any(|m| matches!(m, ChatEntry::Thinking { content, .. } if content.contains("I'll call the shell tool."))));
        assert!(app.messages.iter().any(|m| matches!(m, ChatEntry::System(s) if s.contains("Thinking went in circles") && s.contains("cut 1 of 2"))));
        assert_eq!(app.conversation.len(), before + 1);
        assert_eq!(notes(&app), 1);
        assert!(
            app.conversation[before]
                .content
                .as_deref()
                .unwrap()
                .contains("«I'll call the shell tool.»")
        );
        assert!(app.streaming_buffer.is_empty() && app.reasoning_buffer.is_empty());
        assert!(app.busy(), "asked again");
        assert_eq!(app.loop_cuts, 1);

        // The next request (its guard comes from the config) loops too.
        app.loop_guard = LoopGuard::new(0, true);
        think_until_cut(&mut app, STUTTER);
        assert_eq!((app.loop_cuts, notes(&app)), (2, 2));
        app.loop_guard = LoopGuard::new(0, true);
        think_until_cut(&mut app, STUTTER);
        assert_eq!((app.loop_cuts, notes(&app)), (0, 2), "stopped, not asked");
        assert!(!app.busy());
        assert!(
            app.messages
                .iter()
                .any(|m| matches!(m, ChatEntry::System(s) if s.contains("the turn is stopped")))
        );
    }

    #[tokio::test]
    async fn a_reply_that_completes_starts_the_count_again() {
        let mut app = app();
        app.loop_guard = LoopGuard::new(0, true);
        think_until_cut(&mut app, STUTTER);
        assert_eq!(app.loop_cuts, 1);
        app.handle_stream_event(StreamEvent::Token("Done.".into()));
        app.handle_stream_event(StreamEvent::Done);
        assert_eq!(app.loop_cuts, 0);
    }

    #[tokio::test]
    async fn too_long_thinking_quotes_its_end() {
        let mut app = app();
        app.loop_guard = LoopGuard::new(3_000, true);
        let seq = app.request_seq;
        for i in 0..200 {
            app.handle_stream_event(StreamEvent::Reasoning(format!(
                "Point {i}: the spread is {i} bps wide.\n"
            )));
            if app.request_seq != seq {
                break;
            }
        }
        let note = app.conversation.last().unwrap().content.clone().unwrap();
        assert!(note.contains("past the limit"), "{note}");
        assert!(note.contains("bps wide.»"), "{note}");
    }

    #[tokio::test]
    async fn inline_think_is_watched_and_the_answer_is_not() {
        let mut app = app();
        app.loop_guard = LoopGuard::new(0, true);
        let seq = app.request_seq;
        app.handle_stream_event(StreamEvent::Token("<thi".into()));
        app.handle_stream_event(StreamEvent::Token("nk>".into()));
        assert!(app.inline_think, "a tag split in two");
        for _ in 0..400 {
            app.handle_stream_event(StreamEvent::Token(STUTTER.into()));
            if app.request_seq != seq {
                break;
            }
        }
        assert_ne!(app.request_seq, seq, "cut");
        assert_eq!(notes(&app), 1);

        // The same lines as an answer: left alone.
        let mut app = self::app();
        app.loop_guard = LoopGuard::new(0, true);
        let seq = app.request_seq;
        app.handle_stream_event(StreamEvent::Token("<think>short</think>".into()));
        for _ in 0..400 {
            app.handle_stream_event(StreamEvent::Token(STUTTER.into()));
        }
        assert!(!app.inline_think);
        assert_eq!(app.request_seq, seq);
    }

    #[tokio::test]
    async fn a_looping_subagent_is_asked_again_and_its_old_events_dropped() {
        let mut app = app();
        app.subagent_states = vec![crate::subagent::SubagentState::new(0, None, "find it")];
        app.subagents_pending = 1;
        app.subagent_states[0].request = 1;
        app.subagent_states[0].guard = LoopGuard::new(0, true);
        let mut n = 0;
        while app.subagent_states[0].cuts == 0 {
            app.handle_subagent_stream(0, StreamEvent::Reasoning(STUTTER.into()));
            n += 1;
            assert!(n < 2_000, "not cut");
        }
        let s = &app.subagent_states[0];
        assert!(s.request > 1 && !app.subagent_request_current(0, 1));
        assert!(app.subagent_request_current(0, s.request));
        assert!(
            s.conversation
                .last()
                .unwrap()
                .content
                .as_deref()
                .unwrap()
                .contains("going in circles")
        );
        assert!(!s.done);
        assert!(app.messages.iter().any(|m| matches!(m, ChatEntry::System(t) if t.starts_with("agent-0: Thinking went in circles"))));
    }
}

#[cfg(test)]
mod stuck_tests {
    use super::*;
    use crate::api::types::{FunctionCall, ToolCall};
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    /// One reply that only echoes, and its result.
    fn echo_round(app: &mut App, what: &str) {
        let id = format!("call_{}", app.conversation.len());
        app.conversation.push(Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: id.clone(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: serde_json::json!({ "command": format!("echo \"{what}\"") })
                        .to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        app.conversation.push(Message {
            role: "tool".into(),
            content: Some(what.into()),
            tool_calls: None,
            tool_call_id: Some(id),
            reasoning_content: None,
        });
    }

    #[tokio::test]
    async fn a_turn_of_echoes_is_told_how_to_end_and_then_ended() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        app.conversation
            .push(user("[Continuous operation \"x\" · cycle 7]".into()));
        app.turn_busy = true;

        echo_round(&mut app, "turn closed - c7");
        assert!(!app.turn_cannot_end());
        echo_round(&mut app, "turn ended - c7");
        assert!(!app.turn_cannot_end());
        let last = app.conversation.last().unwrap().content.clone().unwrap();
        assert!(
            last.starts_with("turn ended - c7\n\n[chatus: 2 replies"),
            "{last}"
        );
        assert!(last.contains("reply with text and no tool call"), "{last}");
        echo_round(&mut app, "end");
        assert!(!app.turn_cannot_end());
        assert!(app.turn_busy);

        echo_round(&mut app, "done");
        assert!(app.turn_cannot_end());
        assert!(!app.turn_busy && !app.busy());
        assert!(app.messages.iter().any(
            |m| matches!(m, ChatEntry::System(s) if s.contains("4 replies") && s.contains("the turn is ended"))
        ));
    }
}
