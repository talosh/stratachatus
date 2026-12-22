//! What the current request is doing, stage by stage, as chatus sees it.
//!
//! Only what any OpenAI-compatible server already sends is used: the upload
//! (timed here), the response headers, SSE keep-alive comments, strata's
//! `strata-seamless waiting` comment, llama.cpp/strata `prompt_progress`,
//! and the streamed tokens. Each stage keeps its own timer and amount, and
//! speeds are taken over the last few seconds, not averaged from the start,
//! so the header moves with the server. A finished request leaves a
//! [`Summary`]: where its time went.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::api::context::short;
use crate::api::types::PromptProgress;
use crate::app::Tint;

/// Speeds are measured over this much of the latest history.
const WINDOW: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// The body goes out; `sent` of `total` bytes.
    Sending,
    /// The body is out; the server has not answered (it parses the request
    /// and matches the conversation).
    Preparing,
    /// The server answered and sends only keep-alives: the request waits
    /// for the engine, or the prompt is read from the cache.
    Queued,
    /// The server holds the request until it has compacted the conversation
    /// (strata's `strata-seamless waiting N`).
    Compacting,
    /// The prompt is read (`prompt_progress`).
    Reading,
    Thinking,
    Answering,
    /// A tool call is written; its name.
    Calling(String),
}

impl Stage {
    fn short_name(&self) -> &str {
        match self {
            Stage::Sending => "send",
            Stage::Preparing => "server",
            Stage::Queued => "queue",
            Stage::Compacting => "compaction",
            Stage::Reading => "read",
            Stage::Thinking => "think",
            Stage::Answering => "answer",
            Stage::Calling(_) => "tool call",
        }
    }
}

/// What can happen to a request, as `Live::feed` takes it.
#[derive(Debug, Clone)]
pub enum Signal {
    Sent { sent: u64, total: u64 },
    Accepted,
    Beat,
    ServerWait(u64),
    Progress(PromptProgress),
    Thinking,
    Answering,
    Calling(Option<String>),
}

/// Amount per second over the last `WINDOW` of (time, amount) samples.
#[derive(Debug, Default, Clone)]
struct Rate {
    samples: VecDeque<(Duration, u64)>,
}

impl Rate {
    fn push(&mut self, at: Duration, amount: u64) {
        self.samples.push_back((at, amount));
        while self.samples.len() > 2 && at.saturating_sub(self.samples[1].0) >= WINDOW {
            self.samples.pop_front();
        }
    }

    fn per_sec(&self) -> Option<f64> {
        let (t0, a0) = *self.samples.front()?;
        let (t1, a1) = *self.samples.back()?;
        let span = t1.saturating_sub(t0).as_secs_f64();
        (span >= 0.3 && a1 >= a0).then(|| (a1 - a0) as f64 / span)
    }
}

/// One finished stage.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub stage: Stage,
    pub took: Duration,
    /// Tokens (or bytes while sending) the stage handled.
    pub amount: u64,
}

impl Step {
    fn rate(&self) -> Option<f64> {
        let s = self.took.as_secs_f64();
        (s >= 0.05 && self.amount > 0).then(|| self.amount as f64 / s)
    }
}

/// A request in progress.
#[derive(Debug, Clone)]
pub struct Live {
    /// A cache warm-up rather than a turn.
    pub warm: bool,
    started: Instant,
    stage: Stage,
    since: Instant,
    steps: Vec<Step>,
    /// Built on the UI thread before it was sent.
    build: Duration,
    sent: u64,
    total: u64,
    progress: Option<PromptProgress>,
    /// Tokens of the current stage (one per streamed chunk until the usage).
    count: u64,
    rate: Rate,
    beat: Option<Instant>,
    wait: u64,
}

impl Live {
    pub fn new(warm: bool, build: Duration) -> Self {
        let now = Instant::now();
        Self {
            warm,
            started: now,
            stage: Stage::Sending,
            since: now,
            steps: Vec::new(),
            build,
            sent: 0,
            total: 0,
            progress: None,
            count: 0,
            rate: Rate::default(),
            beat: None,
            wait: 0,
        }
    }

    #[cfg(test)]
    pub fn stage(&self) -> &Stage {
        &self.stage
    }

    fn amount(&self) -> u64 {
        match self.stage {
            Stage::Sending => self.sent,
            Stage::Reading => self
                .progress
                .map_or(0, |p| p.processed.saturating_sub(p.cache)),
            _ => self.count,
        }
    }

    fn enter(&mut self, stage: Stage, now: Instant) {
        if stage == self.stage {
            return;
        }
        let amount = self.amount();
        self.steps.push(Step {
            stage: std::mem::replace(&mut self.stage, stage),
            took: now - self.since,
            amount,
        });
        self.since = now;
        self.count = 0;
        self.rate = Rate::default();
    }

    pub fn feed(&mut self, signal: Signal) {
        self.feed_at(signal, Instant::now());
    }

    fn feed_at(&mut self, signal: Signal, now: Instant) {
        let at = now - self.started;
        match signal {
            Signal::Sent { sent, total } => {
                self.sent = sent;
                self.total = total;
                self.rate.push(at, sent);
                if sent >= total {
                    self.enter(Stage::Preparing, now);
                }
            }
            Signal::Accepted => {
                if matches!(self.stage, Stage::Sending | Stage::Preparing) {
                    self.enter(Stage::Queued, now);
                }
            }
            Signal::Beat => self.beat = Some(now),
            Signal::ServerWait(secs) => {
                self.wait = secs;
                self.beat = Some(now);
                self.enter(Stage::Compacting, now);
            }
            Signal::Progress(p) => {
                self.beat = Some(now);
                // A prompt read again from an earlier point (the server
                // switched to a compacted conversation) starts over.
                if self.progress.is_some_and(|q| p.processed < q.processed) {
                    self.rate = Rate::default();
                }
                self.enter(Stage::Reading, now);
                self.progress = Some(p);
                // the server's own clock: steadier than when chunks arrive
                self.rate.push(
                    Duration::from_millis(p.time_ms),
                    p.processed.saturating_sub(p.cache),
                );
            }
            Signal::Thinking => self.token(Stage::Thinking, now, at),
            Signal::Answering => self.token(Stage::Answering, now, at),
            Signal::Calling(name) => {
                let stage = match (&self.stage, name) {
                    (_, Some(n)) if !n.is_empty() => Stage::Calling(n),
                    (Stage::Calling(n), _) => Stage::Calling(n.clone()),
                    _ => Stage::Calling(String::new()),
                };
                self.token(stage, now, at);
            }
        }
    }

    fn token(&mut self, stage: Stage, now: Instant, at: Duration) {
        // A tool call's name may arrive after its first piece.
        if let (Stage::Calling(old), Stage::Calling(new)) = (&mut self.stage, &stage) {
            if old.is_empty() && !new.is_empty() {
                *old = new.clone();
            }
        } else {
            self.enter(stage, now);
        }
        self.count += 1;
        self.beat = Some(now);
        self.rate.push(at, self.count);
    }

    /// The request is over: where its time went. `completion`: the server's
    /// count of generated tokens, which replaces the chunk count.
    pub fn finish(self, outcome: Outcome, completion: Option<u64>) -> Summary {
        self.finish_at(outcome, completion, Instant::now())
    }

    fn finish_at(mut self, outcome: Outcome, completion: Option<u64>, now: Instant) -> Summary {
        let last = Step {
            stage: self.stage.clone(),
            took: now - self.since,
            amount: self.amount(),
        };
        self.steps.push(last);
        let mut s = Summary {
            warm: self.warm,
            outcome,
            took: now - self.started,
            build: self.build,
            bytes: self.total,
            steps: merge(self.steps),
        };
        if let Some(n) = completion {
            s.recount(n);
        }
        s
    }

    /// The header's line: stage, progress, speed, time, in groups that are
    /// dropped from the end when the line is narrow.
    pub fn line(&self, frame: u8) -> Vec<Vec<(String, Tint)>> {
        self.line_at(frame, Instant::now())
    }

    fn line_at(&self, frame: u8, now: Instant) -> Vec<Vec<(String, Tint)>> {
        const SPIN: [&str; 4] = ["◐", "◓", "◑", "◒"];
        let spin = SPIN[usize::from(frame) % 4];
        let in_stage = now - self.since;
        let total = now - self.started;
        let main = if self.warm {
            Tint::Muted
        } else {
            Tint::Thinking
        };
        let lead = if self.warm { "Warm-up: " } else { "" };
        let mut groups: Vec<Vec<(String, Tint)>> = Vec::new();
        let sep = || (" · ".to_string(), Tint::Muted);
        let rate = self.rate.per_sec();
        let title = match &self.stage {
            Stage::Sending => "Sending the request".to_string(),
            Stage::Preparing => format!("Server is preparing the request ({})", mib(self.total)),
            Stage::Queued => "Waiting for the engine".to_string(),
            Stage::Compacting => "Server compacts the conversation first".to_string(),
            Stage::Reading => "Reading prompt".to_string(),
            Stage::Thinking => "Thinking".to_string(),
            Stage::Answering => "Answering".to_string(),
            Stage::Calling(n) if n.is_empty() => "Writing a tool call".to_string(),
            Stage::Calling(n) => format!("Writing a call to {n}"),
        };
        let tint = if self.stage == Stage::Compacting {
            Tint::Accent
        } else {
            main
        };
        // the stage and its own timer first: they stay on a narrow line
        groups.push(vec![
            (format!("{spin} {lead}{title} "), tint),
            (clock(in_stage), Tint::Fg),
        ]);
        match &self.stage {
            Stage::Sending if self.total > 0 => {
                groups.push(vec![
                    (" ".to_string(), Tint::Muted),
                    (bar(self.sent as f64 / self.total as f64, 10), Tint::Accent),
                    (
                        format!(" {} / {}", mib(self.sent), mib(self.total)),
                        Tint::Fg,
                    ),
                ]);
                if let Some(r) = rate {
                    groups.push(vec![sep(), (format!("{}/s", mib(r as u64)), Tint::Fg)]);
                }
            }
            Stage::Queued => groups.push(vec![(
                " (queued, or reading from the cache)".to_string(),
                Tint::Muted,
            )]),
            Stage::Reading => {
                let p = self.progress.unwrap_or(PromptProgress {
                    total: 0,
                    cache: 0,
                    processed: 0,
                    time_ms: 0,
                });
                groups.push(vec![
                    (" ".to_string(), Tint::Muted),
                    (bar(p.fraction(), 16), Tint::Accent),
                    (
                        format!(
                            " {} / {} {:.0}%",
                            short(p.processed),
                            short(p.total),
                            p.fraction() * 100.0
                        ),
                        Tint::Fg,
                    ),
                ]);
                let r = rate.or_else(|| {
                    let done = p.processed.saturating_sub(p.cache);
                    (p.time_ms > 0 && done > 0).then(|| done as f64 * 1000.0 / p.time_ms as f64)
                });
                if let Some(r) = r {
                    groups.push(vec![sep(), (format!("{} t/s", speed(r)), Tint::Fg)]);
                    let left = p.total.saturating_sub(p.processed) as f64 / r.max(1.0);
                    groups.push(vec![
                        sep(),
                        (
                            format!("~{} left", clock(Duration::from_secs_f64(left))),
                            Tint::Fg,
                        ),
                    ]);
                }
                if p.cache > 0 {
                    groups.push(vec![
                        sep(),
                        (format!("{} cached", short(p.cache)), Tint::Muted),
                    ]);
                }
            }
            Stage::Thinking | Stage::Answering | Stage::Calling(_) => {
                groups.push(vec![
                    sep(),
                    (format!("{} tokens", short(self.count)), Tint::Fg),
                ]);
                if let Some(r) = rate {
                    groups.push(vec![sep(), (format!("{} t/s", speed(r)), Tint::Fg)]);
                }
            }
            _ => {}
        }
        if let Some(b) = self
            .beat
            .map(|b| now - b)
            .filter(|d| *d >= Duration::from_secs(3))
        {
            // quiet for a while: the last sign of life
            groups.push(vec![
                sep(),
                (format!("last heard {} ago", clock(b)), Tint::Muted),
            ]);
        }
        if self.stage == Stage::Compacting && self.wait > 0 {
            groups.push(vec![
                sep(),
                (
                    format!("server says {}", clock(Duration::from_secs(self.wait))),
                    Tint::Muted,
                ),
            ]);
        }
        if total > in_stage + Duration::from_millis(500) {
            groups.push(vec![
                sep(),
                (format!("request {}", clock(total)), Tint::Muted),
            ]);
        }
        groups
    }
}

/// Consecutive steps of the same stage become one (a reply that thinks,
/// answers, then thinks again keeps both thinking steps apart).
fn merge(steps: Vec<Step>) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    for s in steps {
        match out.last_mut() {
            Some(l) if l.stage == s.stage => {
                l.took += s.took;
                l.amount = l.amount.max(s.amount);
            }
            _ if s.took < Duration::from_millis(1) && s.amount == 0 => {}
            _ => out.push(s),
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Stopped,
    Failed,
}

/// A finished request: where its time went.
#[derive(Debug, Clone)]
pub struct Summary {
    pub warm: bool,
    pub outcome: Outcome,
    pub took: Duration,
    build: Duration,
    bytes: u64,
    pub steps: Vec<Step>,
}

impl Summary {
    /// The server's count of generated tokens (strata sends it after the
    /// end) replaces the chunk count, shared out over the stages.
    pub fn recount(&mut self, n: u64) {
        let generated: Vec<_> = self
            .steps
            .iter_mut()
            .filter(|s| {
                matches!(
                    s.stage,
                    Stage::Thinking | Stage::Answering | Stage::Calling(_)
                )
            })
            .collect();
        let counted: u64 = generated.iter().map(|s| s.amount).sum();
        if counted > 0 {
            let scale = n as f64 / counted as f64;
            for s in generated {
                s.amount = (s.amount as f64 * scale).round() as u64;
            }
        }
    }

    /// "Last request 52s: build 8ms · send 0.1s 75 MB · server 5.1s · read
    /// 19.6s 19.4k @ 1.0k t/s · think 26s 2.7k @ 102 t/s".
    pub fn line(&self) -> Vec<Vec<(String, Tint)>> {
        let what = match (self.warm, self.outcome) {
            (true, Outcome::Done) => "Last warm-up",
            (true, _) => "Warm-up stopped after",
            (false, Outcome::Done) => "Last request",
            (false, Outcome::Stopped) => "Request stopped after",
            (false, Outcome::Failed) => "Request failed after",
        };
        let mut groups = vec![vec![
            (format!("{what} "), Tint::Muted),
            (clock(self.took), Tint::Fg),
            (":".to_string(), Tint::Muted),
        ]];
        let mut first = true;
        if self.build >= Duration::from_millis(20) {
            groups.push(vec![(format!(" build {}", clock(self.build)), Tint::Muted)]);
            first = false;
        }
        for s in &self.steps {
            let mut text = format!(" {} {}", s.stage.short_name(), clock(s.took));
            match &s.stage {
                Stage::Sending => text += &format!(" {}", mib(self.bytes)),
                Stage::Reading | Stage::Thinking | Stage::Answering | Stage::Calling(_) => {
                    if let Some(r) = s.rate() {
                        text += &format!(" {} @ {} t/s", short(s.amount), speed(r));
                    }
                }
                _ => {}
            }
            let tint = match s.stage {
                Stage::Reading | Stage::Thinking | Stage::Answering | Stage::Calling(_) => Tint::Fg,
                _ => Tint::Muted,
            };
            let sep = if first { "" } else { " ·" };
            first = false;
            groups.push(vec![(sep.to_string(), Tint::Muted), (text, tint)]);
        }
        groups
    }
}

/// "▕██████▌   ▏" for 0.0..=1.0, `width` cells inside the frame.
fn bar(fraction: f64, width: usize) -> String {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (fraction.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut s = String::from("▕");
    for i in 0..width {
        let fill = eighths.saturating_sub(i * 8).min(8);
        s.push(if fill == 8 { '█' } else { PARTS[fill] });
    }
    s.push('▏');
    s
}

fn speed(r: f64) -> String {
    if r >= 1000.0 {
        format!("{:.2}k", r / 1000.0)
    } else if r >= 100.0 {
        format!("{r:.0}")
    } else {
        format!("{r:.1}")
    }
}

fn mib(bytes: u64) -> String {
    let m = bytes as f64 / 1_048_576.0;
    if m >= 10.0 {
        format!("{m:.0} MB")
    } else if m >= 0.1 {
        format!("{m:.1} MB")
    } else {
        format!("{} kB", bytes / 1024)
    }
}

/// "8ms", "0.4s", "12s", "2m 05s".
pub fn clock(d: Duration) -> String {
    let ms = d.as_millis();
    match ms {
        0..100 => format!("{ms}ms"),
        100..10_000 => format!("{:.1}s", d.as_secs_f64()),
        10_000..60_000 => format!("{}s", d.as_secs()),
        _ => format!("{}m {:02}s", d.as_secs() / 60, d.as_secs() % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(groups: &[Vec<(String, Tint)>]) -> String {
        groups.iter().flatten().map(|(t, _)| t.as_str()).collect()
    }

    fn pp(processed: u64, time_ms: u64) -> PromptProgress {
        PromptProgress {
            total: 50_000,
            cache: 10_000,
            processed,
            time_ms,
        }
    }

    #[test]
    fn a_request_goes_through_its_stages_and_leaves_where_the_time_went() {
        let t0 = Instant::now();
        let mut l = Live::new(false, Duration::from_millis(8));
        l.started = t0;
        l.since = t0;
        let at = |ms| t0 + Duration::from_millis(ms);
        l.feed_at(
            Signal::Sent {
                sent: 4 << 20,
                total: 8 << 20,
            },
            at(50),
        );
        assert_eq!(l.stage(), &Stage::Sending);
        assert!(text(&l.line_at(0, at(60))).contains("4.0 MB / 8.0 MB"));
        l.feed_at(
            Signal::Sent {
                sent: 8 << 20,
                total: 8 << 20,
            },
            at(100),
        );
        assert_eq!(l.stage(), &Stage::Preparing);
        l.feed_at(Signal::Accepted, at(3_100));
        assert_eq!(l.stage(), &Stage::Queued);
        l.feed_at(Signal::Progress(pp(12_000, 2_000)), at(5_100));
        l.feed_at(Signal::Progress(pp(22_000, 4_000)), at(7_100));
        l.feed_at(Signal::Progress(pp(30_000, 6_000)), at(9_100));
        let line = text(&l.line_at(0, at(9_200)));
        assert!(line.contains("Reading prompt"), "{line}");
        assert!(line.contains("30.0k / 50.0k"), "{line}");
        // the last 3 s: 8k (and 10k before) in 2 s each
        assert!(
            line.contains("4.50k t/s") || line.contains("4.00k t/s"),
            "{line}"
        );
        assert!(line.contains("left"), "{line}");
        for i in 0..50 {
            l.feed_at(Signal::Thinking, at(10_000 + i * 10));
        }
        assert!(text(&l.line_at(0, at(10_500))).contains("Thinking 0.5s · 50 tokens"));
        l.feed_at(Signal::Calling(None), at(11_000));
        l.feed_at(Signal::Calling(Some("use_tool".into())), at(11_010));
        assert_eq!(l.stage(), &Stage::Calling("use_tool".into()));
        let s = l.finish_at(Outcome::Done, Some(100), at(12_000));
        let stages: Vec<_> = s
            .steps
            .iter()
            .map(|s| s.stage.short_name().to_string())
            .collect();
        assert_eq!(
            stages,
            ["send", "server", "queue", "read", "think", "tool call"]
        );
        let line = text(&s.line());
        assert!(
            line.starts_with("Last request 12s: send 0.1s 8.0 MB · server 3.0s"),
            "{line}"
        );
        assert!(line.contains("think 1.0s 96 @ 96.0 t/s"), "{line}");
        assert!(line.contains("server 3.0s"), "{line}");
        assert!(line.contains("read "), "{line}");
        assert!(line.contains("read 4.9s 20.0k @ 4.08k t/s"), "{line}");
    }

    #[test]
    fn a_quiet_server_shows_when_it_was_last_heard() {
        let t0 = Instant::now();
        let mut l = Live::new(true, Duration::ZERO);
        l.started = t0;
        l.since = t0;
        l.feed_at(
            Signal::Sent {
                sent: 10,
                total: 10,
            },
            t0,
        );
        l.feed_at(Signal::Accepted, t0);
        l.feed_at(Signal::Beat, t0 + Duration::from_secs(1));
        let line = text(&l.line_at(0, t0 + Duration::from_secs(9)));
        assert!(
            line.starts_with("◐ Warm-up: Waiting for the engine"),
            "{line}"
        );
        assert!(line.contains("last heard 8.0s ago"), "{line}");
    }

    #[test]
    fn a_prompt_read_again_from_an_earlier_point_starts_its_speed_over() {
        let t0 = Instant::now();
        let mut l = Live::new(false, Duration::ZERO);
        l.feed_at(Signal::Progress(pp(40_000, 10_000)), t0);
        l.feed_at(Signal::Progress(pp(15_000, 1_000)), t0);
        assert_eq!(l.rate.samples.len(), 1);
    }

    #[test]
    fn bars_and_clocks_read_well() {
        assert_eq!(bar(0.0, 4), "▕    ▏");
        assert_eq!(bar(0.5, 4), "▕██  ▏");
        assert_eq!(bar(1.0, 4), "▕████▏");
        assert_eq!(bar(0.3125, 4), "▕█▎  ▏");
        assert_eq!(clock(Duration::from_millis(8)), "8ms");
        assert_eq!(clock(Duration::from_millis(5_120)), "5.1s");
        assert_eq!(clock(Duration::from_secs(125)), "2m 05s");
        assert_eq!(speed(1_234.0), "1.23k");
    }
}
