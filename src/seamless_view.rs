//! The server's background compaction, as the header shows it.
//!
//! A seamless strata server (the Python one and the Rust one alike) answers
//! `GET /v1/seamless` with its settings, its counters and the compaction job
//! in progress: its number, state, seconds so far, the size of the
//! conversation it compacts (`view_tokens`) and the memory tokens written so
//! far. chatus reads it every 2 s and turns it into a line: what the job is
//! doing, how fast the memory grows (over the last few seconds, on the
//! server's clock), and between jobs, when the next one starts and how the
//! last one went. Nothing here needs a server change.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::api::context::short;
use crate::app::Tint;
use crate::live::clock;

/// Speeds are taken over this much of the job's own time.
const WINDOW_S: f64 = 8.0;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Status {
    pub mode: String,
    /// Compaction starts past this many prompt tokens...
    pub start: u64,
    /// ...and the request waits for it past this many.
    pub urgent: u64,
    pub retain: u64,
    /// The engine's share given to background work.
    pub share: f64,
    pub records: u64,
    pub compactions: u64,
    pub failed: u64,
    pub cancelled: u64,
    /// Compactions made without the model (its memory failed): the oldest
    /// part is kept roughly. Missing on servers that do not count them.
    pub emergencies: u64,
    /// Why the last compaction failed, when the server says.
    pub last_failure: Option<String>,
    pub job: Option<Job>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Job {
    pub n: u64,
    /// COMPACTING (writing the memory), REBUILDING (reading the compacted
    /// conversation), CATCHING_UP, DONE.
    pub state: String,
    /// Seconds since the job started.
    pub s: f64,
    pub view_tokens: u64,
    pub memory_tokens_so_far: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Failed,
    Cancelled,
    /// Made without the model, after its memory failed.
    Emergency,
    /// Gone without a counter moving (a restart, a stale job).
    Ended,
}

/// The last job that ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub n: u64,
    pub outcome: Outcome,
    pub took: Duration,
    pub view: u64,
    pub memory: u64,
    pub at: Instant,
}

#[derive(Debug, Default)]
pub struct SeamlessView {
    pub status: Option<Status>,
    /// When `status` came: the job's timer runs on between reads.
    seen: Option<Instant>,
    /// (job seconds, memory tokens) of the job in progress.
    samples: VecDeque<(f64, u64)>,
    pub last: Option<Finished>,
}

impl SeamlessView {
    /// Take the server's latest status. Returns a warning for the chat
    /// when a compaction failed or had to be made without the model.
    pub fn update(&mut self, st: Status) -> Option<String> {
        self.update_at(st, Instant::now())
    }

    fn update_at(&mut self, st: Status, now: Instant) -> Option<String> {
        let before = self.status.take();
        let warning = before.as_ref().and_then(|prev| warning(prev, &st));
        if let Some(prev) = &before
            && let Some(pj) = &prev.job
            && st.job.as_ref().is_none_or(|j| j.n != pj.n)
        {
            let outcome = if st.emergencies > prev.emergencies {
                Outcome::Emergency
            } else if st.compactions > prev.compactions {
                Outcome::Done
            } else if st.failed > prev.failed {
                Outcome::Failed
            } else if st.cancelled > prev.cancelled {
                Outcome::Cancelled
            } else {
                Outcome::Ended
            };
            let since = self
                .seen
                .map_or(0.0, |t| now.duration_since(t).as_secs_f64());
            self.last = Some(Finished {
                n: pj.n,
                outcome,
                took: Duration::from_secs_f64(pj.s + since),
                view: pj.view_tokens,
                memory: pj.memory_tokens_so_far,
                at: now,
            });
            self.samples.clear();
        }
        if let Some(j) = &st.job {
            let same = before
                .as_ref()
                .and_then(|b| b.job.as_ref())
                .is_some_and(|b| b.n == j.n);
            if !same {
                self.samples.clear();
            }
            if j.state == "COMPACTING" {
                self.samples.push_back((j.s, j.memory_tokens_so_far));
                while self.samples.len() > 2 && j.s - self.samples[1].0 >= WINDOW_S {
                    self.samples.pop_front();
                }
            }
        }
        self.status = Some(st);
        self.seen = Some(now);
        warning
    }

    /// The server stopped answering (or switched): nothing stale is shown.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.job.is_some())
    }

    /// Memory tokens a second over the last few seconds.
    fn rate(&self) -> Option<f64> {
        let (t0, a0) = *self.samples.front()?;
        let (t1, a1) = *self.samples.back()?;
        (t1 - t0 >= 1.5 && a1 >= a0).then(|| (a1 - a0) as f64 / (t1 - t0))
    }

    /// The header's part: "Compaction #5 writing memory 3.0k tokens · 33 t/s
    /// · 1m 32s · from a 66.6k view · engine 25%", or between jobs "Compaction:
    /// idle · starts at 65.5k · urgent at 110k · last #5 66.6k → 3.2k in 2m 05s,
    /// 12m ago". None before the first status.
    pub fn parts(&self, frame: u8) -> Option<Vec<Vec<(String, Tint)>>> {
        self.parts_at(frame, Instant::now())
    }

    fn parts_at(&self, frame: u8, now: Instant) -> Option<Vec<Vec<(String, Tint)>>> {
        const SPIN: [&str; 4] = ["◐", "◓", "◑", "◒"];
        let st = self.status.as_ref()?;
        let sep = || (" · ".to_string(), Tint::Muted);
        let mut groups: Vec<Vec<(String, Tint)>> = Vec::new();
        match &st.job {
            Some(j) => {
                let since = self
                    .seen
                    .map_or(0.0, |t| now.duration_since(t).as_secs_f64());
                let took = Duration::from_secs_f64(j.s + since);
                let what = match j.state.as_str() {
                    "COMPACTING" => "writing memory".to_string(),
                    "REBUILDING" => "reading the compacted conversation".to_string(),
                    "CATCHING_UP" => "catching up".to_string(),
                    other => other.to_lowercase().replace('_', " "),
                };
                let spin = SPIN[usize::from(frame) % 4];
                groups.push(vec![
                    (format!("{spin} Compaction #{} ", j.n), Tint::Muted),
                    (what, Tint::Fg),
                    (format!(" {}", clock(took)), Tint::Fg),
                ]);
                if j.memory_tokens_so_far > 0 {
                    groups.push(vec![
                        sep(),
                        (
                            format!("memory {} tokens", short(j.memory_tokens_so_far)),
                            Tint::Fg,
                        ),
                    ]);
                }
                if j.state == "COMPACTING"
                    && let Some(r) = self.rate()
                {
                    groups.push(vec![sep(), (format!("{r:.0} t/s"), Tint::Fg)]);
                }
                if j.view_tokens > 0 {
                    groups.push(vec![
                        sep(),
                        (format!("from a {} view", short(j.view_tokens)), Tint::Muted),
                    ]);
                }
                if st.share > 0.0 {
                    groups.push(vec![
                        sep(),
                        (format!("engine {:.0}%", st.share * 100.0), Tint::Muted),
                    ]);
                }
            }
            None => {
                groups.push(vec![
                    ("Compaction: ".to_string(), Tint::Muted),
                    ("idle".to_string(), Tint::Fg),
                ]);
                if st.start > 0 {
                    groups.push(vec![
                        sep(),
                        (format!("starts at {}", short(st.start)), Tint::Fg),
                    ]);
                }
                if st.urgent > 0 {
                    groups.push(vec![
                        sep(),
                        (format!("urgent at {}", short(st.urgent)), Tint::Muted),
                    ]);
                }
                if let Some(l) = &self.last {
                    let ago = clock(now.duration_since(l.at));
                    let text = match l.outcome {
                        Outcome::Done => format!(
                            "last #{} {} → {} memory in {}, {ago} ago",
                            l.n,
                            short(l.view),
                            short(l.memory),
                            clock(l.took)
                        ),
                        Outcome::Failed => {
                            format!("last #{} failed after {}, {ago} ago", l.n, clock(l.took))
                        }
                        Outcome::Cancelled => {
                            format!("last #{} cancelled after {}, {ago} ago", l.n, clock(l.took))
                        }
                        Outcome::Emergency => format!(
                            "last #{} made without the model after {}, {ago} ago",
                            l.n,
                            clock(l.took)
                        ),
                        Outcome::Ended => {
                            format!("last #{} ended after {}, {ago} ago", l.n, clock(l.took))
                        }
                    };
                    let tint = if matches!(l.outcome, Outcome::Failed | Outcome::Emergency) {
                        Tint::Denied
                    } else {
                        Tint::Muted
                    };
                    groups.push(vec![sep(), (text, tint)]);
                }
            }
        }
        let mut counts = format!("{} done", st.compactions);
        if st.failed > 0 {
            counts += &format!(", {} failed", st.failed);
        }
        if st.emergencies > 0 {
            counts += &format!(", {} without the model", st.emergencies);
        }
        groups.push(vec![sep(), (counts, Tint::Muted)]);
        Some(groups)
    }
}

/// What the chat is told when the server's counters show trouble.
fn warning(prev: &Status, st: &Status) -> Option<String> {
    let why = st
        .last_failure
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| format!(" ({w})"))
        .unwrap_or_default();
    if st.emergencies > prev.emergencies {
        return Some(format!(
            "The server's compaction failed{why}, so it compacted without the model: the oldest \
             part of the conversation is kept only roughly ({} such compaction{} so far).",
            st.emergencies,
            if st.emergencies == 1 { "" } else { "s" }
        ));
    }
    (st.failed > prev.failed).then(|| {
        format!(
            "The server's compaction failed{why} ({} failed so far). It keeps the conversation \
             as it is and tries again; chatus does not change it.",
            st.failed
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(g: &[Vec<(String, Tint)>]) -> String {
        g.iter().flatten().map(|(t, _)| t.as_str()).collect()
    }

    fn status(job: Option<(&str, f64, u64)>, done: u64) -> Status {
        Status {
            mode: "opt-in".into(),
            start: 65_536,
            urgent: 110_592,
            retain: 12_288,
            share: 0.25,
            records: 64,
            compactions: done,
            failed: 0,
            cancelled: 0,
            emergencies: 0,
            last_failure: None,
            job: job.map(|(state, s, mem)| Job {
                n: 5,
                state: state.into(),
                s,
                view_tokens: 66_562,
                memory_tokens_so_far: mem,
            }),
        }
    }

    #[test]
    fn the_live_status_parses() {
        let s: Status = serde_json::from_str(
            r#"{"mode":"opt-in","start":65536,"urgent":110592,"retain":12288,"share":0.25,"records":64,
                "compactions":4,"failed":0,"cancelled":0,"rewritten":191,
                "job":{"n":5,"state":"COMPACTING","s":91.6,"view_tokens":66562,"memory_tokens_so_far":3015}}"#,
        )
        .unwrap();
        assert_eq!(s.job.as_ref().unwrap().memory_tokens_so_far, 3015);
        let idle: Status = serde_json::from_str(r#"{"mode":"opt-in","started":false}"#).unwrap();
        assert_eq!(idle.job, None);
    }

    #[test]
    fn a_job_is_followed_and_then_said_how_it_went() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut v = SeamlessView::default();
        v.update_at(status(None, 4), at(0));
        {
            let l = text(&v.parts_at(0, at(0)).unwrap());
            assert!(
                l.starts_with("Compaction: idle · starts at 65.5k · urgent at 110k"),
                "{l}"
            );
        }
        v.update_at(status(Some(("COMPACTING", 90.0, 3_000)), 4), at(2));
        v.update_at(status(Some(("COMPACTING", 92.0, 3_060)), 4), at(4));
        v.update_at(status(Some(("COMPACTING", 94.0, 3_120)), 4), at(6));
        let line = text(&v.parts_at(0, at(7)).unwrap());
        assert!(
            line.starts_with("◐ Compaction #5 writing memory 1m 35s"),
            "{line}"
        );
        assert!(
            line.contains("memory 3.1k tokens · 30 t/s · from a 66.6k view · engine 25%"),
            "{line}"
        );
        v.update_at(status(Some(("REBUILDING", 110.0, 3_200)), 4), at(22));
        let line = text(&v.parts_at(0, at(22)).unwrap());
        assert!(
            line.contains("reading the compacted conversation 1m 50s"),
            "{line}"
        );
        assert!(!line.contains("t/s"), "{line}");
        v.update_at(status(None, 5), at(40));
        let line = text(&v.parts_at(0, at(100)).unwrap());
        assert!(
            line.contains("last #5 66.6k → 3.2k memory in 2m 08s, 1m 00s ago"),
            "{line}"
        );
        assert!(line.ends_with("5 done"), "{line}");
        assert!(!v.active());
    }

    #[test]
    fn a_failed_job_is_said_so() {
        let t0 = Instant::now();
        let mut v = SeamlessView::default();
        v.update_at(status(Some(("COMPACTING", 10.0, 100)), 4), t0);
        let mut s = status(None, 4);
        s.failed = 1;
        v.update_at(s, t0 + Duration::from_secs(2));
        assert_eq!(v.last.as_ref().unwrap().outcome, Outcome::Failed);
        let line = text(&v.parts_at(0, t0 + Duration::from_secs(2)).unwrap());
        assert!(
            line.contains("last #5 failed after 12s") && line.ends_with("4 done, 1 failed"),
            "{line}"
        );
    }

    #[test]
    fn failures_and_compactions_without_the_model_are_told_in_the_chat() {
        let t0 = Instant::now();
        let mut v = SeamlessView::default();
        assert_eq!(
            v.update_at(status(Some(("COMPACTING", 10.0, 100)), 4), t0),
            None
        );
        let mut s = status(Some(("COMPACTING", 1.0, 0)), 4);
        s.n_job(6);
        s.failed = 1;
        s.last_failure = Some("the memory lacks its sections (2 of 5, 26108 chars)".into());
        let w = v.update_at(s.clone(), t0 + Duration::from_secs(2)).unwrap();
        assert!(
            w.contains(
                "failed (the memory lacks its sections (2 of 5, 26108 chars)) (1 failed so far)"
            ),
            "{w}"
        );
        assert_eq!(
            v.update_at(s.clone(), t0 + Duration::from_secs(4)),
            None,
            "said once"
        );

        let mut e = status(None, 4);
        e.failed = 1;
        e.emergencies = 1;
        let w = v.update_at(e, t0 + Duration::from_secs(6)).unwrap();
        assert!(w.contains("compacted without the model"), "{w}");
        assert_eq!(v.last.as_ref().unwrap().outcome, Outcome::Emergency);
        let line = text(&v.parts_at(0, t0 + Duration::from_secs(6)).unwrap());
        assert!(
            line.contains("made without the model")
                && line.ends_with("1 failed, 1 without the model"),
            "{line}"
        );
    }

    #[test]
    fn a_server_without_the_new_counters_still_parses() {
        let s: Status =
            serde_json::from_str(r#"{"mode":"opt-in","compactions":3,"failed":1}"#).unwrap();
        assert_eq!((s.emergencies, s.last_failure), (0, None));
    }

    impl Status {
        fn n_job(&mut self, n: u64) {
            if let Some(j) = self.job.as_mut() {
                j.n = n;
            }
        }
    }
}
