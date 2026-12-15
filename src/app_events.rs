//! Events from other programs in the app (`[[events]]`, see `crate::events`): a market monitor tells the chat that a
//! coin is up.
//!
//! An event is information, delivered as a message that begins `[Event · name · SEVERITY · HH:MM]`:
//! - the model is not working: it starts a turn at once, as a scheduled `interrupt` message does;
//! - the model is working: it goes into the very next request (after the tool results that are in), not into a
//!   request of its own;
//! - a single-slot server therefore never reads the context twice for it.
//!
//! Nothing is delivered while continuous operation is held (Ctrl+C) or the schedule is paused: the user took over.
//! What waits longer than the source's `max_age_minutes` is dropped. The id of the last event of each source is kept
//! in the state directory, so after a restart none is read twice and those that came meanwhile are not lost.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::api::types::Message;
use crate::app::{App, ChatEntry};
use crate::autonomy::Origin;
use crate::config::mcp_config::McpConfig;
use crate::events::{self, Event, Note, Source};

pub struct SourceState {
    pub src: Source,
    pub up: bool,
    pub last_id: Option<i64>,
    pub got: usize,
    /// Skipped for age or severity.
    pub skipped: usize,
    pub error: String,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// An event waiting for the model.
pub struct Pending {
    at: Instant,
    max_age: Duration,
    shown: String,
    text: String,
}

#[derive(Default)]
pub struct EventsState {
    pub sources: Vec<SourceState>,
    pub pending: Vec<Pending>,
    /// Where the last id of each source is kept.
    pub state_path: Option<PathBuf>,
}

impl Drop for SourceState {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

fn read_ids(path: &std::path::Path) -> HashMap<String, i64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

impl App {
    /// At the start: connect every `[[events]]` source that is on.
    pub fn events_start(&mut self, mcp: &McpConfig) {
        let path = dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| d.join("chatus/events-state.json"));
        self.events_start_with(mcp, path);
    }

    fn events_start_with(&mut self, mcp: &McpConfig, path: Option<PathBuf>) {
        let ids = path.as_deref().map(read_ids).unwrap_or_default();
        self.events.state_path = path;
        for c in self.config.events.clone().iter().filter(|c| c.on) {
            let src = match events::resolve(c, mcp) {
                Ok(s) => s,
                Err(e) => {
                    self.messages
                        .push(ChatEntry::System(format!("Events '{}': {e}", c.name)));
                    continue;
                }
            };
            let last_id = ids.get(&src.name).copied();
            let task = tokio::runtime::Handle::try_current()
                .ok()
                .map(|h| h.spawn(events::connect(src.clone(), last_id, self.event_tx.clone())));
            self.events.sources.push(SourceState {
                src,
                up: false,
                last_id,
                got: 0,
                skipped: 0,
                error: String::new(),
                task,
            });
        }
    }

    /// What a source connection tells.
    pub fn source_note(&mut self, name: &str, note: Note) {
        let Some(i) = self.events.sources.iter().position(|s| s.src.name == name) else {
            return;
        };
        match note {
            Note::Up { latest } => {
                let s = &mut self.events.sources[i];
                if s.last_id.is_some_and(|id| id > latest) {
                    s.last_id = None; // numbered from the start again
                }
                s.error.clear();
                if !std::mem::replace(&mut s.up, true) {
                    self.messages
                        .push(ChatEntry::System(format!("Events '{name}': connected.")));
                }
            }
            Note::Down(why) => {
                let s = &mut self.events.sources[i];
                s.up = false;
                s.error = why.clone();
                self.messages
                    .push(ChatEntry::System(format!("Events '{name}': {why}.")));
            }
            Note::Event(e) => self.event_arrived(i, e),
        }
    }

    fn event_arrived(&mut self, i: usize, e: Event) {
        let s = &mut self.events.sources[i];
        if s.last_id.is_some_and(|id| e.id <= id) {
            return; // seen
        }
        s.last_id = Some(e.id);
        self.save_event_ids();
        let s = &mut self.events.sources[i];
        let too_old = e.at.is_some_and(|t| {
            chrono::Utc::now()
                .signed_duration_since(t)
                .to_std()
                .is_ok_and(|age| age > s.src.max_age)
        });
        if events::rank(&e.severity) < s.src.min_rank || too_old {
            s.skipped += 1;
            if too_old && s.skipped == 1 {
                self.messages.push(ChatEntry::System(format!(
                    "Events '{}': older events are skipped (max_age_minutes).",
                    s.src.name
                )));
            }
            return;
        }
        s.got += 1;
        let (name, note, max_age) = (s.src.name.clone(), s.src.note.clone(), s.src.max_age);
        self.events.pending.push(Pending {
            at: Instant::now(),
            max_age,
            shown: events::headline(&name, &e),
            text: events::message(&name, &e, &note),
        });
        self.events_pump();
    }

    fn save_event_ids(&self) {
        let Some(path) = &self.events.state_path else {
            return;
        };
        let ids: HashMap<_, _> = self
            .events
            .sources
            .iter()
            .filter_map(|s| s.last_id.map(|id| (s.src.name.clone(), id)))
            .collect();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string(&ids) {
            let _ = std::fs::write(path, text);
        }
    }

    /// The user took over (Ctrl+C on continuous operation, /schedule pause): events wait.
    fn events_held(&self) -> bool {
        self.scheduler.as_ref().is_some_and(|s| s.paused)
            || (self.auto_entry().is_some() && self.auto.held)
    }

    /// Without what has waited too long.
    fn events_fresh(&mut self) {
        let now = Instant::now();
        self.events
            .pending
            .retain(|p| now.saturating_duration_since(p.at) <= p.max_age);
    }

    /// Not working: the waiting events start a turn, together.
    pub fn events_pump(&mut self) {
        self.events_fresh();
        if self.events.pending.is_empty()
            || self.events_held()
            || !self.idle()
            || !self.queued_input.is_empty()
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        let items = std::mem::take(&mut self.events.pending);
        let shown = items.iter().map(|p| p.shown.as_str()).collect::<Vec<_>>();
        let shown = Self::event_entry(&shown.join("\n"));
        let text = items
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        self.auto.next_origin = Some(Origin::Scheduled);
        self.send_user_text(text, shown);
    }

    /// Before a request goes out (all tool results are in): add the waiting events as user turns.
    pub fn inject_events(&mut self) {
        self.events_fresh();
        if self.events_held() {
            return;
        }
        for p in std::mem::take(&mut self.events.pending) {
            self.messages.push(Self::event_entry(&p.shown));
            self.conversation.push(Message {
                role: "user".into(),
                content: Some(p.text),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
    }

    /// An event in the chat: plain lines in the blue of waiting messages.
    fn event_entry(text: &str) -> ChatEntry {
        ChatEntry::Styled(
            text.lines()
                .map(|l| vec![(l.to_string(), crate::app::Tint::Queued)])
                .collect(),
        )
    }

    /// `/events`
    pub fn events_report(&self) -> String {
        if self.events.sources.is_empty() {
            return "No event sources. Add `[[events]]` to config.toml, for example:\n\
                    [[events]]\nname = \"market\"\nmcp = \"dzambala\"   # address and token of this server in mcp.json"
                .into();
        }
        let mut out = String::new();
        for s in &self.events.sources {
            let state = if s.up {
                "connected".to_string()
            } else if s.error.is_empty() {
                "connecting".to_string()
            } else {
                format!("not connected: {}", s.error)
            };
            let last = s.last_id.map_or("none yet".into(), |id| format!("#{id}"));
            out.push_str(&format!(
                "{}: {state}; last event {last}; {} delivered, {} skipped\n",
                s.src.name, s.got, s.skipped
            ));
        }
        if !self.events.pending.is_empty() {
            out.push_str(&format!(
                "{} waiting for the model{}\n",
                self.events.pending.len(),
                if self.events_held() {
                    " (held: continuous operation or the schedule is stopped)"
                } else {
                    ""
                }
            ));
        }
        out.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::{AppConfig, EventSourceConfig};
    use chrono::Utc;

    /// An app with one source, "market", that is not connected to anything.
    fn app(min: &str) -> App {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let mut config = AppConfig::default();
        let c: EventSourceConfig =
            toml::from_str(&format!("name = \"market\"\nurl = \"http://127.0.0.1:9\"\nmin_severity = \"{min}\"\nmax_age_minutes = 30"))
                .unwrap();
        config.events = vec![c];
        let mut a = App::new(config, McpConfig::default(), tx, None).unwrap();
        a.events_start_with(&McpConfig::default(), None);
        a
    }

    fn event(id: i64, sev: &str, title: &str) -> Event {
        Event {
            id,
            severity: sev.into(),
            title: title.into(),
            body: "mid 0.6264".into(),
            at: Some(Utc::now()),
        }
    }

    fn said(a: &App) -> Vec<String> {
        a.conversation
            .iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content.clone())
            .collect()
    }

    fn arrive(a: &mut App, e: Event) {
        a.source_note("market", Note::Event(e));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_event_starts_a_turn_when_the_model_is_idle() {
        let mut a = app("INFO");
        arrive(&mut a, event(1, "WARNING", "XRP/USD up 2.31% in 5 min"));
        let t = said(&a);
        assert_eq!(t.len(), 1);
        assert!(t[0].starts_with("[Event · market · WARNING · "), "{}", t[0]);
        assert!(t[0].contains("XRP/USD up 2.31% in 5 min\nmid 0.6264\n(Sent by the monitor"));
        assert!(a.busy() && a.events.pending.is_empty());
        assert_eq!(a.auto.turn_origin(), Origin::Scheduled); // not the user: the loop goes on after it
        let shown = a.messages.iter().any(|m| {
            matches!(m, ChatEntry::Styled(rows)
                if rows[0][0].0.starts_with("[Event · market")
                    && rows[0][0].1 == crate::app::Tint::Queued
                    && !rows.iter().any(|r| r[0].0.contains("Sent by")))
        });
        assert!(shown, "the chat shows it without the closing line");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn while_the_model_works_it_goes_into_the_next_request() {
        let mut a = app("INFO");
        a.turn_busy = true;
        arrive(&mut a, event(1, "WARNING", "XRP up"));
        arrive(&mut a, event(2, "INFO", "SOL up"));
        assert!(said(&a).is_empty() && a.events.pending.len() == 2);
        a.inject_events();
        let t = said(&a);
        assert_eq!(t.len(), 2, "one message each");
        assert!(t[0].contains("XRP up") && t[1].contains("SOL up") && a.events.pending.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn none_is_read_twice_and_old_or_minor_ones_are_skipped() {
        let mut a = app("WARNING");
        a.turn_busy = true;
        arrive(&mut a, event(5, "WARNING", "five"));
        arrive(&mut a, event(5, "WARNING", "five again"));
        arrive(&mut a, event(4, "WARNING", "older id"));
        arrive(&mut a, event(6, "INFO", "too minor"));
        let mut old = event(7, "CRITICAL", "stale");
        old.at = Some(Utc::now() - chrono::Duration::minutes(45));
        arrive(&mut a, old);
        arrive(&mut a, event(8, "CRITICAL", "now"));
        let titles: Vec<_> = a.events.pending.iter().map(|p| p.shown.clone()).collect();
        assert_eq!(titles.len(), 2, "{titles:?}");
        assert!(titles[0].contains("five") && titles[1].contains("now"));
        let s = &a.events.sources[0];
        assert_eq!((s.got, s.skipped, s.last_id), (2, 2, Some(8)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_loop_or_a_paused_schedule_gets_no_events_until_it_goes_on() {
        let mut a = app("INFO");
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("SCHEDULE.md");
        std::fs::write(&f, "## Q\n- when: every 1d\n\ntext\n").unwrap();
        let mut sched = crate::schedule::Scheduler::load(vec![f], None, chrono::Local::now());
        sched.paused = true;
        a.scheduler = Some(sched);
        arrive(&mut a, event(1, "WARNING", "XRP up"));
        assert!(said(&a).is_empty() && !a.busy() && a.events.pending.len() == 1);
        a.inject_events();
        assert!(said(&a).is_empty(), "not into a request either");
        assert!(a.events_report().contains("1 waiting for the model (held"));
        a.scheduler.as_mut().unwrap().paused = false;
        a.events_pump();
        assert_eq!(said(&a).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_waited_too_long_is_dropped() {
        let mut a = app("INFO");
        a.turn_busy = true;
        arrive(&mut a, event(1, "WARNING", "XRP up"));
        a.events.pending[0].at = Instant::now() - Duration::from_secs(31 * 60);
        a.turn_busy = false;
        a.events_pump();
        assert!(said(&a).is_empty() && a.events.pending.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_id_is_kept_and_a_source_that_starts_over_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app("INFO");
        a.events.state_path = Some(dir.path().join("sub/events-state.json"));
        a.turn_busy = true;
        arrive(&mut a, event(41, "WARNING", "x"));
        assert_eq!(
            read_ids(a.events.state_path.as_ref().unwrap())["market"],
            41
        );
        // the source was reset: its newest id is below ours
        a.source_note("market", Note::Up { latest: 3 });
        assert_eq!(a.events.sources[0].last_id, None);
        arrive(&mut a, event(4, "WARNING", "after the reset"));
        assert_eq!(a.events.pending.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_report_says_what_is_connected() {
        let mut a = app("INFO");
        assert!(
            a.events_report()
                .contains("market: connecting; last event none yet; 0 delivered, 0 skipped")
        );
        a.source_note(
            "market",
            Note::Down("http://127.0.0.1:9/events does not answer".into()),
        );
        assert!(
            a.events_report()
                .contains("not connected: http://127.0.0.1:9/events does not answer")
        );
        a.source_note("market", Note::Up { latest: 0 });
        assert!(a.events_report().contains("market: connected"));
        a.events.sources.clear();
        assert!(a.events_report().contains("[[events]]"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_cannot_be_resolved_is_told_and_left_out() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let config = AppConfig {
            events: vec![toml::from_str("name = \"market\"\nmcp = \"nope\"").unwrap()],
            ..Default::default()
        };
        let mut a = App::new(config, McpConfig::default(), tx, None).unwrap();
        a.events_start_with(&McpConfig::default(), None);
        assert!(a.events.sources.is_empty());
        assert!(
            a.messages
                .iter()
                .any(|m| matches!(m, ChatEntry::System(s) if s.contains("no server 'nope'")))
        );
    }
}
