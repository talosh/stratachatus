//! Events from other programs in the app (`[[events]]`, see `crate::events`): a market monitor tells the chat that a
//! coin is up.
//!
//! An event is information, delivered as a message that begins `[Event · name · SEVERITY · HH:MM]`:
//! - the model is not working: it starts a turn at once, as a scheduled `interrupt` message does;
//! - the model is working: it goes into the very next request (after the tool results that are in), not into a
//!   request of its own;
//! - a single-slot server therefore never reads the context twice for it;
//! - an event at or above the source's `interrupt` severity does not wait for the end of the reply: while the model
//!   is only writing (thinking, answering, writing a tool call) that reply is stopped and the event read at once. A
//!   tool that runs is never stopped, and not more than one reply in `INTERRUPT_GAP`;
//! - the first reply to an event thinks at most `react_thinking` tokens: react fast, think more when acting;
//! - events that come together go out together: an idle chat waits until none has come for `GATHER` (at most
//!   `GATHER_MAX` after the first), so a burst costs one request;
//! - a tool that only waits (a shell command that only sleeps) is ended early by an event at or above `interrupt`,
//!   with the result "ended early: an event is waiting". Tools that do work are never stopped.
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

/// Fewest seconds between two stopped replies: a flurry of events costs one.
const INTERRUPT_GAP: Duration = Duration::from_secs(30);

/// An idle chat starts its turn when no event has come for this long...
pub const GATHER: Duration = Duration::from_millis(300);
/// ...or this long after the first one waiting.
const GATHER_MAX: Duration = Duration::from_secs(1);

/// The result of a waiting tool an event ended.
pub const WAIT_ENDED: &str = "ended early: an event is waiting";

/// A tool call that only waits: `shell` with commands that only sleep (and
/// echo, date, true). Ending it early loses nothing.
pub fn only_waits(name: &str, arguments: &str) -> bool {
    if name != "shell" {
        return false;
    }
    let Some(command) = serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|v| {
            v.get("command")
                .and_then(|c| c.as_str())
                .map(str::to_string)
        })
    else {
        return false;
    };
    let mut slept = false;
    for part in command
        .split(['\n', ';'])
        .flat_map(|p| p.split("&&"))
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let mut words = part.split_whitespace();
        match words.next() {
            Some("sleep") => {
                let ok = words.next().is_some_and(|n| {
                    let n = n.trim_end_matches(['s', 'm', 'h', 'd']);
                    !n.is_empty() && n.parse::<f64>().is_ok()
                }) && words.next().is_none();
                if !ok {
                    return false;
                }
                slept = true;
            }
            Some("echo" | "date" | "true" | "printf") => {
                if part.contains(['|', '>', '<', '`', '$']) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    slept
}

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
    /// May stop the reply in progress.
    interrupts: bool,
    /// Thinking cap for the first reply to it (0: none).
    react: u32,
}

#[derive(Default)]
pub struct EventsState {
    pub sources: Vec<SourceState>,
    pub pending: Vec<Pending>,
    /// Where the last id of each source is kept.
    pub state_path: Option<PathBuf>,
    /// The next reply is the first one to an event: its thinking cap.
    pub quick: Option<u32>,
    last_interrupt: Option<Instant>,
    /// How long an idle chat waits for more events (`GATHER`; tests: zero).
    pub gather: Option<Duration>,
    /// A wake-up for the waiting events is on its way.
    wake_armed: bool,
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
                    self.messages.push(ChatEntry::System(format!(
                        "Events '{}' ([[events]] in {}): {e}",
                        c.name,
                        crate::config::shown("config.toml")
                    )));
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
        let interrupts = s
            .src
            .interrupt_rank
            .is_some_and(|r| events::rank(&e.severity) >= r);
        let react = s.src.react_thinking;
        self.events.pending.push(Pending {
            at: Instant::now(),
            max_age,
            shown: events::headline(&name, &e),
            text: events::message(&name, &e, &note, self.config.defaults.timestamp_messages),
            interrupts,
            react,
        });
        self.events_interrupt();
        self.events_pump();
    }

    /// The model is writing a reply and nothing runs: stopping it loses only what it wrote so far.
    fn writing_only(&self) -> bool {
        self.streaming_reply
            && self.turn_busy
            && self.running_tool.is_none()
            && self.pending_tool_calls.is_empty()
            && self.pending_permission.is_none()
            && self.subagents_pending == 0
            && self.compaction.is_none()
    }

    /// An event that may not wait stops the reply in progress (see the module).
    fn events_interrupt(&mut self) {
        // a tool that only waits loses nothing: it ends, whatever the gap
        if self.events.pending.iter().any(|p| p.interrupts)
            && !self.events_held()
            && let Some(cancel) = self.wait_cancel.take()
        {
            let _ = cancel.send(());
            self.messages.push(ChatEntry::System(
                "A wait was ended early to read an event.".into(),
            ));
            return;
        }
        if !self.events.pending.iter().any(|p| p.interrupts)
            || self.events_held()
            || !self.writing_only()
            || self
                .events
                .last_interrupt
                .is_some_and(|t| t.elapsed() < INTERRUPT_GAP)
        {
            return;
        }
        self.events.last_interrupt = Some(Instant::now());
        self.stop_turn();
        self.messages
            .push(ChatEntry::System("Reply stopped to read an event.".into()));
    }

    /// Thinking tokens for the next request: the first reply to an event is capped.
    pub(crate) fn event_budget(&self) -> Option<u32> {
        match self.events.quick {
            Some(cap) if cap > 0 => Some(self.thinking_budget.map_or(cap, |b| b.min(cap))),
            _ => self.thinking_budget,
        }
    }

    fn events_react(&mut self, items: &[Pending]) {
        if items.is_empty() {
            return; // every request passes here: what was set for this reply stays
        }
        let cap = items.iter().map(|p| p.react).filter(|r| *r > 0).min();
        self.events.quick = cap;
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
            || !self.schedule_idle()
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        // more may be on the way: one request for a burst
        let gather = self.events.gather.unwrap_or(GATHER);
        let now = Instant::now();
        let newest = self.events.pending.iter().map(|p| p.at).max();
        let oldest = self.events.pending.iter().map(|p| p.at).min();
        if let (Some(newest), Some(oldest)) = (newest, oldest)
            && now.saturating_duration_since(newest) < gather
            && now.saturating_duration_since(oldest) < GATHER_MAX
        {
            self.events_wake(gather.saturating_sub(now.saturating_duration_since(newest)));
            return;
        }
        let items = std::mem::take(&mut self.events.pending);
        self.events_react(&items);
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

    /// Come back to the waiting events in `after`.
    fn events_wake(&mut self, after: Duration) {
        if self.events.wake_armed {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.events.wake_armed = true;
        let tx = self.event_tx.clone();
        rt.spawn(async move {
            tokio::time::sleep(after + Duration::from_millis(10)).await;
            let _ = tx.send(crate::event::AppEvent::EventsDue);
        });
    }

    /// The wake-up came: send what has gathered (or wait a little more).
    pub fn events_due(&mut self) {
        self.events.wake_armed = false;
        self.events_pump();
    }

    /// Before a request goes out (all tool results are in): add the waiting events as user turns.
    pub fn inject_events(&mut self) {
        self.events_fresh();
        if self.events_held() {
            return;
        }
        let items = std::mem::take(&mut self.events.pending);
        self.events_react(&items);
        for p in items {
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
            return format!(
                "No event sources. Add `[[events]]` to {}, for example:\n\
                 [[events]]\nname = \"market\"\nmcp = \"dzambala\"   # address and token of this \
                 server in {}",
                crate::config::shown("config.toml"),
                crate::config::shown("mcp.json")
            );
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
        a.events.gather = Some(Duration::ZERO);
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
    async fn events_that_come_together_go_out_in_one_request() {
        let mut a = app("INFO");
        a.events.gather = None; // the real window
        arrive(&mut a, event(1, "WARNING", "XRP up"));
        arrive(&mut a, event(2, "WARNING", "SOL up"));
        assert!(said(&a).is_empty(), "waits for more");
        assert_eq!(a.events.pending.len(), 2);
        for p in &mut a.events.pending {
            p.at -= GATHER;
        }
        a.events_due();
        let t = said(&a);
        assert_eq!(t.len(), 1, "one turn for both: {t:?}");
        assert!(t[0].contains("XRP up") && t[0].contains("SOL up"));
    }

    #[test]
    fn only_a_command_that_only_sleeps_is_a_wait() {
        let shell = |c: &str| serde_json::json!({ "command": c }).to_string();
        for c in [
            "sleep 30",
            "sleep 30 && echo \"30s elapsed\"",
            "sleep 6 && echo ready",
            "sleep 1.5; date",
        ] {
            assert!(only_waits("shell", &shell(c)), "{c}");
        }
        for c in [
            "sleep 30 && python3 scan.py",
            "echo hi",
            "sleep $N",
            "sleep 5 && echo x > f",
            "python3 -c 'import time; time.sleep(9)'",
        ] {
            assert!(!only_waits("shell", &shell(c)), "{c}");
        }
        assert!(!only_waits("read_file", &shell("sleep 3")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_urgent_event_ends_a_wait_but_not_work() {
        let mut a = app("INFO");
        a.events.sources[0].src.interrupt_rank = Some(events::rank("WARNING"));
        a.turn_busy = true;
        a.running_tool = Some(("shell".into(), Instant::now()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.wait_cancel = Some(tx);
        arrive(&mut a, event(1, "WARNING", "XRP up"));
        assert!(rx.try_recv().is_ok(), "the wait was told to end");
        assert!(a.wait_cancel.is_none());
        // a tool that works has no wait to end, and is not stopped
        arrive(&mut a, event(2, "CRITICAL", "SOL down"));
        assert!(a.turn_busy && a.running_tool.is_some());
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

#[cfg(test)]
mod react_tests {
    use super::*;
    use crate::config::settings::{AppConfig, EventSourceConfig};
    use chrono::Utc;

    fn app(extra: &str) -> App {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let c: EventSourceConfig = toml::from_str(&format!(
            "name = \"market\"\nurl = \"http://127.0.0.1:9\"\n{extra}"
        ))
        .unwrap();
        let config = AppConfig {
            events: vec![c],
            ..Default::default()
        };
        let mut a = App::new(config, McpConfig::default(), tx, None).unwrap();
        a.events_start_with(&McpConfig::default(), None);
        a.events.gather = Some(Duration::ZERO);
        a
    }

    fn event(id: i64, sev: &str) -> Event {
        Event {
            id,
            severity: sev.into(),
            title: format!("event {id}"),
            body: String::new(),
            at: Some(Utc::now()),
        }
    }

    /// The model is writing its reply.
    fn writing(a: &mut App) {
        a.conversation.push(Message {
            role: "user".into(),
            content: Some("cycle".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        a.turn_busy = true;
        a.streaming_reply = true;
    }

    fn said(a: &App) -> Vec<String> {
        a.conversation
            .iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content.clone())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_event_stops_a_reply_that_is_being_written_and_is_read_at_once() {
        let mut a = app("");
        writing(&mut a);
        let turn = a.turn;
        a.source_note("market", Note::Event(event(1, "WARNING")));
        assert!(a.turn > turn, "the reply was stopped");
        let t = said(&a);
        assert_eq!(t.len(), 2, "{t:?}");
        assert!(t[1].starts_with("[Event · market · WARNING"));
        assert!(a.busy() && a.events.pending.is_empty());
        assert!(a.messages.iter().any(
            |m| matches!(m, ChatEntry::System(s) if s.contains("Reply stopped to read an event"))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_that_runs_is_never_stopped() {
        let mut a = app("");
        writing(&mut a);
        a.running_tool = Some(("mcp_dzambala_submit_order".into(), Instant::now()));
        let turn = a.turn;
        a.source_note("market", Note::Event(event(1, "CRITICAL")));
        assert_eq!(a.turn, turn);
        assert_eq!(said(&a).len(), 1, "it waits for the next request");
        assert_eq!(a.events.pending.len(), 1);
        // nor tools waiting for their turn, or for permission
        let mut b = app("");
        writing(&mut b);
        b.pending_tool_calls.push(crate::api::types::ToolCall {
            id: "1".into(),
            call_type: "function".into(),
            function: crate::api::types::FunctionCall {
                name: "shell".into(),
                arguments: "{}".into(),
            },
        });
        b.source_note("market", Note::Event(event(1, "CRITICAL")));
        assert_eq!(b.events.pending.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_events_at_the_set_severity_stop_a_reply_and_not_more_than_one_in_a_while() {
        let mut a = app("");
        writing(&mut a);
        let turn = a.turn;
        a.source_note("market", Note::Event(event(1, "INFO")));
        assert_eq!((a.turn, a.events.pending.len()), (turn, 1), "INFO waits");
        let mut off = app("interrupt = \"off\"");
        writing(&mut off);
        off.source_note("market", Note::Event(event(1, "CRITICAL")));
        assert_eq!(off.events.pending.len(), 1, "interrupt = off");
        // a second event soon after the first stop waits
        let mut b = app("");
        writing(&mut b);
        b.source_note("market", Note::Event(event(1, "WARNING")));
        let turn = b.turn;
        b.streaming_reply = true; // writing again
        b.source_note("market", Note::Event(event(2, "WARNING")));
        assert_eq!((b.turn, b.events.pending.len()), (turn, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_reply_to_an_event_thinks_briefly() {
        let mut a = app("react_thinking = 800");
        a.thinking_budget = Some(20_000);
        assert_eq!(a.event_budget(), Some(20_000));
        a.source_note("market", Note::Event(event(1, "WARNING"))); // idle: a turn starts
        assert_eq!(a.event_budget(), Some(800));
        a.thinking_budget = Some(300);
        assert_eq!(
            a.event_budget(),
            Some(300),
            "never more than the level allows"
        );
        a.finalize_response();
        assert_eq!(a.event_budget(), Some(300), "the next reply is not capped");
        a.thinking_budget = None;
        assert_eq!(a.event_budget(), None);
        let mut off = app("react_thinking = 0");
        off.thinking_budget = Some(20_000);
        off.source_note("market", Note::Event(event(1, "WARNING")));
        assert_eq!(off.event_budget(), Some(20_000));
    }
}
