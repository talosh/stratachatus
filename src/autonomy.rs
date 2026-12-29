//! Continuous operation: the loop behind a `when: continuous` entry in
//! SCHEDULE.md. Whenever the model has finished, it is sent the entry's
//! message again after a pause, so it keeps working instead of waiting.
//!
//! The user's messages, scheduled messages and finished background tasks go
//! first: they start turns of their own. The next cycle starts when all of
//! these are true:
//! - the model is idle, the input line is empty and no key was pressed for a
//!   minute;
//! - the pause after the last turn has passed. It doubles after each turn
//!   that called no tool, grows after failed requests, is 2 minutes after a
//!   turn the user started, and runs to the time the model set with
//!   `next_cycle`, which is offered only when the entry sets `wait:` and is
//!   held to it. That wait ends with the next turn (scheduled, the user's,
//!   a background result) that finishes without calling `next_cycle` again;
//! - fewer than `max` cycles started in the last hour;
//! - no context compression is running. Compression gets up to 3 minutes.
//!
//! Ctrl+C holds the loop until `/schedule start`. A heartbeat file records
//! what this chatus is doing (thinking, tool, delegated, compressing,
//! waiting, held, paused, error, stalled, idle, stopped). Other programs can
//! watch it. It also works as a lock: one chatus per project runs the loop.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

/// The tool the model calls to wait.
pub const NEXT_CYCLE: &str = "next_cycle";
pub const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// The loop waits while the user is at the keyboard.
pub const HUMAN_QUIET: Duration = Duration::from_secs(60);
pub const STARTUP_GRACE: Duration = Duration::from_secs(60);
/// How long a due cycle waits for compression in progress.
pub const MAINTENANCE_GRACE: Duration = Duration::from_secs(180);
/// Busy without any stream, tool or compression event this long: stalled.
pub const STALL: Duration = Duration::from_secs(600);
pub const MAX_WAIT_MINUTES: u64 = 720;
/// A heartbeat this old belongs to a chatus that is gone.
pub const STALE: Duration = Duration::from_secs(60);
/// The least the backoff after turns without a tool call doubles from: with
/// no pause between cycles, a model with nothing to do would spin.
const MIN_BACKOFF_BASE: Duration = Duration::from_secs(10);
const HOUR: Duration = Duration::from_secs(3600);

/// Who started the current turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Origin {
    /// Background results, background polls.
    #[default]
    Other,
    Human,
    Scheduled,
    Continuation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Waiting for or reading the model's reply.
    Thinking,
    Tool,
    /// Subagents or background tasks are working.
    Delegated,
    Compressing,
    /// Until the next cycle (pause, backoff, next_cycle, hourly limit).
    Waiting,
    /// Stopped by the user (Ctrl+C or /schedule stop).
    Held,
    /// /schedule pause.
    Paused,
    /// The last cycle failed; waiting to retry.
    Error,
    /// Busy without progress for 10 minutes.
    Stalled,
    Idle,
    /// chatus has exited.
    Stopped,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Thinking => "thinking",
            State::Tool => "tool",
            State::Delegated => "delegated",
            State::Compressing => "compressing",
            State::Waiting => "waiting",
            State::Held => "held",
            State::Paused => "paused",
            State::Error => "error",
            State::Stalled => "stalled",
            State::Idle => "idle",
            State::Stopped => "stopped",
        }
    }
}

/// Why the next cycle is not sooner.
#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    Pause,
    /// Turns in a row without a tool call.
    Backoff(u32),
    /// Failed turns in a row.
    Error(u32),
    /// next_cycle: the model's reason.
    Asked(String),
    /// `max` cycles in the last hour.
    Cap,
    Startup,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::Pause => write!(f, "pause"),
            Why::Backoff(n) => write!(f, "{n} turns without a tool call"),
            Why::Error(1) => write!(f, "retry after an error"),
            Why::Error(n) => write!(f, "retry after {n} errors"),
            Why::Asked(r) if r.is_empty() => write!(f, "asked to wait"),
            Why::Asked(r) => write!(f, "{r}"),
            Why::Cap => write!(f, "hourly limit"),
            Why::Startup => write!(f, "after starting"),
        }
    }
}

/// A wait the model asked for with next_cycle.
#[derive(Clone, Debug)]
pub struct Wait {
    pub until: Instant,
    pub at: DateTime<Local>,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Lock {
    /// No continuous entry (or not looked yet).
    #[default]
    None,
    Mine,
    /// Another chatus (pid) runs this project's loop.
    Other(u32),
}

#[derive(Default, Debug)]
struct Turn {
    origin: Origin,
    tools: usize,
    waited: bool,
    failed: Option<String>,
}

#[derive(Debug)]
pub struct Autonomy {
    /// `[schedule] idle_backoff`: the longest wait after turns without a
    /// tool call; None (the default) for no backoff.
    pub idle_backoff: Option<Duration>,
    pub lock: Lock,
    pub cycle: u64,
    /// When the next cycle may start, and why not sooner. None while a
    /// turn runs.
    pub due: Option<(Instant, Why)>,
    pub wait: Option<Wait>,
    pub held: bool,
    pub last_error: Option<String>,
    /// Told to the model with the first cycle after a restart.
    pub restart_note: Option<String>,
    /// Told to the model with the next cycle: chatus ended the last turn
    /// (see `crate::stuck`).
    pub ended_note: Option<String>,
    pub checkpoint: Option<DateTime<Local>>,
    /// The last stream, tool or compression event.
    pub progress: Instant,
    /// The last key press or paste.
    pub human: Instant,
    /// Origin of the next turn send_user_text starts (default: Human).
    pub next_origin: Option<Origin>,
    /// The heartbeat file (None: not written, as in tests).
    pub path: Option<PathBuf>,
    pub written: Option<(State, Instant)>,
    quiet: u32,
    errors: u32,
    sent: VecDeque<Instant>,
    turn: Turn,
    was_busy: bool,
}

impl Default for Autonomy {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            idle_backoff: None,
            lock: Lock::None,
            cycle: 0,
            due: None,
            wait: None,
            held: false,
            last_error: None,
            restart_note: None,
            ended_note: None,
            checkpoint: None,
            progress: now,
            human: now,
            next_origin: None,
            path: None,
            written: None,
            quiet: 0,
            errors: 0,
            sent: VecDeque::new(),
            turn: Turn::default(),
            was_busy: false,
        }
    }
}

fn scale(d: Duration, doublings: u32) -> Duration {
    d.saturating_mul(1 << doublings.min(16)).min(MAX_BACKOFF)
}

impl Autonomy {
    pub fn with_idle_backoff(cap: Option<Duration>) -> Self {
        Self {
            idle_backoff: cap,
            ..Default::default()
        }
    }

    pub fn mine(&self) -> bool {
        self.lock == Lock::Mine
    }

    /// Take the loop. `prev`: the heartbeat a former chatus left.
    pub fn take(&mut self, prev: Option<&Heartbeat>, now: Instant, wall: DateTime<Local>) {
        self.lock = Lock::Mine;
        self.due = Some((now + STARTUP_GRACE, Why::Startup));
        let Some(p) = prev else { return };
        self.held = p.held;
        self.cycle = p.cycle;
        if let Some(until) = p.wait_until.as_deref().and_then(parse_time)
            && until > wall
        {
            let left = (until - wall).to_std().unwrap_or_default();
            self.wait = Some(Wait {
                until: now + left,
                at: until,
                reason: p.wait_reason.clone().unwrap_or_default(),
            });
        }
        // The last state before a crash: work may have been half done.
        let unfinished = matches!(
            p.state,
            State::Thinking | State::Tool | State::Delegated | State::Stalled
        ) && p.pid != std::process::id();
        if unfinished {
            let when = p
                .updated_at
                .as_deref()
                .and_then(parse_time)
                .map(|t| t.format("%H:%M:%S").to_string())
                .unwrap_or_else(|| "?".into());
            let what = if p.detail.is_empty() {
                p.state.label().to_string()
            } else {
                format!("{} ({})", p.state.label(), p.detail)
            };
            self.restart_note = Some(format!(
                "chatus was restarted. Its last heartbeat ({when}) showed: {what}. Work in \
                 progress then may or may not have finished: check the actual state before \
                 repeating any action."
            ));
        }
    }

    pub fn release(&mut self) {
        self.lock = Lock::None;
        self.due = None;
        self.wait = None;
    }

    /// Called after every event: notes when a turn begins or ends. True
    /// when a turn just ended (the next cycle is planned then).
    pub fn observe(&mut self, busy: bool, now: Instant, pause: Duration) -> bool {
        let was = std::mem::replace(&mut self.was_busy, busy);
        if busy && !was {
            self.due = None;
        }
        if was && !busy {
            self.plan(now, pause);
            return true;
        }
        false
    }

    pub fn turn_started(&mut self, origin: Origin) {
        self.turn.origin = origin;
        self.progress = Instant::now();
    }

    /// What started the turn in progress.
    pub fn turn_origin(&self) -> Origin {
        self.turn.origin
    }

    pub fn count_tools(&mut self, n: usize) {
        self.turn.tools += n;
    }

    pub fn failed(&mut self, error: &str) {
        self.turn.failed = Some(error.lines().next().unwrap_or(error).to_string());
    }

    /// next_cycle: wait `minutes` (1 to 720).
    pub fn ask_wait(&mut self, minutes: u64, reason: &str, now: Instant, wall: DateTime<Local>) {
        let d = Duration::from_secs(minutes.clamp(1, MAX_WAIT_MINUTES) * 60);
        self.turn.waited = true;
        self.wait = Some(Wait {
            until: now + d,
            at: wall + chrono::Duration::from_std(d).unwrap_or_default(),
            reason: reason.trim().to_string(),
        });
    }

    /// Keep the wait within `most` (the entry's `wait:`); none: no wait.
    pub fn limit_wait(&mut self, most: Option<Duration>, now: Instant) {
        let Some(w) = self.wait.as_mut() else { return };
        let Some(most) = most else {
            self.wait = None;
            return;
        };
        let latest = now + most;
        if w.until > latest {
            let cut = w.until - latest;
            w.until = latest;
            w.at -= chrono::Duration::from_std(cut).unwrap_or_default();
        }
    }

    /// The turn ended: when may the next cycle start?
    fn plan(&mut self, now: Instant, pause: Duration) {
        let turn = std::mem::take(&mut self.turn);
        // A wait asked for earlier holds only until a turn ends without
        // asking again: a scheduled message, the user or a background result
        // may have changed what there is to do. A failed request decided
        // nothing, so the wait stays.
        if !turn.waited && turn.failed.is_none() {
            self.wait = None;
        }
        match &turn.failed {
            Some(e) => {
                self.errors += 1;
                self.last_error = Some(e.clone());
            }
            None => {
                self.errors = 0;
                self.last_error = None;
            }
        }
        if turn.origin == Origin::Human || turn.waited || turn.tools > 0 {
            self.quiet = 0;
        } else if turn.failed.is_none() {
            self.quiet += 1;
        }
        let mut next = (pause, Why::Pause);
        if self.quiet > 1
            && let Some(cap) = self.idle_backoff
        {
            let base = pause.max(MIN_BACKOFF_BASE);
            let d = scale(base, self.quiet - 1).min(cap);
            if d > pause {
                next = (d, Why::Backoff(self.quiet));
            }
        }
        if self.errors > 0 {
            let d = scale(Duration::from_secs(60), self.errors - 1).max(pause);
            if d > next.0 {
                next = (d, Why::Error(self.errors));
            }
        }
        self.due = Some((now + next.0, next.1));
    }

    fn in_last_hour(&self, now: Instant) -> impl Iterator<Item = &Instant> {
        self.sent
            .iter()
            .filter(move |t| now.saturating_duration_since(**t) < HOUR)
    }

    pub fn cycles_last_hour(&self, now: Instant) -> usize {
        self.in_last_hour(now).count()
    }

    /// When the next cycle may start and why not sooner; None while a turn
    /// runs.
    pub fn next(&self, now: Instant, max_per_hour: u32) -> Option<(Instant, Why)> {
        let (mut at, mut why) = self.due.clone()?;
        if let Some(w) = &self.wait
            && w.until > at
        {
            at = w.until;
            why = Why::Asked(w.reason.clone());
        }
        let recent: Vec<&Instant> = self.in_last_hour(now).collect();
        let max = max_per_hour as usize;
        if max > 0 && recent.len() >= max {
            let free = *recent[recent.len() - max] + HOUR;
            if free > at {
                at = free;
                why = Why::Cap;
            }
        }
        Some((at, why))
    }

    pub fn ready(&self, now: Instant, max_per_hour: u32) -> bool {
        !self.held
            && self
                .next(now, max_per_hour)
                .is_some_and(|(at, _)| at <= now)
    }

    /// A cycle starts now.
    pub fn started_cycle(&mut self, now: Instant) {
        self.cycle += 1;
        self.sent.push_back(now);
        while self
            .sent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= HOUR)
        {
            self.sent.pop_front();
        }
        self.due = None;
        self.wait = None;
        self.next_origin = Some(Origin::Continuation);
    }

    pub fn errors(&self) -> u32 {
        self.errors
    }
}

/// The tool offered while this chatus runs a loop whose entry sets `wait:`
/// (`most`).
pub fn tool_definition(most: Duration) -> crate::api::types::ToolDefinition {
    let most = most.as_secs() / 60;
    crate::api::types::ToolDefinition {
        tool_type: "function".into(),
        function: crate::api::types::FunctionDefinition {
            name: NEXT_CYCLE.into(),
            description: format!(
                "Continuous operation: when nothing useful can be done now, wait before the \
                 next cycle (at most {most} minutes). It does not block: call it, then end \
                 your turn with a reply that has no tool call. Not for waiting on bg_run tasks or subagents: they start a turn \
                 when they finish. A scheduled message, the user or a finished background \
                 task can start a turn sooner; such a turn ends the wait unless it calls \
                 next_cycle again."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "minutes": {"type": "integer", "description": format!("1 to {most}")},
                    "reason": {"type": "string", "description": "what you are waiting for"}
                },
                "required": ["minutes"]
            }),
        },
    }
}

// --- heartbeat file ---------------------------------------------------------

/// What the heartbeat file holds. Times are RFC 3339.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Heartbeat {
    pub pid: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub project: PathBuf,
    #[serde(default)]
    pub updated_at: Option<String>,
    pub state: State,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub held: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub cycle: u64,
    #[serde(default)]
    pub next_cycle_at: Option<String>,
    #[serde(default)]
    pub wait_until: Option<String>,
    #[serde(default)]
    pub wait_reason: Option<String>,
    #[serde(default)]
    pub cycles_last_hour: usize,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub checkpoint_at: Option<String>,
}

pub fn parse_time(s: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Local))
}

pub fn time_text(t: DateTime<Local>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// `<state dir>/chatus/heartbeat/<project path with / as ->.json`.
pub fn heartbeat_path(state_dir: &Path, project: &Path) -> PathBuf {
    let name = project.to_string_lossy().replace('/', "-");
    state_dir
        .join("chatus/heartbeat")
        .join(format!("{name}.json"))
}

pub fn read(path: &Path) -> Option<Heartbeat> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn write(path: &Path, hb: &Heartbeat) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(hb)?)?;
    std::fs::rename(&tmp, path)
}

impl Heartbeat {
    /// Another chatus that is still running holds the loop.
    pub fn held_elsewhere(&self, now: DateTime<Local>) -> bool {
        self.pid != std::process::id()
            && self.state != State::Stopped
            && self
                .updated_at
                .as_deref()
                .and_then(parse_time)
                .is_some_and(|t| (now - t).to_std().unwrap_or_default() < STALE)
            && pid_alive(self.pid)
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 checks that the process exists without touching it.
        let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAUSE: Duration = Duration::from_secs(30);

    fn ended(a: &mut Autonomy, now: Instant) {
        assert!(!a.observe(true, now, PAUSE));
        assert!(a.observe(false, now, PAUSE));
    }

    #[test]
    fn without_a_pause_work_goes_on_at_once_and_idle_turns_still_back_off() {
        let now = Instant::now();
        let mut a = Autonomy {
            idle_backoff: Some(MAX_BACKOFF),
            ..Default::default()
        };
        let mut turn = |tools: usize| {
            a.count_tools(tools);
            a.observe(true, now, Duration::ZERO);
            a.observe(false, now, Duration::ZERO);
            a.due.as_ref().unwrap().0 - now
        };
        assert_eq!(turn(3), Duration::ZERO);
        assert_eq!(turn(1), Duration::ZERO);
        assert_eq!(turn(0), Duration::ZERO);
        assert_eq!(turn(0), Duration::from_secs(20));
        assert_eq!(turn(0), Duration::from_secs(40));
        assert_eq!(turn(1), Duration::ZERO);
    }

    fn wait_of(a: &Autonomy, now: Instant) -> Duration {
        a.next(now, 0).unwrap().0 - now
    }

    #[test]
    fn idle_turns_do_not_back_off_unless_configured_and_then_up_to_the_cap() {
        let now = Instant::now();
        let mut a = Autonomy::default();
        for _ in 0..6 {
            a.turn_started(Origin::Continuation);
            ended(&mut a, now);
        }
        assert_eq!(
            a.next(now, 0),
            Some((now + PAUSE, Why::Pause)),
            "off by default"
        );
        a.idle_backoff = Some(Duration::from_secs(120));
        let mut waits = Vec::new();
        for _ in 0..4 {
            a.turn_started(Origin::Continuation);
            ended(&mut a, now);
            waits.push(wait_of(&a, now).as_secs());
        }
        assert_eq!(waits, [120, 120, 120, 120], "capped at 2 minutes");
    }

    #[test]
    fn a_turn_ending_plans_the_next_cycle_after_the_pause() {
        let mut a = Autonomy::default();
        let now = Instant::now();
        a.turn_started(Origin::Continuation);
        a.count_tools(2);
        ended(&mut a, now);
        assert_eq!(a.next(now, 0), Some((now + PAUSE, Why::Pause)));
        assert!(!a.ready(now, 0));
        assert!(a.ready(now + PAUSE, 0));
        a.held = true;
        assert!(!a.ready(now + PAUSE, 0), "held by the user");
    }

    #[test]
    fn turns_without_tools_back_off_up_to_half_an_hour() {
        let mut a = Autonomy {
            idle_backoff: Some(MAX_BACKOFF),
            ..Default::default()
        };
        let now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..10 {
            a.turn_started(Origin::Continuation);
            ended(&mut a, now);
            waits.push(wait_of(&a, now).as_secs());
        }
        assert_eq!(waits, [30, 60, 120, 240, 480, 960, 1800, 1800, 1800, 1800]);
        assert_eq!(a.next(now, 0).unwrap().1, Why::Backoff(10));
        // A tool call, a next_cycle wait or a message from the user resets it.
        a.turn_started(Origin::Continuation);
        a.count_tools(1);
        ended(&mut a, now);
        assert_eq!(wait_of(&a, now).as_secs(), 30);
    }

    #[test]
    fn errors_retry_later_and_a_human_turn_leaves_time_to_read() {
        let mut a = Autonomy::default();
        let now = Instant::now();
        for want in [60, 120, 240] {
            a.turn_started(Origin::Continuation);
            a.failed("connection refused\nmore");
            ended(&mut a, now);
            assert_eq!(wait_of(&a, now).as_secs(), want);
        }
        assert_eq!(a.last_error.as_deref(), Some("connection refused"));
        assert_eq!(a.next(now, 0).unwrap().1, Why::Error(3));
        // A turn of the user's own goes on after the pause like any other
        // (it used to hold the loop for two minutes).
        a.turn_started(Origin::Human);
        ended(&mut a, now);
        assert_eq!(a.next(now, 0), Some((now + PAUSE, Why::Pause)));
        assert_eq!(a.last_error, None);
    }

    #[test]
    fn next_cycle_and_the_hourly_limit_push_the_cycle_back() {
        let mut a = Autonomy::default();
        let now = Instant::now();
        let wall = Local::now();
        a.turn_started(Origin::Continuation);
        a.ask_wait(20, " no news yet ", now, wall);
        ended(&mut a, now);
        assert_eq!(
            a.next(now, 0),
            Some((
                now + Duration::from_secs(1200),
                Why::Asked("no news yet".into())
            ))
        );
        a.ask_wait(100_000, "", now, wall);
        assert_eq!(wait_of(&a, now).as_secs(), 720 * 60, "at most 12 hours");

        let mut a = Autonomy::default();
        for i in 0..3 {
            a.started_cycle(now + Duration::from_secs(i * 60));
        }
        a.turn_started(Origin::Continuation);
        a.count_tools(1);
        let later = now + Duration::from_secs(300);
        ended(&mut a, later);
        assert_eq!(a.cycle, 3);
        assert_eq!(a.cycles_last_hour(later), 3);
        assert_eq!(a.next(later, 3), Some((now + HOUR, Why::Cap)));
        assert_eq!(a.next(later, 4).unwrap().1, Why::Pause);
        assert!(a.wait.is_none() && a.due.is_some());
    }

    #[test]
    fn a_turn_that_does_not_ask_again_ends_the_wait() {
        let mut a = Autonomy::default();
        let now = Instant::now();
        let wall = Local::now();
        a.turn_started(Origin::Continuation);
        a.ask_wait(60, "quiet market", now, wall);
        ended(&mut a, now);
        assert_eq!(wait_of(&a, now).as_secs(), 3600);

        // A failed scheduled turn decided nothing: the wait stays.
        a.turn_started(Origin::Scheduled);
        a.failed("timeout");
        ended(&mut a, now);
        assert!(a.wait.is_some());

        // A scheduled turn that asks again keeps waiting, to its new time.
        a.turn_started(Origin::Scheduled);
        a.ask_wait(30, "still quiet", now, wall);
        ended(&mut a, now);
        assert_eq!(a.next(now, 0).unwrap().1, Why::Asked("still quiet".into()));

        // One that does not ask goes back to the pause.
        a.turn_started(Origin::Scheduled);
        a.count_tools(3);
        ended(&mut a, now);
        assert!(a.wait.is_none());
        assert_eq!(a.next(now, 0), Some((now + PAUSE, Why::Pause)));
    }

    #[test]
    fn a_new_turn_drops_the_planned_cycle() {
        let mut a = Autonomy::default();
        let now = Instant::now();
        a.due = Some((now, Why::Pause));
        a.observe(true, now, PAUSE);
        assert!(a.next(now, 0).is_none(), "the turn's end plans again");
    }

    #[test]
    fn restart_recovers_the_wait_and_warns_about_unfinished_work() {
        let wall = Local::now();
        let hb = Heartbeat {
            pid: 1,
            version: "0.5.25".into(),
            project: "/p".into(),
            updated_at: Some(time_text(wall - chrono::Duration::minutes(5))),
            state: State::Tool,
            detail: "shell 40s".into(),
            held: false,
            paused: false,
            cycle: 41,
            next_cycle_at: None,
            wait_until: Some(time_text(wall + chrono::Duration::minutes(10))),
            wait_reason: Some("market closed".into()),
            cycles_last_hour: 3,
            last_error: None,
            checkpoint_at: None,
        };
        let now = Instant::now();
        let mut a = Autonomy::default();
        a.take(Some(&hb), now, wall);
        assert!(a.mine() && !a.held);
        assert_eq!(a.cycle, 41);
        let (at, why) = a.next(now, 0).unwrap();
        assert_eq!(why, Why::Asked("market closed".into()));
        assert!(at > now + Duration::from_secs(590));
        let note = a.restart_note.clone().unwrap();
        assert!(note.contains("tool (shell 40s)") && note.contains("check the actual state"));

        let clean = Heartbeat {
            state: State::Stopped,
            held: true,
            wait_until: None,
            ..hb
        };
        let mut a = Autonomy::default();
        a.take(Some(&clean), now, wall);
        assert!(a.held && a.restart_note.is_none());
        assert_eq!(a.next(now, 0).unwrap(), (now + STARTUP_GRACE, Why::Startup));
    }

    #[test]
    fn the_heartbeat_file_is_a_lock_while_its_chatus_runs() {
        let d = tempfile::tempdir().unwrap();
        let path = heartbeat_path(d.path(), Path::new("/mnt/dev/trading"));
        assert!(path.ends_with("chatus/heartbeat/-mnt-dev-trading.json"));
        let now = Local::now();
        let mut hb = Heartbeat {
            pid: std::process::id(),
            version: String::new(),
            project: "/mnt/dev/trading".into(),
            updated_at: Some(time_text(now)),
            state: State::Waiting,
            detail: String::new(),
            held: false,
            paused: false,
            cycle: 1,
            next_cycle_at: None,
            wait_until: None,
            wait_reason: None,
            cycles_last_hour: 1,
            last_error: None,
            checkpoint_at: None,
        };
        write(&path, &hb).unwrap();
        let back = read(&path).unwrap();
        assert_eq!(back.state, State::Waiting);
        assert!(!back.held_elsewhere(now), "this process");
        // The parent of this test process (cargo) is alive.
        hb.pid = std::os::unix::process::parent_id();
        assert!(hb.held_elsewhere(now));
        assert!(
            !hb.held_elsewhere(now + chrono::Duration::minutes(2)),
            "stale"
        );
        hb.state = State::Stopped;
        assert!(!hb.held_elsewhere(now), "exited cleanly");
    }
}
