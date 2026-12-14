//! Live voice in the app (branch `ikuri`): what people say becomes the conversation.
//!
//! Settled words are shown at once and put into the model's context while somebody is still talking; when everybody
//! has finished, they are sent like a typed message, so thinking, tools, memory and compaction work as always.

use std::time::{Duration, Instant};

use crate::api::types::Message;
use crate::app::{App, ChatEntry};
use crate::live::{self, Ev, Fed};

fn message(role: &str, text: &str) -> Message {
    Message {
        role: role.into(),
        content: Some(text.into()),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

impl App {
    /// At the start, before the prompt is warmed up: tell the model how speech arrives, then listen.
    pub fn live_start(&mut self) {
        if !self.config.live.on {
            return;
        }
        // The old way of listening: the model would wait in it for words that arrive by themselves.
        self.mcp_tool_defs
            .retain(|t| !t.function.name.ends_with("_listen"));
        let note = match self.config.live.note.trim() {
            "" => live::NOTE.to_string(),
            own => own.to_string(),
        };
        if !self
            .conversation
            .iter()
            .any(|m| m.role == "system" && m.content.as_deref() == Some(note.as_str()))
        {
            // before the list of skills, which stays last; in a continued chat at the end
            let head = crate::compact::head_len(&self.conversation);
            let fresh = head == self.conversation.len();
            let at = if fresh && self.config.skills.list_in_prompt {
                head.saturating_sub(1).max(1)
            } else {
                self.conversation.len()
            };
            self.conversation.insert(at, message("system", &note));
        }
        self.live_switch(true);
    }

    fn live_switch(&mut self, on: bool) {
        if let Some(t) = self.live.task.take() {
            t.abort(); // closes the connection, and with it the microphone
        }
        self.live.on = on;
        self.live.mic = false;
        self.live.open.clear();
        if on {
            let url = self.config.live.url.trim_end_matches('/').to_string();
            self.live.task = Some(tokio::spawn(live::connect(url, self.event_tx.clone())));
        }
    }

    /// `/live [on|off]`
    pub fn live_command(&mut self, arg: Option<&str>) -> String {
        match arg {
            Some("on") if self.live.on => {}
            Some("on") => self.live_switch(true),
            Some("off") => {
                self.live_switch(false);
                return "The microphone is off. /live on opens it again.".into();
            }
            None => {}
            Some(_) => return "usage: /live [on|off]".into(),
        }
        let l = &self.live;
        let mic = match (l.on, l.mic) {
            (false, _) => "off (/live on opens it)".to_string(),
            (true, false) => format!("not connected yet. {}", l.error),
            (true, true) => format!("ON, level {:.0} dB (/live off closes it)", l.level),
        };
        let fed = if l.no_feed {
            "this server cannot do it".into()
        } else if l.fed == 0 {
            "nothing yet".into()
        } else {
            let pause = if l.no_pictures && self.has_pictures() {
                "; paused: this server cannot add to a conversation with pictures"
            } else {
                ""
            };
            format!("{} pieces, the last in {:.0} ms{pause}", l.fed, l.fed_ms)
        };
        format!("Microphone: {mic}\nWords put into the model while you speak: {fed}")
    }

    pub fn live_event(&mut self, ev: Ev) {
        if !self.live.on && !matches!(ev, Ev::Fed(_)) {
            return; // sent before it was switched off
        }
        match ev {
            Ev::Mic(on) => {
                if on && !self.live.mic {
                    self.live.error.clear();
                    self.messages.push(ChatEntry::System(
                        "The microphone is ON. /live off closes it; leaving ikuri closes it too."
                            .into(),
                    ));
                    self.live_greet();
                }
                self.live.mic = on;
                if !on {
                    self.live.open.clear();
                    self.live.voice = false;
                }
            }
            Ev::Open(t) => {
                self.live.open = t;
                self.live_heard();
            }
            Ev::Phrase(t) => {
                self.live_heard();
                if self.live.text.is_empty() {
                    self.live.text = self.stamp(t);
                } else {
                    if t.starts_with('[') {
                        self.live.text.push('\n');
                    }
                    self.live.text.push_str(&t);
                }
                self.live.closed = false;
                self.live_feed();
            }
            Ev::Turn { hush, more } => self.live_turn(hush, more),
            Ev::Cut { hush } => {
                self.live.cut = Some(Instant::now());
                if hush && self.busy() {
                    self.stop_turn();
                    self.messages
                        .push(ChatEntry::System("Stopped by voice.".into()));
                }
            }
            Ev::Voice(on) => self.live.voice = on,
            Ev::Level(l) => self.live.level = l,
            Ev::Error(e) => {
                self.messages
                    .push(ChatEntry::System(format!("Live voice: {e}")));
                self.live.error = e;
            }
            Ev::Fed(f) => self.live_fed(f),
        }
    }

    fn live_heard(&mut self) {
        let now = Instant::now();
        self.live.heard = Some(now);
        self.last_activity = now;
        // scheduled cycles wait as they do while somebody types
        self.auto.human = now;
    }

    /// The first words are ikuri's own: they also teach the service what the voice sounds like in this room.
    fn live_greet(&mut self) {
        let talked = self.conversation.iter().any(|m| m.role == "user");
        if std::mem::replace(&mut self.live.greeted, true) || talked || !self.config.live.greet {
            return;
        }
        self.live.by_voice = true;
        self.send_user_text(
            "[Live voice has just started. Greet the room aloud in one or two sentences.]".into(),
            ChatEntry::System("Live voice started.".into()),
        );
    }

    /// A message is complete: everybody has finished, or (`more`) enough was said to react to while they go on.
    fn live_turn(&mut self, hush: bool, more: bool) {
        if self.live.text.is_empty() || self.live.closed {
            return;
        }
        let just_cut = self
            .live
            .cut
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        if hush && (self.busy() || just_cut) {
            // "Stop" was obeyed and needs no answer; the model hears of it with the next message
            if self.busy() {
                self.stop_turn();
                self.messages
                    .push(ChatEntry::System("Stopped by voice.".into()));
            }
            self.live.closed = true;
            return;
        }
        let mut text = std::mem::take(&mut self.live.text);
        if more {
            // at the end, so that the words already in the model's context stay as they are
            text.push('\n');
            text.push_str(live::MORE);
        }
        self.live.by_voice = true;
        if self.compaction_blocks_input() {
            self.queued_input.push(text);
        } else if self.busy() {
            // into its next request, after the tool that runs; of several waiting parts only the last says that they go on
            if let Some(m) = self.steer_input.last_mut()
                && let Some(s) = m.strip_suffix(live::MORE)
            {
                *m = format!("{s}{text}");
            } else {
                self.steer_input.push(text);
            }
        } else {
            self.scroll_top = None;
            self.live.sending = true;
            self.send_user_text(text.clone(), ChatEntry::User(text));
        }
    }

    /// Thinking tokens for the next request. Only a limit on what is written: the prompt, and with it what the server
    /// has read already, stays the same.
    pub(crate) fn live_budget(&self) -> Option<u32> {
        let cap = self.config.live.quick_thinking;
        if !self.live.quick || cap == 0 {
            return self.thinking_budget;
        }
        Some(self.thinking_budget.map_or(cap, |b| b.min(cap)))
    }

    fn has_pictures(&self) -> bool {
        self.conversation.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(crate::api::media::MARK))
        })
    }

    /// Put the words so far into the model's context, while somebody is still talking.
    fn live_feed(&mut self) {
        let l = &mut self.live;
        if l.feeding {
            l.again = true;
            return;
        }
        if l.no_feed || l.text.is_empty() {
            return;
        }
        if !self.idle()
            || self.maintenance().is_some()
            || (self.live.no_pictures && self.has_pictures())
            || tokio::runtime::Handle::try_current().is_err()
        {
            return; // they are read with the message
        }
        let mut messages = self.conversation.to_vec();
        messages.push(message("user", &self.live.text));
        let request = self.build_request(messages, None);
        let start = std::mem::take(&mut self.live.foreign);
        let server = self.api_client.server().clone();
        let tx = self.event_tx.clone();
        self.live.feeding = true;
        tokio::spawn(async move {
            let f = live::feed(server, request, start).await;
            let _ = tx.send(crate::event::AppEvent::Live(Ev::Fed(f)));
        });
    }

    fn live_fed(&mut self, f: Fed) {
        self.live.feeding = false;
        let mut again = std::mem::take(&mut self.live.again);
        match f {
            Fed::Ok { ms } => {
                self.live.fed += 1;
                self.live.fed_ms = ms;
            }
            Fed::Foreign => {
                self.live.foreign = true;
                again = true;
            }
            Fed::Busy => {}
            Fed::Refused(_) => {
                self.live.no_pictures |= self.has_pictures();
                again = false;
            }
            Fed::Missing => {
                self.live.no_feed = true;
                again = false;
            }
        }
        if again {
            self.live_feed();
        }
    }

    /// After a reply: an answer to something spoken must be heard, also when the model wrote it instead.
    pub fn live_done(&mut self) {
        if !self.live.by_voice || self.busy() {
            return;
        }
        self.live.by_voice = false;
        let from = self
            .conversation
            .iter()
            .rposition(|m| m.role == "user")
            .map_or(0, |i| i + 1);
        let turn = &self.conversation[from..];
        let spoke = turn
            .iter()
            .filter_map(|m| m.tool_calls.as_ref())
            .flatten()
            .any(|c| c.function.name.ends_with("speak"));
        let Some(text) = turn
            .last()
            .filter(|m| m.role == "assistant" && !spoke)
            .and_then(|m| m.content.as_deref())
            .map(live::plain)
            .filter(|t| t.chars().any(char::is_alphanumeric))
        else {
            return;
        };
        let url = self.config.live.url.trim_end_matches('/').to_string();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(live::speak(url, text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    const DONE: Ev = Ev::Turn {
        hush: false,
        more: false,
    };
    const STOP: Ev = Ev::Turn {
        hush: true,
        more: false,
    };
    const PART: Ev = Ev::Turn {
        hush: false,
        more: true,
    };

    fn app() -> App {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let mut a = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        a.live.on = true;
        a
    }
    fn said(a: &App) -> Vec<String> {
        let users = a.conversation.iter().filter(|m| m.role == "user");
        users.filter_map(|m| m.content.clone()).collect()
    }
    fn say(a: &mut App, t: &str) {
        a.live_event(Ev::Phrase(t.into()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn phrases_grow_into_one_message() {
        let mut a = app();
        say(&mut a, "[S1 en] I left the lantern");
        say(&mut a, " in the van.");
        say(&mut a, "[S2 uk] Добре.");
        assert!(a.live.talking() && said(&a).is_empty());
        a.live_event(DONE);
        assert_eq!(
            said(&a),
            ["[S1 en] I left the lantern in the van.\n[S2 uk] Добре."]
        );
        assert!(a.busy() && a.live.text.is_empty() && a.live.by_voice);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn words_during_an_answer_go_into_the_next_request() {
        let mut a = app();
        a.turn_busy = true;
        say(&mut a, "[S1 en] And the keys?");
        a.live_event(DONE);
        assert_eq!(a.steer_input, ["[S1 en] And the keys?"]);
        assert!(said(&a).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_stops_and_is_not_answered() {
        let mut a = app();
        a.turn_busy = true;
        a.live_event(Ev::Cut { hush: true });
        assert!(!a.busy());
        say(&mut a, "[S1 en] Stop.");
        a.live_event(STOP);
        assert!(said(&a).is_empty() && !a.busy());
        say(&mut a, "[S1 en] Where are the keys?");
        a.live_event(DONE);
        assert_eq!(said(&a), ["[S1 en] Stop.\n[S1 en] Where are the keys?"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_with_nothing_to_stop_is_a_message() {
        let mut a = app();
        say(&mut a, "[S1 en] Should we stop?");
        a.live_event(STOP);
        assert_eq!(said(&a).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_heard_when_switched_off() {
        let mut a = app();
        a.live_command(Some("off"));
        say(&mut a, "[S1 en] secret");
        a.live_event(DONE);
        assert!(said(&a).is_empty() && a.live.pending().is_none() && a.live.badge().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_part_is_answered_at_once_and_briefly() {
        let mut a = app();
        say(&mut a, "[S1 en] Is the lantern broken?");
        a.live_event(PART);
        assert_eq!(
            said(&a),
            ["[S1 en] Is the lantern broken?\n[They are still talking.]"]
        );
        assert_eq!(a.live_budget(), Some(200));
        // what follows waits together for the next request, and says once that they go on
        say(&mut a, "[S2 en] I think so.");
        a.live_event(PART);
        say(&mut a, "[S1 en] Then we need a new one.");
        a.live_event(PART);
        assert_eq!(
            a.steer_input,
            ["[S2 en] I think so.\n[S1 en] Then we need a new one.\n[They are still talking.]"]
        );
        say(&mut a, "[S2 en] Yes.");
        a.live_event(DONE);
        assert_eq!(
            a.steer_input,
            ["[S2 en] I think so.\n[S1 en] Then we need a new one.\n[S2 en] Yes."]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_message_is_thought_about_as_set() {
        let mut a = app();
        a.live.quick = true;
        say(&mut a, "[S1 en] What do you think?");
        a.live_event(DONE);
        assert!(!a.live.quick && a.live_budget() == a.thinking_budget);
        // typed words too, also after a part
        a.live.quick = true;
        a.turn_busy = false;
        a.send_user_text("And you?".into(), ChatEntry::User("And you?".into()));
        assert!(!a.live.quick);
        // the rest of the message arrives during the reaction: from then on as set
        a.live.quick = true;
        a.steer_input.push("[S1 en] That was all.".into());
        a.inject_steer();
        assert!(!a.live.quick);
    }
}
