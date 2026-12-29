//! Scheduled messages (SCHEDULE.md) in the app: when they are sent, the
//! continuous operation loop, and the /schedule command. Parsing and timing
//! live in `crate::schedule`, the loop's rules in `crate::autonomy`.

use std::time::{Duration, Instant};

use chrono::Local;

use crate::api::types::Message;
use crate::app::{App, ChatEntry, Tint};
use crate::autonomy::{self, Heartbeat, Lock, Origin, State};
use crate::schedule::{Entry, Mode, Scheduler};

/// "40s", "3m", "2h05m".
fn span(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// The wall-clock time of `at`.
fn wall(at: Instant, now: Instant) -> chrono::DateTime<Local> {
    let ahead = at.saturating_duration_since(now);
    Local::now() + chrono::Duration::from_std(ahead).unwrap_or_default()
}

impl App {
    /// The model is not working and no message of the user's waits to be
    /// sent: neither queued (Enter while busy) nor sent early (Alt+Enter, or
    /// Enter on an empty line), which a reply that ends without a next
    /// request leaves for `on_idle`. The user's go first.
    pub(crate) fn schedule_idle(&self) -> bool {
        self.idle()
            && self.queued_input.is_empty()
            && self.steer_input.is_empty()
            && !self.voice.talking()
    }

    fn scheduled_text(e: &Entry) -> String {
        format!(
            "[Scheduled message \"{}\" ({})]\n{}",
            e.name, e.when_text, e.body
        )
    }

    fn scheduled_shown(e: &Entry) -> ChatEntry {
        ChatEntry::User(format!("◷ {}{}\n{}", e.name, Self::variant_note(e), e.body))
    }

    /// " (2/3)" for an entry with several variants.
    fn variant_note(e: &Entry) -> String {
        e.variant_label()
            .map(|v| format!(" ({v})"))
            .unwrap_or_default()
    }

    /// Re-read edited files. Messages already waiting follow the edit: new
    /// text and mode, or not sent if removed or disabled.
    fn schedule_refresh(&mut self) {
        let Some(s) = self.scheduler.as_mut() else {
            return;
        };
        if !s.reload_if_changed(Local::now()) {
            return;
        }
        let waiting = std::mem::take(&mut self.schedule_inject)
            .into_iter()
            .chain(std::mem::take(&mut self.schedule_queue));
        for old in waiting {
            let now = s.entries.iter().find(|e| e.key() == old.key());
            // The variants it was given, as edited; a new pick if all are gone.
            let e = match now.filter(|e| e.enabled).cloned() {
                Some(e) if old.variants.iter().any(|v| *v < e.bodies.len()) => {
                    e.with_variants(&old.variants)
                }
                Some(e) => s.pick(&e),
                None => continue,
            };
            match e.mode {
                Mode::Interrupt => self.schedule_inject.push(e),
                Mode::Queue => self.schedule_queue.push(e),
            }
        }
        let n = s.entries.len();
        let mut note = format!(
            "Schedule reloaded: {n} entr{}.",
            if n == 1 { "y" } else { "ies" }
        );
        for e in &s.errors {
            note.push_str(&format!("\n! {e}"));
        }
        self.messages.push(ChatEntry::System(note));
        self.auto_follow_schedule();
    }

    /// Called every few seconds and after each reply: reload changed files,
    /// collect due entries, send what can be sent now, then the next
    /// continuous cycle if it is time. Writes the heartbeat.
    pub fn schedule_tick(&mut self) {
        self.seamless_retry_tick();
        self.schedule_send();
        self.events_pump(); // after a compaction, or when the loop was started again
        self.auto_tick();
        self.auto_heartbeat(false);
    }

    fn schedule_send(&mut self) {
        self.schedule_refresh();
        let now = Local::now();
        let Some(s) = self.scheduler.as_mut() else {
            return;
        };
        for e in s.take_due(now) {
            let queued = |list: &[Entry]| list.iter().any(|q| q.key() == e.key());
            // A variant is picked only for a message that goes in the queue.
            match e.mode {
                Mode::Interrupt if !queued(&self.schedule_inject) => {
                    self.schedule_inject.push(s.pick(&e))
                }
                Mode::Queue if !queued(&self.schedule_queue) => {
                    self.schedule_queue.push(s.pick(&e))
                }
                _ => {} // still waiting from last time: no duplicates
            }
        }
        if !self.schedule_idle() {
            return; // interrupts go in at the next request (request_next)
        }
        if !self.schedule_inject.is_empty() {
            let mut entries = std::mem::take(&mut self.schedule_inject);
            let first = entries.remove(0);
            self.schedule_inject = entries; // the rest join the same request
            self.auto.next_origin = Some(Origin::Scheduled);
            self.send_user_text(Self::scheduled_text(&first), Self::scheduled_shown(&first));
            return;
        }
        if self.input_buffer.trim().is_empty() && !self.schedule_queue.is_empty() {
            let e = self.schedule_queue.remove(0);
            self.auto.next_origin = Some(Origin::Scheduled);
            self.send_user_text(Self::scheduled_text(&e), Self::scheduled_shown(&e));
        }
    }

    // --- continuous operation ---------------------------------------------

    /// The continuous entry, when this chatus runs the loop.
    pub fn auto_entry(&self) -> Option<&Entry> {
        if !self.auto.mine() {
            return None;
        }
        self.scheduler.as_ref()?.continuous()
    }

    /// Take or let go of the loop as SCHEDULE.md now says.
    pub fn auto_follow_schedule(&mut self) {
        let entry = self
            .scheduler
            .as_ref()
            .and_then(|s| s.continuous())
            .cloned();
        match (entry, self.auto.lock) {
            (None, Lock::Mine) => {
                self.auto_shutdown();
                self.auto.release();
                self.messages
                    .push(ChatEntry::System("Continuous operation is off.".into()));
            }
            (None, _) => self.auto.lock = Lock::None,
            (Some(_), Lock::Mine) => {}
            (Some(e), _) => {
                self.auto_take(&e, true);
            }
        }
    }

    /// Take the loop unless another running chatus has it. `announce`: say
    /// when the first cycle comes.
    fn auto_take(&mut self, e: &Entry, announce: bool) -> bool {
        let now = Local::now();
        let prev = self.auto.path.as_deref().and_then(autonomy::read);
        if let Some(p) = prev.as_ref().filter(|p| p.held_elsewhere(now)) {
            self.auto.lock = Lock::Other(p.pid);
            self.messages.push(ChatEntry::System(format!(
                "Continuous operation '{}' runs in another chatus (pid {}); this one only \
                 answers you.",
                e.name, p.pid
            )));
            return false;
        }
        self.auto.take(prev.as_ref(), Instant::now(), now);
        if !announce {
            return true;
        }
        let note = if self.auto.held {
            format!(
                "Continuous operation '{}' is held, as it was before: /schedule start goes on.",
                e.name
            )
        } else {
            format!(
                "Continuous operation '{}': the first cycle starts in a minute, then {} after \
                 each reply (/schedule stop holds it, as does Ctrl+C while the model works).",
                e.name,
                span(e.pause)
            )
        };
        self.messages.push(ChatEntry::System(note));
        self.auto_heartbeat(false);
        true
    }

    /// The turn was stopped (Ctrl+C, /stop) or /schedule stop: the user takes over until /schedule start.
    pub fn auto_hold(&mut self, by: &str) {
        if self.auto_entry().is_none() || self.auto.held {
            return;
        }
        self.auto.held = true;
        self.messages.push(ChatEntry::System(format!(
            "Continuous operation held ({by}): /schedule start goes on."
        )));
        self.auto_heartbeat(false);
    }

    /// After every event: a turn that ended plans the next cycle.
    pub fn auto_observe(&mut self) {
        let Some(pause) = self.auto_entry().map(|e| e.pause) else {
            return;
        };
        let busy = !self.idle();
        let ended = self.auto.observe(busy, Instant::now(), pause);
        if ended {
            self.auto_wake();
        }
        self.auto_heartbeat(!ended);
    }

    /// Tick when the next cycle is due: the periodic tick alone would add up
    /// to 10 seconds. Not quite at once, so the main loop first sees the chat
    /// idle (memory extraction starts there). If something holds the cycle
    /// back then, the periodic tick picks it up.
    fn auto_wake(&self) {
        let now = Instant::now();
        let Some((at, _)) = self
            .auto_entry()
            .and_then(|e| self.auto.next(now, e.max_per_hour))
        else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let delay = at
            .saturating_duration_since(now)
            .max(Duration::from_millis(200));
        let tx = self.event_tx.clone();
        rt.spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(crate::event::AppEvent::IdleTick);
        });
    }

    /// Start the next cycle when everything allows it (see `crate::autonomy`).
    fn auto_tick(&mut self) {
        let Some(e) = self.auto_entry().cloned() else {
            return;
        };
        let now = Instant::now();
        // A wait from before (an older SCHEDULE.md, a restart) stays within
        // what the entry allows now.
        self.auto.limit_wait(e.wait, now);
        let paused = self.scheduler.as_ref().is_some_and(|s| s.paused);
        if paused
            || !self.schedule_idle()
            || !self.input_buffer.trim().is_empty()
            || !self.schedule_queue.is_empty()
            || !self.schedule_inject.is_empty()
            || now.saturating_duration_since(self.auto.human) < autonomy::HUMAN_QUIET
            || !self.auto.ready(now, e.max_per_hour)
        {
            return;
        }
        // Compression in progress gets a few minutes to finish first.
        if self.maintenance().is_some()
            && let Some((at, _)) = self.auto.next(now, e.max_per_hour)
            && now < at + autonomy::MAINTENANCE_GRACE
        {
            return;
        }
        let e = match self.scheduler.as_mut() {
            Some(s) => s.pick(&e),
            None => e,
        };
        self.send_continuation(&e, now);
    }

    fn send_continuation(&mut self, e: &Entry, now: Instant) {
        // Checkpoint: the chat as it is before the cycle.
        self.save_chat();
        self.auto.checkpoint = Some(Local::now());
        self.auto.started_cycle(now);
        let n = self.auto.cycle;
        let mut notes = Vec::new();
        if let Some(r) = self.auto.restart_note.take() {
            notes.push(r);
        }
        if let Some(r) = self.auto.ended_note.take() {
            notes.push(r);
        }
        if let Some(err) = &self.auto.last_error {
            notes.push(format!("The last cycle failed: {err}"));
        }
        let bg = self.bg_tasks.running_labels();
        if !bg.is_empty() {
            notes.push(format!(
                "Background tasks still running (do not start them again): {}.",
                bg.join(", ")
            ));
        }
        let mut shown = format!("↻ {}{} · cycle {n}", e.name, Self::variant_note(e));
        for note in &notes {
            shown.push_str(&format!("\n{note}"));
        }
        notes.push(match e.wait {
            Some(w) => format!(
                "If nothing useful can be done now, call {} with the minutes to wait (at most \
                 {}) and why, then end your turn. Work handed to bg_run or subagents is not a \
                 reason to wait: you get a turn when it finishes.",
                autonomy::NEXT_CYCLE,
                w.as_secs() / 60
            ),
            None => format!(
                "End your turn when this cycle's work is done: the next cycle follows {} later. \
                 Work handed to bg_run or subagents reports back with a turn of its own.",
                span(e.pause)
            ),
        });
        if let Some(closing) = notes.last_mut() {
            closing.push_str(
                " A reply with no tool call ends your turn; every tool call, echo included, \
                 continues it. The time and the cycle number are in this message's header: use them as \
                 they are. Do not work them out from your earlier replies.",
            );
        }
        let text = format!(
            "[Continuous operation \"{}\" · cycle {n} · {}]\n{}\n\n{}",
            e.name,
            crate::system_prompt::now_to_the_second(),
            e.body,
            notes.join("\n")
        );
        // The cycle's message under its header; the closing instruction is
        // the same every cycle, so only the prompt view (/prompt) shows it.
        shown.push_str(&format!("\n{}", e.body));
        let closing = notes.last().cloned().unwrap_or_default();
        self.send_user_text(text, ChatEntry::System(shown));
        self.messages.push(ChatEntry::Hidden(format!(
            "also sent with this message:\n{closing}"
        )));
    }

    /// next_cycle(minutes, reason).
    pub fn handle_next_cycle(&mut self, arguments: &str) -> (String, bool) {
        let Some(e) = self.auto_entry() else {
            return (
                "Continuous operation is off: there is no next cycle to wait for.".into(),
                false,
            );
        };
        let Some(most) = e.wait else {
            return (
                format!(
                    "next_cycle is off: this loop runs without waits ({} sets no 'wait:' for \
                     '{}'). End your turn; the next cycle follows {} later.",
                    e.source.display(),
                    e.name,
                    span(e.pause)
                ),
                false,
            );
        };
        let most = most.as_secs() / 60;
        let v: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
        let minutes = v.get("minutes").and_then(|m| {
            m.as_u64()
                .or_else(|| m.as_f64().filter(|f| *f > 0.0).map(|f| f.ceil() as u64))
                .or_else(|| m.as_str()?.trim().parse().ok())
        });
        let Some(minutes) = minutes else {
            return ("next_cycle: give minutes (1 to 720).".into(), false);
        };
        let reason = v.get("reason").and_then(|r| r.as_str()).unwrap_or("");
        self.auto
            .ask_wait(minutes.min(most), reason, Instant::now(), Local::now());
        let at = self
            .auto
            .wait
            .as_ref()
            .map(|w| w.at.format("%H:%M").to_string());
        (
            format!(
                "The next cycle starts at {} unless a scheduled message, the user or a \
                 finished background task comes first. End your turn now.",
                at.unwrap_or_default()
            ),
            true,
        )
    }

    /// What this chatus is doing, for the heartbeat and the header.
    pub fn auto_state(&self, now: Instant) -> (State, String) {
        let max = self.auto_entry().map_or(0, |e| e.max_per_hour);
        if !self.idle() {
            let still = now.saturating_duration_since(self.auto.progress);
            if self.pending_permission.is_some() {
                return (State::Waiting, "for a permission answer".into());
            }
            if still >= autonomy::STALL {
                return (State::Stalled, format!("no progress for {}", span(still)));
            }
            if self.subagents_pending > 0 {
                return (
                    State::Delegated,
                    format!("{} subagents", self.subagents_pending),
                );
            }
            if let Some((name, t)) = &self.running_tool {
                return (State::Tool, format!("{name} {}", span(t.elapsed())));
            }
            if self.compaction_blocks_input() {
                return (State::Compressing, self.maintenance().unwrap_or_default());
            }
            return (State::Thinking, String::new());
        }
        if self.compaction.is_some()
            && let Some(m) = self.maintenance()
        {
            return (State::Compressing, m);
        }
        if self.scheduler.as_ref().is_some_and(|s| s.paused) {
            return (State::Paused, "/schedule resume".into());
        }
        if self.auto.held {
            return (State::Held, "/schedule start".into());
        }
        let next = self.auto.next(now, max);
        let at = |t: Instant| wall(t, now).format("%H:%M:%S").to_string();
        let mut next_text = match &next {
            Some((t, why)) if *t > now => format!("next cycle {} ({why})", at(*t)),
            Some(_) if !self.input_buffer.trim().is_empty() => {
                "next cycle when the input line is empty".into()
            }
            Some(_) => "next cycle due".into(),
            None => String::new(),
        };
        if self.warming {
            // A prefill of the prompt, not compression.
            next_text = format!("warming the cache · {next_text}");
        }
        if self.auto.errors() > 0
            && let Some(e) = &self.auto.last_error
        {
            return (State::Error, format!("{e} · {next_text}"));
        }
        let bg = self.bg_tasks.active_count();
        if bg > 0 {
            return (
                State::Delegated,
                format!("{bg} background tasks · {next_text}"),
            );
        }
        if next.is_some() {
            (State::Waiting, next_text)
        } else {
            (State::Idle, String::new())
        }
    }

    /// The header's loop status: text and colour. None without a loop.
    pub fn auto_header(&self) -> Option<(String, Tint)> {
        match self.auto.lock {
            Lock::None => None,
            Lock::Other(pid) => Some((format!("↻ loop in pid {pid}"), Tint::Muted)),
            Lock::Mine => {
                let (state, detail) = self.auto_state(Instant::now());
                let tint = match state {
                    State::Error | State::Stalled => Tint::Denied,
                    State::Held | State::Paused => Tint::Accent,
                    _ => Tint::Muted,
                };
                let mut text = format!("↻ cycle {}", self.auto.cycle);
                // Working states are on the header's live line (and a warm-up
                // too): only what needs attention or what comes next is said.
                if !matches!(
                    state,
                    State::Thinking | State::Tool | State::Delegated | State::Compressing
                ) {
                    text.push_str(&format!(" · {}", state.label()));
                    let detail = detail
                        .strip_prefix("warming the cache · ")
                        .unwrap_or(&detail);
                    if !detail.is_empty() {
                        text.push_str(&format!(" · {detail}"));
                    }
                }
                Some((text, tint))
            }
        }
    }

    /// Write the heartbeat file; with `on_change`, only when the state is
    /// not the one written last.
    pub fn auto_heartbeat(&mut self, on_change: bool) {
        if !self.auto.mine() {
            return;
        }
        let now = Instant::now();
        let (state, detail) = self.auto_state(now);
        if on_change && self.auto.written.is_some_and(|(s, _)| s == state) {
            return;
        }
        self.write_heartbeat(state, detail, now);
    }

    fn write_heartbeat(&mut self, state: State, detail: String, now: Instant) {
        let Some(path) = self.auto.path.clone() else {
            return;
        };
        let max = self.auto_entry().map_or(0, |e| e.max_per_hour);
        let hb = Heartbeat {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            project: self.project_dir.clone(),
            updated_at: Some(autonomy::time_text(Local::now())),
            state,
            detail,
            held: self.auto.held,
            paused: self.scheduler.as_ref().is_some_and(|s| s.paused),
            cycle: self.auto.cycle,
            next_cycle_at: self
                .auto
                .next(now, max)
                .map(|(t, _)| autonomy::time_text(wall(t, now))),
            wait_until: self.auto.wait.as_ref().map(|w| autonomy::time_text(w.at)),
            wait_reason: self.auto.wait.as_ref().map(|w| w.reason.clone()),
            cycles_last_hour: self.auto.cycles_last_hour(now),
            last_error: self.auto.last_error.clone(),
            checkpoint_at: self.auto.checkpoint.map(autonomy::time_text),
        };
        if let Err(e) = autonomy::write(&path, &hb)
            && self.auto.written.is_none()
        {
            self.messages.push(ChatEntry::System(format!(
                "The heartbeat file {} could not be written: {e}",
                path.display()
            )));
        }
        self.auto.written = Some((state, now));
    }

    /// On the way out: the heartbeat says this chatus has stopped.
    pub fn auto_shutdown(&mut self) {
        if self.auto.mine() {
            self.write_heartbeat(State::Stopped, String::new(), Instant::now());
        }
    }

    /// Before a request goes out: add due `interrupt` messages as user
    /// turns. Called only when all tool results are in, so the conversation
    /// stays valid (tool calls are always followed by their results).
    pub fn inject_scheduled(&mut self) {
        self.schedule_refresh();
        for e in std::mem::take(&mut self.schedule_inject) {
            self.messages.push(Self::scheduled_shown(&e));
            self.conversation.push(Message {
                role: "user".into(),
                content: Some(self.stamp(Self::scheduled_text(&e))),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
    }

    pub fn handle_schedule_command(&mut self, arg: Option<&str>) -> String {
        let arg = arg.map(str::trim).unwrap_or("");
        let (sub, rest) = arg.split_once(' ').unwrap_or((arg, ""));
        let rest = rest.trim();
        self.schedule_refresh();
        let Some(s) = self.scheduler.as_mut() else {
            return "Scheduling is not set up.".into();
        };
        match sub {
            "" | "list" | "reload" => {} // refreshed above
            "pause" => {
                s.paused = true;
                return "Schedule paused: no scheduled messages and no continuous operation until \
                        /schedule resume."
                    .into();
            }
            "resume" => {
                s.paused = false;
                if self.auto_entry().is_some() && self.auto.held {
                    return "Schedule resumed. Continuous operation is still held: /schedule \
                            start goes on."
                        .into();
                }
                return "Schedule resumed.".into();
            }
            "stop" => {
                if self.auto_entry().is_none() {
                    return match self.auto.lock {
                        Lock::Other(pid) => format!(
                            "Continuous operation runs in another chatus (pid {pid}): stop it there."
                        ),
                        _ => format!("Nothing to stop. {}", self.no_loop()),
                    };
                }
                if self.auto.held {
                    return "Continuous operation is already held: /schedule start goes on.".into();
                }
                self.auto_hold("/schedule stop");
                return String::new();
            }
            "start" => return self.auto_start(),
            "run" => {
                if rest.is_empty() {
                    return crate::app_commands::usage("/schedule");
                }
                let Some(e) = s.find(rest).cloned() else {
                    let names: Vec<&str> = s.entries.iter().map(|e| e.name.as_str()).collect();
                    return format!(
                        "/schedule run: no entry named '{rest}'. {}\nFiles: {}{}",
                        if names.is_empty() {
                            "There are none.".to_string()
                        } else {
                            format!("There are: {}.", names.join(", "))
                        },
                        s.files_display(),
                        Self::schedule_errors(s)
                    );
                };
                if e.continuous() {
                    return self.auto_start();
                }
                s.mark_run(&e, Local::now());
                let e = s.pick(&e);
                match e.mode {
                    Mode::Interrupt => self.schedule_inject.push(e),
                    Mode::Queue => self.schedule_queue.push(e),
                }
                self.schedule_tick();
                return format!("Scheduled message '{rest}' sent or queued.");
            }
            other => {
                return crate::app_commands::unknown_sub("/schedule", other);
            }
        }
        let s = self.scheduler.as_ref().expect("checked above");
        self.schedule_report(s)
    }

    /// The mistakes in the schedule files, each on a line.
    fn schedule_errors(s: &Scheduler) -> String {
        s.errors.iter().map(|e| format!("\n! {e}")).collect()
    }

    /// Why there is no continuous operation, and what to change where.
    fn no_loop(&self) -> String {
        let Some(s) = &self.scheduler else {
            return "Scheduling is not set up.".into();
        };
        if let Some(e) = s.entries.iter().find(|e| e.continuous() && !e.enabled) {
            return format!(
                "The continuous entry '{}' is switched off: set '- enabled: true' below its \
                 heading in {}.{}",
                e.name,
                e.source.display(),
                Self::schedule_errors(s)
            );
        }
        format!(
            "There is no entry with 'when: continuous'. Add one to a schedule file: a line \
             '## NAME', below it '- when: continuous', then the message.\nFiles: {}{}",
            s.files_display(),
            Self::schedule_errors(s)
        )
    }

    /// /schedule start: take the loop if free, and go on now.
    fn auto_start(&mut self) -> String {
        let Some(e) = self
            .scheduler
            .as_ref()
            .and_then(|s| s.continuous())
            .cloned()
        else {
            return self.no_loop();
        };
        if !self.auto.mine() && !self.auto_take(&e, false) {
            return String::new(); // auto_take said who has it
        }
        let now = Instant::now();
        self.auto.held = false;
        self.auto.wait = None;
        if self.auto.due.is_some() || self.idle() {
            self.auto.due = Some((now, autonomy::Why::Pause));
        }
        // An explicit start: no minute of quiet keys first.
        self.auto.human = now.checked_sub(autonomy::HUMAN_QUIET).unwrap_or(now);
        if let Some(s) = self.scheduler.as_mut() {
            s.paused = false;
        }
        self.auto_heartbeat(false);
        format!("Continuous operation '{}' goes on.", e.name)
    }

    fn schedule_report(&self, s: &Scheduler) -> String {
        let now = Local::now();
        let fmt_rel = |t: chrono::DateTime<Local>| {
            let secs = (t - now).num_seconds();
            let rel = match secs {
                s if s <= 0 => "due".to_string(),
                s if s < 3600 => format!("in {}m", (s + 59) / 60),
                s if s < 86_400 => format!("in {}h{:02}m", s / 3600, s % 3600 / 60),
                s => format!("in {}d", s / 86_400),
            };
            format!("{} ({rel})", t.format("%a %d %b %H:%M"))
        };
        let mut out = format!(
            "Scheduled messages{}:\n",
            if s.paused { " (PAUSED)" } else { "" }
        );
        if s.entries.is_empty() {
            out.push_str("  none\n");
        }
        for e in &s.entries {
            if e.continuous() {
                out.push_str(&self.continuous_report(e));
                continue;
            }
            let next = match (e.enabled, s.next_run(e)) {
                (false, _) => "disabled".to_string(),
                (true, Some(t)) => fmt_rel(t),
                (true, None) => "no further runs".to_string(),
            };
            let last = s
                .last_run(e)
                .map(|t| t.format("%d %b %H:%M").to_string())
                .unwrap_or_else(|| "never".into());
            let mode = match e.mode {
                Mode::Queue => "queue",
                Mode::Interrupt => "interrupt",
            };
            out.push_str(&format!(
                "  {} — {} · {mode}{} · next {next} · last {last}\n",
                e.name,
                e.when_text,
                Self::variants_report(e)
            ));
        }
        if !self.schedule_queue.is_empty() || !self.schedule_inject.is_empty() {
            out.push_str(&format!(
                "  waiting to be sent: {}\n",
                self.schedule_queue
                    .iter()
                    .chain(self.schedule_inject.iter())
                    .map(|e| e.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for err in &s.errors {
            out.push_str(&format!("  ! {err}\n"));
        }
        out.push_str(&format!(
            "\nFiles (edits are picked up automatically): {}\n\
             {}",
            s.files_display(),
            crate::app_commands::usage("/schedule")
        ));
        out
    }

    /// " · 9 variants, random, 1 to 3 at a time" for /schedule.
    fn variants_report(e: &Entry) -> String {
        let how = match e.pick {
            crate::schedule::Pick::One => return String::new(),
            crate::schedule::Pick::Cycle => "in turn",
            crate::schedule::Pick::Random => "random",
        };
        let n = e.bodies.len();
        let depth = match e.depth.min(n) {
            0 | 1 => String::new(),
            d => format!(", 1 to {d} at a time"),
        };
        format!(" · {n} variants, {how}{depth}")
    }

    fn continuous_report(&self, e: &Entry) -> String {
        let limit = match e.max_per_hour {
            0 => "no hourly limit".to_string(),
            n => format!("max {n}/h"),
        };
        let wait = match e.wait {
            Some(w) => format!("wait up to {}", span(w)),
            None => "no next_cycle".to_string(),
        };
        let mut out = format!(
            "  {} — continuous · pause {} · {limit} · {wait}{}",
            e.name,
            span(e.pause),
            Self::variants_report(e)
        );
        let now = Instant::now();
        match self.auto.lock {
            _ if !e.enabled => out.push_str(" · disabled\n"),
            Lock::Other(pid) => out.push_str(&format!(" · runs in chatus pid {pid}\n")),
            Lock::None => out.push('\n'),
            Lock::Mine => {
                let (state, detail) = self.auto_state(now);
                out.push_str(&format!(
                    " · cycle {} ({} in the last hour) · {}",
                    self.auto.cycle,
                    self.auto.cycles_last_hour(now),
                    state.label()
                ));
                if !detail.is_empty() {
                    out.push_str(&format!(": {detail}"));
                }
                out.push('\n');
                if let Some(p) = &self.auto.path {
                    out.push_str(&format!("    heartbeat: {}\n", p.display()));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_schedule::autonomy;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    fn app_with_file(text: &str) -> (App, tempfile::TempDir) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("SCHEDULE.md");
        std::fs::write(&f, text).unwrap();
        app.scheduler = Some(Scheduler::load(vec![f], None, Local::now()));
        (app, dir)
    }

    fn entry(app: &App, name: &str) -> Entry {
        app.scheduler.as_ref().unwrap().find(name).unwrap().clone()
    }

    fn user_turns(app: &App) -> Vec<String> {
        app.conversation
            .iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content.clone())
            .collect()
    }

    const FILE: &str = "## Q\n- when: every 1d\n\nqueued text\n\n## I\n- when: every 1d\n- mode: interrupt\n\nurgent text\n";

    #[tokio::test]
    async fn queue_waits_for_idle_and_empty_input() {
        let (mut app, _d) = app_with_file(FILE);
        let q = entry(&app, "Q");
        app.schedule_queue.push(q);
        app.input_buffer = "half-typed".into();
        app.schedule_tick();
        assert!(user_turns(&app).is_empty(), "user is typing");
        app.input_buffer.clear();
        app.waiting_for_response = true;
        app.schedule_tick();
        assert!(user_turns(&app).is_empty(), "model busy");
        app.waiting_for_response = false;
        app.schedule_tick();
        let turns = user_turns(&app);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].starts_with("[Scheduled message \"Q\" (every 1d)]\nqueued text"));
        assert_eq!(app.input_buffer, "", "input line untouched");
    }

    #[tokio::test]
    async fn waiting_user_messages_go_before_queued_scheduled_ones() {
        for steer in [false, true] {
            let (mut app, _d) = app_with_file(FILE);
            app.schedule_queue.push(entry(&app, "Q"));
            if steer {
                app.steer_input.push("mine".into()); // Alt+Enter
            } else {
                app.queued_input.push("mine".into()); // Enter while busy
            }
            // A reply that ended without a next request: the tick comes first.
            app.schedule_tick();
            app.on_idle();
            assert_eq!(user_turns(&app), ["mine"], "steer: {steer}");
            assert_eq!(app.schedule_queue.len(), 1, "still waiting");
        }
    }

    #[tokio::test]
    async fn interrupt_goes_into_the_next_request_while_busy() {
        let (mut app, _d) = app_with_file(FILE);
        app.waiting_for_response = true;
        app.schedule_inject.push(entry(&app, "I"));
        app.schedule_tick();
        assert!(user_turns(&app).is_empty());
        // The tool loop's next request picks it up.
        app.inject_scheduled();
        assert!(user_turns(&app)[0].contains("urgent text"));
        assert!(app.schedule_inject.is_empty());
    }

    #[tokio::test]
    async fn run_command_and_report() {
        let (mut app, _d) = app_with_file(FILE);
        let out = app.handle_schedule_command(None);
        assert!(out.contains("Q — every 1d · queue · next"), "{out}");
        assert!(out.contains("I — every 1d · interrupt"));
        let out = app.handle_schedule_command(Some("run q"));
        assert!(out.contains("sent or queued"));
        assert_eq!(user_turns(&app).len(), 1);
        assert!(
            app.handle_schedule_command(Some("run nope"))
                .contains("no entry")
        );
        assert!(
            app.handle_schedule_command(Some("pause"))
                .contains("paused")
        );
        assert!(app.handle_schedule_command(None).contains("(PAUSED)"));
    }

    #[tokio::test]
    async fn no_duplicates_while_waiting() {
        let (mut app, _d) = app_with_file(FILE);
        app.waiting_for_response = true;
        let q = entry(&app, "Q");
        app.schedule_queue.push(q.clone());
        // A due run of the same entry while it still waits is dropped.
        app.scheduler.as_mut().unwrap().paused = false;
        let s = app.scheduler.as_mut().unwrap();
        s.mark_run(&q, Local::now() - chrono::Duration::days(2));
        app.schedule_tick();
        assert_eq!(app.schedule_queue.len(), 1);
    }

    const LOOP: &str =
        "## Loop\n- when: continuous\n- pause: 30s\n- max: 2 per hour\n- wait: 1h\n\nKeep going.\n";

    /// An app running the loop, its next cycle due now.
    fn looping() -> (App, tempfile::TempDir) {
        let (mut app, d) = app_with_file(LOOP);
        app.auto_follow_schedule();
        assert!(app.auto.mine());
        let past = Instant::now() - Duration::from_secs(120);
        app.auto.human = past;
        app.auto.due = Some((past, autonomy::Why::Startup));
        (app, d)
    }

    /// The model answers without a tool call.
    fn reply(app: &mut App) {
        app.on_idle();
        app.handle_stream_event(crate::api::client::StreamEvent::Token("ok".into()));
        app.handle_stream_event(crate::api::client::StreamEvent::Done);
        app.on_idle();
    }

    #[tokio::test]
    async fn the_loop_sends_its_message_again_after_each_reply() {
        let (mut app, _d) = looping();
        assert!(app.messages.iter().any(|m| matches!(m, ChatEntry::System(t)
                if t.contains("Continuous operation 'Loop': the first cycle starts in a minute"))),);
        let names: Vec<String> = app
            .all_tool_definitions()
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(names.contains(&"next_cycle".to_string()));
        app.schedule_tick();
        let turns = user_turns(&app);
        assert_eq!(turns.len(), 1);
        // The header carries the time to the second, so the model need not
        // count minutes from its own replies.
        let head = turns[0]
            .lines()
            .find(|l| l.starts_with("[Continuous operation"))
            .unwrap();
        assert!(
            head.starts_with("[Continuous operation \"Loop\" · cycle 1 · "),
            "{head}"
        );
        let clock = head.rsplit(" · ").next().unwrap();
        assert!(
            clock.ends_with(" UTC]") && clock.matches(':').count() == 2,
            "{head}"
        );
        assert!(turns[0].contains("]\nKeep going."));
        assert!(turns[0].contains("Do not work them out from your earlier replies."));
        assert!(turns[0].contains("call next_cycle with the minutes to wait (at most 60)"));
        // The chat shows the cycle's message; the prompt view the closing note.
        let n = app.messages.len();
        assert!(
            matches!(&app.messages[n - 2], ChatEntry::System(t) if t == "↻ Loop · cycle 1\nKeep going."),
            "{:?}",
            &app.messages[n - 2..]
        );
        assert!(
            matches!(&app.messages[n - 1], ChatEntry::Hidden(t) if t.contains("call next_cycle"))
        );
        assert_eq!(app.auto_state(Instant::now()).0, State::Thinking);
        reply(&mut app);
        let (state, detail) = app.auto_state(Instant::now());
        assert_eq!(state, State::Waiting);
        assert!(
            detail.starts_with("next cycle ") && detail.ends_with("(pause)"),
            "{detail}"
        );
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 1, "not before the pause");
        app.auto.due = Some((Instant::now(), autonomy::Why::Pause));
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 2);
        reply(&mut app);
        // max: 2 per hour.
        app.auto.due = Some((Instant::now(), autonomy::Why::Pause));
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 2);
        assert!(app.auto_state(Instant::now()).1.contains("(hourly limit)"));
        assert!(app.handle_schedule_command(None).contains(
            "Loop — continuous · pause 30s · max 2/h · wait up to 1h00m · cycle 2 (2 in the last hour) · waiting: next cycle"
        ));
    }

    #[tokio::test]
    async fn the_user_and_other_messages_go_first() {
        let (mut app, _d) = looping();
        app.input_buffer = "typing".into();
        app.schedule_tick();
        assert!(user_turns(&app).is_empty(), "the user is typing");
        app.input_buffer.clear();
        app.auto.human = Instant::now();
        app.schedule_tick();
        assert!(
            user_turns(&app).is_empty(),
            "a key was pressed a moment ago"
        );
        app.auto.human -= Duration::from_secs(120);
        app.schedule_queue.push(entry(&app, "Loop"));
        app.schedule_queue[0].when = crate::schedule::When::Every(Duration::from_secs(60));
        app.schedule_tick();
        let turns = user_turns(&app);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].starts_with("[Scheduled message"), "{}", turns[0]);
        // That turn counts: the next cycle follows the pause after it.
        reply(&mut app);
        assert!(app.auto.next(Instant::now(), 0).unwrap().0 > Instant::now());
    }

    #[tokio::test]
    async fn the_loop_item_leaves_working_states_to_the_live_line() {
        let (mut app, _d) = looping();
        app.schedule_tick();
        assert!(!app.idle(), "a cycle is running");
        let (text, _) = app.auto_header().unwrap();
        assert!(
            text.starts_with("↻ cycle ") && !text.contains("thinking"),
            "{text}"
        );
        assert!(!text.contains('·'), "{text}");
        app.abort_streaming();
        let (text, _) = app.auto_header().unwrap();
        assert!(text.contains("· held · /schedule start"), "{text}");
    }

    #[tokio::test]
    async fn next_cycle_waits_and_ctrl_c_holds_the_loop() {
        let (mut app, _d) = looping();
        let (out, ok) = app.handle_next_cycle(r#"{"minutes": "45", "reason": "market closed"}"#);
        assert!(ok && out.contains("End your turn now"), "{out}");
        assert_eq!(app.auto.wait.as_ref().unwrap().reason, "market closed");
        // Held to the entry's wait: 1h.
        app.handle_next_cycle(r#"{"minutes": 600}"#);
        let w = app.auto.wait.as_ref().unwrap().until - Instant::now();
        assert!(w <= Duration::from_secs(3600) && w > Duration::from_secs(3590));
        let (_, ok) = app.handle_next_cycle("{}");
        assert!(!ok);
        app.auto.wait = None;
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 1);
        app.abort_streaming();
        assert!(app.auto.held);
        assert!(matches!(app.messages.last(), Some(ChatEntry::System(t))
            if t == "Continuous operation held (the turn was stopped): /schedule start goes on."));
        app.on_idle();
        app.auto.due = Some((
            Instant::now() - Duration::from_secs(1),
            autonomy::Why::Pause,
        ));
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 1, "held");
        assert_eq!(app.auto_state(Instant::now()).0, State::Held);
        assert_eq!(app.auto_header().unwrap().1, Tint::Accent);
        let out = app.handle_schedule_command(Some("start"));
        assert_eq!(out, "Continuous operation 'Loop' goes on.");
        app.schedule_tick();
        assert_eq!(user_turns(&app).len(), 2);
        app.on_idle();
        app.handle_schedule_command(Some("stop"));
        assert!(app.auto.held);
        assert!(
            app.handle_schedule_command(Some("stop"))
                .contains("already held")
        );
    }

    #[tokio::test]
    async fn without_wait_the_loop_runs_on_and_next_cycle_is_off() {
        let (mut app, _d) =
            app_with_file("## Loop\n- when: continuous\n- pause: 30s\n\nKeep going.\n");
        app.auto_follow_schedule();
        assert!(
            app.all_tool_definitions()
                .iter()
                .all(|d| d.function.name != "next_cycle")
        );
        let past = Instant::now() - Duration::from_secs(120);
        app.auto.human = past;
        app.auto.due = Some((past, autonomy::Why::Startup));
        // A wait left from before (an older SCHEDULE.md, a restart) is dropped.
        app.auto.ask_wait(60, "old", Instant::now(), Local::now());
        app.schedule_tick();
        let turns = user_turns(&app);
        assert_eq!(turns.len(), 1);
        assert!(
            turns[0].contains("the next cycle follows 30s later"),
            "{}",
            turns[0]
        );
        assert!(!turns[0].contains("call next_cycle"));
        let (out, ok) = app.handle_next_cycle(r#"{"minutes": 30}"#);
        assert!(!ok && out.contains("next_cycle is off"), "{out}");
        assert!(app.auto.wait.is_none());
    }

    #[tokio::test]
    async fn a_failed_cycle_is_retried_later_and_told() {
        let (mut app, _d) = looping();
        app.schedule_tick();
        app.on_idle();
        app.handle_stream_failed("502 Bad Gateway".into());
        app.on_idle();
        let (state, detail) = app.auto_state(Instant::now());
        assert_eq!(state, State::Error);
        assert!(
            detail.starts_with("502 Bad Gateway · next cycle"),
            "{detail}"
        );
        assert!(detail.ends_with("(retry after an error)"), "{detail}");
        app.auto.due = Some((Instant::now(), autonomy::Why::Pause));
        app.schedule_tick();
        assert!(user_turns(&app)[1].contains("The last cycle failed: 502 Bad Gateway"));
    }

    #[tokio::test]
    async fn the_heartbeat_is_written_and_the_loop_ends_with_its_entry() {
        let (mut app, d) = app_with_file(LOOP);
        let hb = d.path().join("hb.json");
        app.auto.path = Some(hb.clone());
        app.auto_follow_schedule();
        let beat = autonomy::read(&hb).unwrap();
        assert_eq!((beat.pid, beat.state), (std::process::id(), State::Waiting));
        assert!(beat.next_cycle_at.is_some());
        std::fs::write(
            d.path().join("SCHEDULE.md"),
            "## Loop\n- when: continuous\n- enabled: false\n\nx\n",
        )
        .unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(d.path().join("SCHEDULE.md"))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(2))
            .unwrap();
        app.schedule_tick();
        assert!(!app.auto.mine());
        assert_eq!(autonomy::read(&hb).unwrap().state, State::Stopped);
        assert!(
            app.all_tool_definitions()
                .iter()
                .all(|d| d.function.name != "next_cycle")
        );
        assert!(
            app.handle_schedule_command(None)
                .contains("Loop — continuous · pause 0s · max 30/h · no next_cycle · disabled")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_messages_follow_edits() {
        let (mut app, d) = app_with_file("## a\n- when: every 1h\n\nold text\n");
        let file = d.path().join("SCHEDULE.md");
        app.waiting_for_response = true;
        app.handle_schedule_command(Some("run a"));
        assert_eq!(app.schedule_queue[0].body, "old text");

        std::fs::write(&file, "## a\n- when: every 1h\n\nnew longer text\n").unwrap();
        app.schedule_tick();
        assert_eq!(app.schedule_queue[0].body, "new longer text");

        let interrupt = "## a\n- when: every 1h\n- mode: interrupt\n\nnow\n";
        std::fs::write(&file, interrupt).unwrap();
        app.inject_scheduled();
        assert!(app.schedule_queue.is_empty() && app.schedule_inject.is_empty());
        assert!(user_turns(&app).last().unwrap().ends_with("now"));

        app.handle_schedule_command(Some("run a"));
        std::fs::write(&file, "## b\n- when: every 2h\n\nother\n").unwrap();
        let report = app.handle_schedule_command(None);
        assert!(
            report.contains("b") && report.contains("every 2h"),
            "{report}"
        );
        assert!(app.schedule_inject.is_empty() && app.schedule_queue.is_empty());

        std::fs::remove_file(&file).unwrap();
        app.schedule_tick();
        assert!(app.scheduler.as_ref().unwrap().entries.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_variant_follows_edits_and_is_shown() {
        let (mut app, d) =
            app_with_file("## a\n- when: every 1h\n- pick: cycle\n\none\n---\ntwo\n---\nthree\n");
        let file = d.path().join("SCHEDULE.md");
        app.waiting_for_response = true;
        app.handle_schedule_command(Some("run a"));
        assert_eq!(app.schedule_queue.len(), 1);
        assert_eq!(app.schedule_queue[0].body, "one");
        // Edited while it waits: the same variant, as edited.
        std::fs::write(
            &file,
            "## a\n- when: every 1h\n- pick: cycle\n\nONE\n---\nTWO\n",
        )
        .unwrap();
        app.schedule_tick();
        assert_eq!(app.schedule_queue[0].body, "ONE");
        let report = app.handle_schedule_command(None);
        assert!(report.contains("2 variants, in turn"), "{report}");
        app.waiting_for_response = false;
        app.turn_busy = false;
        app.schedule_tick();
        let shown = app.messages.iter().rev().find_map(|m| match m {
            ChatEntry::User(t) => Some(t.clone()),
            _ => None,
        });
        assert_eq!(shown.as_deref(), Some("◷ a (1/2)\nONE"));
    }

    #[tokio::test]
    async fn a_continuous_cycle_sends_combined_variants() {
        let (mut app, _d) = app_with_file(
            "## Loop\n- when: continuous\n- pick: random\n- depth: 3\n\nAAA\n---\nBBB\n---\nCCC\n",
        );
        app.auto_follow_schedule();
        let report = app.handle_schedule_command(None);
        assert!(
            report.contains("3 variants, random, 1 to 3 at a time"),
            "{report}"
        );
        let mut sizes = std::collections::HashSet::new();
        for _ in 0..60 {
            let past = Instant::now() - Duration::from_secs(120);
            app.auto.human = past;
            app.auto.due = Some((past, autonomy::Why::Pause));
            app.stop_turn();
            app.schedule_tick();
            let turn = user_turns(&app).last().cloned().unwrap();
            let shown = app.messages.iter().rev().find_map(|m| match m {
                ChatEntry::System(t) if t.starts_with('↻') => Some(t.clone()),
                _ => None,
            });
            let head = shown.unwrap().lines().next().unwrap().to_string();
            let n = ["AAA", "BBB", "CCC"]
                .iter()
                .filter(|t| turn.contains(**t))
                .count();
            assert_eq!(head.matches('+').count() + 1, n, "{head}");
            sizes.insert(n);
        }
        assert_eq!(sizes.len(), 3, "one, two and three at a time");
    }

    #[tokio::test]
    async fn continuous_cycles_take_their_variants_in_turn() {
        let (mut app, _d) = app_with_file(
            "## Loop\n- when: continuous\n- pause: 30s\n- pick: cycle\n\nWatch prices.\n---\nReview a trade.\n",
        );
        app.auto_follow_schedule();
        let mut sent = Vec::new();
        for _ in 0..3 {
            let past = Instant::now() - Duration::from_secs(120);
            app.auto.human = past;
            app.auto.due = Some((past, autonomy::Why::Pause));
            app.stop_turn();
            app.schedule_tick();
            let turn = user_turns(&app).last().cloned().unwrap();
            let shown = app.messages.iter().rev().find_map(|m| match m {
                ChatEntry::System(t) if t.starts_with('↻') => Some(t.clone()),
                _ => None,
            });
            sent.push((turn, shown.unwrap()));
        }
        assert!(sent[0].0.contains("Watch prices.") && !sent[0].0.contains("Review a trade."));
        assert!(sent[1].0.contains("Review a trade.") && !sent[1].0.contains("Watch prices."));
        assert!(sent[2].0.contains("Watch prices."));
        assert!(
            sent[0].1.starts_with("↻ Loop (1/2) · cycle 1"),
            "{}",
            sent[0].1
        );
        assert!(
            sent[1].1.starts_with("↻ Loop (2/2) · cycle 2"),
            "{}",
            sent[1].1
        );
    }

    #[test]
    fn a_missing_loop_or_entry_names_the_files_and_what_is_there() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("SCHEDULE.md");
        let shown = file.display().to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let mut say = |text: Option<&str>, cmd: &str| {
            if let Some(t) = text {
                std::fs::write(&file, t).unwrap();
            }
            app.scheduler = Some(Scheduler::load(vec![file.clone()], None, Local::now()));
            app.handle_schedule_command(Some(cmd))
        };
        let out = say(None, "start");
        assert!(out.contains(&format!("{shown} (not present)")), "{out}");
        assert!(out.contains("- when: continuous"), "{out}");
        let off = "## Loop\n- when: continuous\n- enabled: false\n\nGo on.\n\n## Bad\n- when: often\n\nx\n";
        let out = say(Some(off), "start");
        assert!(
            out.contains("'Loop' is switched off") && out.contains(&shown),
            "{out}"
        );
        assert!(out.contains("'Bad'"), "the file's mistakes too: {out}");
        let out = say(None, "run nope");
        assert!(
            out.contains("There are: Loop.") && out.contains(&shown),
            "{out}"
        );
        assert!(say(None, "stop").contains("Nothing to stop"));
        std::fs::write(&file, [0x23, 0xff, 0xfe]).unwrap();
        let out = say(None, "list");
        assert!(out.contains("cannot be read"), "{out}");
    }
}
