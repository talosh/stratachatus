//! Scheduled messages from SCHEDULE.md.
//!
//! ```markdown
//! ## Morning check
//! - when: 0 9 * * 1-5
//! - mode: queue
//! - missed: once
//!
//! Check CI and summarise any failures.
//! ```
//!
//! Each `## heading` is one entry; the `- key: value` lines right under it
//! are settings; everything after them (to the next `##`) is the message.
//!
//! when    cron `min hour dom month dow` (local time; `*`, `a-b`, `a,b`,
//!         `*/n`, `a-b/n`, mon..sun, jan..dec; @hourly @daily @weekly
//!         @monthly), `every 30m` / `every 2h` / `every 1d`, `at 14:30`
//!         (daily), `at 2026-12-01 09:00` (once), or `continuous`: sent
//!         again whenever the model has finished (see `crate::autonomy`)
//! mode    queue (default): sent when the model is idle and the input line
//!         is empty. interrupt: sent at the next request boundary even while
//!         the model is working (after the current tool results), or at once
//!         when idle.
//! missed  skip (default) | once: a run missed while chatus was not
//!         running is sent once at startup.
//! enabled true (default) | false
//! pause   continuous only: time between cycles (default 0s: at once)
//! max     continuous only: cycles per hour (default 30; 0 = no limit)
//! wait    continuous only: the longest the model may put off the next cycle
//!         with next_cycle (1m to 12h). Without it next_cycle is not offered
//!         and each cycle follows the last after `pause`.
//! pick    cycle | random: the message is several variants separated by
//!         `---` lines (outside code fences), sent in turn (cycle) or from a
//!         shuffled deck: each once per round, a round never starting with
//!         the one just sent (random). Without it the text is one message,
//!         `---` lines included.
//! depth   pick: random only: up to this many variants in one message. Each
//!         time a random number from 1 to `depth` of them is dealt and
//!         joined (default 1).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};

pub const FILE_NAME: &str = "SCHEDULE.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Queue,
    Interrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missed {
    Skip,
    Once,
}

#[derive(Debug, Clone, PartialEq)]
pub enum When {
    Cron(Cron),
    Every(Duration),
    Daily(NaiveTime),
    Once(NaiveDateTime),
    /// After every completed turn: the continuous operation loop.
    Continuous,
}

pub const DEFAULT_PAUSE: Duration = Duration::ZERO;
/// next_cycle may put a cycle off by this much at most (`wait:`).
pub const MIN_WAIT: Duration = Duration::from_secs(60);
pub const MAX_WAIT: Duration = Duration::from_secs(12 * 3600);
pub const DEFAULT_MAX_PER_HOUR: u32 = 30;

/// How one of several message variants is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// No `pick:`: the text is one message.
    One,
    /// In turn: 1, 2, 3, 1, …
    Cycle,
    /// From a shuffled deck: each once per round.
    Random,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub when: When,
    /// As written, for /schedule.
    pub when_text: String,
    pub mode: Mode,
    pub missed: Missed,
    pub enabled: bool,
    /// The text to send: `bodies[variant]`.
    pub body: String,
    /// The variants (one without `pick:`).
    pub bodies: Vec<String>,
    pub pick: Pick,
    /// Which variants `body` is made of, in order (0-based).
    pub variants: Vec<usize>,
    /// Random: the most variants one message combines.
    pub depth: usize,
    pub source: PathBuf,
    /// Continuous: time between cycles.
    pub pause: Duration,
    /// Continuous: cycles per hour, 0 = no limit.
    pub max_per_hour: u32,
    /// Continuous: the longest next_cycle wait; None: next_cycle is off.
    pub wait: Option<Duration>,
}

impl Entry {
    /// Identity for state (last run): file + heading.
    pub fn key(&self) -> String {
        format!("{}#{}", self.source.display(), self.name)
    }

    pub fn continuous(&self) -> bool {
        self.when == When::Continuous
    }

    /// This entry with the variants `vs`, joined, as its text. Those that do
    /// not exist are left out; the first variant if none is left.
    pub fn with_variants(&self, vs: &[usize]) -> Entry {
        let mut e = self.clone();
        e.variants = vs
            .iter()
            .copied()
            .filter(|v| *v < self.bodies.len())
            .collect();
        if e.variants.is_empty() {
            e.variants.push(0);
        }
        let texts: Vec<&str> = e
            .variants
            .iter()
            .filter_map(|v| self.bodies.get(*v).map(String::as_str))
            .collect();
        e.body = texts.join("\n\n");
        e
    }

    /// "2/3" when there are several variants, "2+5+1/9" for combined ones.
    pub fn variant_label(&self) -> Option<String> {
        let nums: Vec<String> = self.variants.iter().map(|v| (v + 1).to_string()).collect();
        (self.bodies.len() > 1).then(|| format!("{}/{}", nums.join("+"), self.bodies.len()))
    }
}

/// Split a message into variants at `---` lines (three or more dashes and
/// nothing else) outside code fences. Variants are trimmed.
fn split_variants(body: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut in_code = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_code = !in_code;
        }
        if !in_code && t.len() >= 3 && t.bytes().all(|b| b == b'-') {
            out.push(String::new());
            continue;
        }
        let v = out.last_mut().expect("never empty");
        v.push_str(line);
        v.push('\n');
    }
    out.into_iter().map(|v| v.trim().to_string()).collect()
}

// --- cron ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Cron {
    minutes: Vec<bool>, // 0..60
    hours: Vec<bool>,   // 0..24
    dom: Vec<bool>,     // 1..=31 (index 0 unused)
    months: Vec<bool>,  // 1..=12
    dow: Vec<bool>,     // 0..7, 0 = Sunday
    dom_any: bool,
    dow_any: bool,
}

const DOW: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const MON: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn field(
    spec: &str,
    lo: u32,
    hi: u32,
    names: &[&str],
    name_base: u32,
) -> Result<Vec<bool>, String> {
    let mut set = vec![false; hi as usize + 1];
    let value = |s: &str| -> Result<u32, String> {
        if let Some(i) = names.iter().position(|n| s.eq_ignore_ascii_case(n)) {
            return Ok(i as u32 + name_base);
        }
        s.parse::<u32>()
            .map_err(|_| format!("'{s}' is not a number"))
    };
    for part in spec.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or(format!("bad step in '{part}'"))?,
            ),
            None => (part, 1),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let v = value(range)?;
            (v, if part.contains('/') { hi } else { v })
        };
        if a < lo || b > hi || a > b {
            return Err(format!("'{part}' is outside {lo}-{hi}"));
        }
        let mut v = a;
        while v <= b {
            set[v as usize] = true;
            v += step;
        }
    }
    Ok(set)
}

impl Cron {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = match spec.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            s => s,
        };
        let f: Vec<&str> = spec.split_whitespace().collect();
        if f.len() != 5 {
            return Err(format!(
                "cron needs 5 fields (minute hour day-of-month month day-of-week), got {}",
                f.len()
            ));
        }
        let mut dow = field(f[4], 0, 7, &DOW, 0)?;
        if dow[7] {
            dow[0] = true;
        }
        dow.truncate(7);
        Ok(Self {
            minutes: field(f[0], 0, 59, &[], 0)?,
            hours: field(f[1], 0, 23, &[], 0)?,
            dom: field(f[2], 1, 31, &[], 0)?,
            months: field(f[3], 1, 12, &MON, 1)?,
            dow,
            dom_any: f[2] == "*",
            dow_any: f[4] == "*",
        })
    }

    fn day_matches(&self, d: NaiveDate) -> bool {
        if !self.months[d.month() as usize] {
            return false;
        }
        let dom = self.dom[d.day() as usize];
        let dow = self.dow[d.weekday().num_days_from_sunday() as usize];
        // Standard cron: if both are restricted, either may match.
        match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        }
    }

    /// First matching minute strictly after `after`.
    pub fn next_after(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let start = (after + chrono::Duration::minutes(1))
            .with_second(0)?
            .with_nanosecond(0)?;
        let mut day = start.date();
        for _ in 0..(366 * 5) {
            if self.day_matches(day) {
                let (h0, m0) = if day == start.date() {
                    (start.hour(), start.minute())
                } else {
                    (0, 0)
                };
                for h in h0..24 {
                    if !self.hours[h as usize] {
                        continue;
                    }
                    let m_start = if h == h0 { m0 } else { 0 };
                    for m in m_start..60 {
                        if self.minutes[m as usize] {
                            return day.and_hms_opt(h, m, 0);
                        }
                    }
                }
            }
            day = day.succ_opt()?;
        }
        None
    }
}

// --- when ------------------------------------------------------------------

pub fn parse_when(s: &str) -> Result<When, String> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    if matches!(lower.as_str(), "continuous" | "continuously") {
        return Ok(When::Continuous);
    }
    if let Some(rest) = lower.strip_prefix("every ") {
        let rest = rest.trim();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let n: u64 = digits
            .parse()
            .map_err(|_| format!("'{t}': expected e.g. every 30m"))?;
        let unit = rest[digits.len()..].trim();
        let secs = match unit {
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86_400,
            _ => return Err(format!("'{t}': unit must be m, h or d")),
        };
        if n == 0 {
            return Err(format!("'{t}': interval must be > 0"));
        }
        return Ok(When::Every(Duration::from_secs(n * secs)));
    }
    if let Some(rest) = lower.strip_prefix("at ") {
        let rest = rest.trim();
        if let Ok(time) = NaiveTime::parse_from_str(rest, "%H:%M") {
            return Ok(When::Daily(time));
        }
        for fmt in ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
            if let Ok(dt) = NaiveDateTime::parse_from_str(rest, fmt) {
                return Ok(When::Once(dt));
            }
        }
        return Err(format!("'{t}': expected at HH:MM or at YYYY-MM-DD HH:MM"));
    }
    match lower.as_str() {
        "hourly" | "daily" | "weekly" | "monthly" => {
            return Cron::parse(&format!("@{lower}")).map(When::Cron);
        }
        _ => {}
    }
    Cron::parse(t).map(When::Cron)
}

/// `30s`, `2m`, `1h`, `90 sec`, `5 minutes`.
pub fn parse_span(s: &str) -> Result<Duration, String> {
    let t = s.trim().to_ascii_lowercase();
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("'{s}': expected e.g. 30s, 2m or 1h"))?;
    let secs = match t[digits.len()..].trim() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hour" | "hours" => 3600,
        _ => return Err(format!("'{s}': unit must be s, m or h")),
    };
    Ok(Duration::from_secs(n * secs))
}

/// `30`, `30/h`, `30 per hour`.
fn parse_per_hour(s: &str) -> Result<u32, String> {
    let t = s.trim().to_ascii_lowercase();
    let n = t
        .strip_suffix("per hour")
        .or_else(|| t.strip_suffix("/hour"))
        .or_else(|| t.strip_suffix("/h"))
        .unwrap_or(&t)
        .trim();
    n.parse()
        .map_err(|_| format!("max '{s}': expected e.g. 30 per hour"))
}

fn local(dt: NaiveDateTime) -> Option<DateTime<Local>> {
    // DST gaps: take the earliest valid instant.
    Local.from_local_datetime(&dt).earliest()
}

impl When {
    /// Next run strictly after `after`. `anchor` is the last run (or the
    /// time the schedule was loaded) for `every`.
    pub fn next_after(
        &self,
        after: DateTime<Local>,
        anchor: DateTime<Local>,
    ) -> Option<DateTime<Local>> {
        match self {
            When::Cron(c) => c.next_after(after.naive_local()).and_then(local),
            When::Daily(t) => {
                let today = after.date_naive().and_time(*t);
                let cand = if local(today)? > after {
                    today
                } else {
                    today + chrono::Duration::days(1)
                };
                local(cand)
            }
            When::Once(dt) => local(*dt).filter(|t| *t > after),
            When::Continuous => None,
            When::Every(d) => {
                let step = chrono::Duration::from_std(*d).ok()?;
                let mut t = anchor + step;
                if t <= after {
                    let behind = (after - anchor).num_seconds() / step.num_seconds().max(1);
                    t = anchor + step * (behind as i32 + 1);
                    while t <= after {
                        t += step;
                    }
                }
                Some(t)
            }
        }
    }
}

// --- file ------------------------------------------------------------------

/// Parse a SCHEDULE.md. Returns entries and human-readable errors.
pub fn parse(text: &str, source: &Path) -> (Vec<Entry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut in_code = false;
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        }
        if !in_code && let Some(h) = line.strip_prefix("## ") {
            blocks.push((h.trim().to_string(), Vec::new()));
        } else if let Some((_, body)) = blocks.last_mut() {
            body.push(line.to_string());
        }
    }
    let mut seen = HashSet::new();
    for (name, lines) in blocks {
        let mut settings: HashMap<String, String> = HashMap::new();
        let mut i = 0;
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        while i < lines.len() {
            let l = lines[i].trim();
            let Some(kv) = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")) else {
                break;
            };
            let Some((k, v)) = kv.split_once(':') else {
                break;
            };
            let k = k.trim().to_ascii_lowercase();
            if ![
                "when", "mode", "missed", "enabled", "pause", "max", "wait", "pick", "depth",
            ]
            .contains(&k.as_str())
            {
                break;
            }
            settings.insert(k, v.trim().trim_matches('`').to_string());
            i += 1;
        }
        let body = lines[i..].join("\n").trim().to_string();
        let ctx = |msg: String| format!("{} '{}': {msg}", source.display(), name);
        if !seen.insert(name.clone()) {
            errors.push(ctx("duplicate heading; only the first is used".into()));
            continue;
        }
        let Some(when_text) = settings.get("when").cloned() else {
            errors.push(ctx(
                "missing '- when: ...' right below the heading (every 30m, at 09:00, \
                 continuous, or five cron fields)"
                    .into(),
            ));
            continue;
        };
        let when = match parse_when(&when_text) {
            Ok(w) => w,
            Err(e) => {
                errors.push(ctx(e));
                continue;
            }
        };
        let mode = match settings
            .get("mode")
            .map(|m| m.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("queue") => Mode::Queue,
            Some("interrupt") | Some("immediate") => Mode::Interrupt,
            Some(o) => {
                errors.push(ctx(format!("mode '{o}' (use queue or interrupt)")));
                continue;
            }
        };
        let missed = match settings
            .get("missed")
            .map(|m| m.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("skip") => Missed::Skip,
            Some("once") | Some("catch-up") | Some("catchup") => Missed::Once,
            Some(o) => {
                errors.push(ctx(format!("missed '{o}' (use skip or once)")));
                continue;
            }
        };
        let enabled = !matches!(
            settings
                .get("enabled")
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("false") | Some("no") | Some("off")
        );
        if body.is_empty() {
            errors.push(ctx("no message text".into()));
            continue;
        }
        let pick = match settings
            .get("pick")
            .map(|p| p.to_ascii_lowercase())
            .as_deref()
        {
            None => Pick::One,
            Some("cycle" | "cyclic" | "in turn" | "in order" | "rotate") => Pick::Cycle,
            Some("random" | "shuffle") => Pick::Random,
            Some(o) => {
                errors.push(ctx(format!("pick '{o}' (use cycle or random)")));
                continue;
            }
        };
        let depth = match settings.get("depth").map(|d| d.parse::<usize>()) {
            None => 1,
            Some(Ok(d)) if d > 0 && pick == Pick::Random => d,
            Some(Ok(d)) if d > 0 => {
                errors.push(ctx("depth is for 'pick: random' only".into()));
                continue;
            }
            Some(_) => {
                errors.push(ctx(format!(
                    "depth '{}' (use a whole number from 1)",
                    settings["depth"]
                )));
                continue;
            }
        };
        let bodies = match pick {
            Pick::One => vec![body.clone()],
            _ => split_variants(&body),
        };
        if let Some(i) = bodies.iter().position(String::is_empty) {
            errors.push(ctx(format!(
                "variant {} of {} has no message text (variants are separated by --- lines)",
                i + 1,
                bodies.len()
            )));
            continue;
        }
        let continuous = when == When::Continuous;
        if !continuous
            && ["pause", "max", "wait"]
                .iter()
                .any(|k| settings.contains_key(*k))
        {
            errors.push(ctx(
                "pause, max and wait are for 'when: continuous' only".into()
            ));
            continue;
        }
        if continuous && mode == Mode::Interrupt {
            errors.push(ctx(
                "a continuous entry is sent when the model has finished; mode interrupt does not apply"
                    .into(),
            ));
            continue;
        }
        // Zero needs no unit.
        let pause = match settings.get("pause").map(|p| match p.trim() {
            "0" => Ok(Duration::ZERO),
            p => parse_span(p),
        }) {
            None => DEFAULT_PAUSE,
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                errors.push(ctx(format!("pause: {e}")));
                continue;
            }
        };
        let max_per_hour = match settings.get("max").map(|m| parse_per_hour(m)) {
            None => DEFAULT_MAX_PER_HOUR,
            Some(Ok(n)) => n,
            Some(Err(e)) => {
                errors.push(ctx(format!("max: {e}")));
                continue;
            }
        };
        let wait = match settings.get("wait").map(|w| parse_span(w)) {
            None => None,
            Some(Ok(w)) if (MIN_WAIT..=MAX_WAIT).contains(&w) => Some(w),
            Some(Ok(_)) => {
                errors.push(ctx(format!(
                    "wait '{}' (it must be from 1m to 12h)",
                    settings["wait"]
                )));
                continue;
            }
            Some(Err(e)) => {
                errors.push(ctx(format!("wait: {e}")));
                continue;
            }
        };
        entries.push(Entry {
            name,
            when,
            when_text,
            mode,
            missed,
            enabled,
            body: bodies[0].clone(),
            bodies,
            pick,
            variants: vec![0],
            depth,
            source: source.to_path_buf(),
            pause,
            max_per_hour,
            wait,
        });
    }
    (entries, errors)
}

// --- scheduler -------------------------------------------------------------

pub struct Scheduler {
    pub entries: Vec<Entry>,
    pub errors: Vec<String>,
    pub paused: bool,
    files: Vec<(PathBuf, Option<Stamp>)>,
    state_path: Option<PathBuf>,
    /// key -> last run (unix seconds)
    last: HashMap<String, i64>,
    /// key -> where its variants stand
    picks: HashMap<String, Picks>,
    /// key -> next run
    next: HashMap<String, DateTime<Local>>,
    loaded_at: DateTime<Local>,
}

/// Modification time and size: differs after an edit.
type Stamp = (SystemTime, u64);

/// Where an entry's variants stand, kept across restarts.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Picks {
    /// Cycle: the variant sent next.
    #[serde(default)]
    next: usize,
    /// Random: the variants still to come this round, in order.
    #[serde(default)]
    deck: Vec<usize>,
    /// The variant sent last.
    #[serde(default)]
    last: Option<usize>,
    /// Random: all variants of the last message (`last` is its last one).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<usize>,
}

/// The state file. Before variants it was the `last` map alone.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct State {
    #[serde(default)]
    last: HashMap<String, i64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    picks: HashMap<String, Picks>,
}

impl State {
    fn read(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str::<State>(&text)
            .ok()
            .filter(|s| !s.last.is_empty() || !s.picks.is_empty())
            .or_else(|| {
                serde_json::from_str::<HashMap<String, i64>>(&text)
                    .ok()
                    .map(|last| State {
                        last,
                        picks: HashMap::new(),
                    })
            })
            .unwrap_or_default()
    }
}

/// A random number below `n` (`n` > 0).
fn random_below(n: usize) -> usize {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        // Not for secrets: the clock will do.
        let t = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        b = (t.as_nanos() as u64).to_le_bytes();
    }
    (u64::from_le_bytes(b) % n as u64) as usize
}

/// A new round of `n` variants in random order.
fn shuffled(n: usize) -> Vec<usize> {
    let mut deck: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        deck.swap(i, random_below(i + 1));
    }
    deck
}

impl Picks {
    /// Deal `count` different ones of `n` variants, each once per round. While
    /// there are others, none that was in the message before.
    fn deal(&mut self, n: usize, count: usize) -> Vec<usize> {
        // An edit may have removed variants since the deck was dealt.
        self.deck.retain(|&i| i < n);
        let before: Vec<usize> = self.sent.drain(..).chain(self.last).collect();
        let mut dealt: Vec<usize> = Vec::new();
        while dealt.len() < count.min(n) {
            if self.deck.is_empty() {
                self.deck = shuffled(n);
            }
            let new = |i: &usize| !dealt.contains(i);
            let Some(at) = self
                .deck
                .iter()
                .position(|i| new(i) && !before.contains(i))
                .or_else(|| self.deck.iter().position(new))
            else {
                break;
            };
            dealt.push(self.deck.remove(at));
        }
        self.sent = dealt.clone();
        dealt
    }
}

fn stamp_of(p: &Path) -> Option<Stamp> {
    let m = p.metadata().ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn from_unix(s: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(s, 0).single()
}

impl Scheduler {
    pub fn load(files: Vec<PathBuf>, state_path: Option<PathBuf>, now: DateTime<Local>) -> Self {
        let state = state_path.as_deref().map(State::read).unwrap_or_default();
        let mut s = Self {
            entries: Vec::new(),
            errors: Vec::new(),
            paused: false,
            files: files.into_iter().map(|p| (p, None)).collect(),
            state_path,
            last: state.last,
            picks: state.picks,
            next: HashMap::new(),
            loaded_at: now,
        };
        s.reload(now, true);
        s
    }

    /// Re-read the files. `startup`: apply `missed: once` catch-up.
    fn reload(&mut self, now: DateTime<Local>, startup: bool) {
        self.entries.clear();
        self.errors.clear();
        for (path, stamp) in &mut self.files {
            *stamp = stamp_of(path);
            match std::fs::read_to_string(&*path) {
                Ok(text) => {
                    let (e, err) = parse(&text, path);
                    self.entries.extend(e);
                    self.errors.extend(err);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => self.errors.push(format!(
                    "{} cannot be read ({e}): its entries are off",
                    path.display()
                )),
            }
        }
        // One loop: a second enabled continuous entry is reported, not run.
        let mut first: Option<String> = None;
        let errors = &mut self.errors;
        self.entries.retain(|e| {
            if !(e.continuous() && e.enabled) {
                return true;
            }
            match &first {
                None => {
                    first = Some(e.name.clone());
                    true
                }
                Some(f) => {
                    errors.push(format!(
                        "{} '{}': only one continuous entry runs ('{f}' does)",
                        e.source.display(),
                        e.name
                    ));
                    false
                }
            }
        });
        let mut next = HashMap::new();
        for e in &self.entries {
            let key = e.key();
            let last = self.last.get(&key).and_then(|&t| from_unix(t));
            let anchor = last.unwrap_or(self.loaded_at);
            let catch_up = startup
                && e.missed == Missed::Once
                && last.is_some_and(|l| e.when.next_after(l, anchor).is_some_and(|t| t <= now));
            let t = if catch_up {
                Some(now)
            } else if !startup && let Some(&t) = self.next.get(&key) {
                // Unchanged entries keep their slot across reloads.
                Some(t)
            } else {
                e.when.next_after(now, anchor)
            };
            if let Some(t) = t {
                next.insert(key, t);
            }
        }
        self.next = next;
    }

    /// Reload when a file changed (or appeared/disappeared).
    pub fn reload_if_changed(&mut self, now: DateTime<Local>) -> bool {
        let changed = self.files.iter().any(|(p, stamp)| stamp_of(p) != *stamp);
        if changed {
            let before: HashMap<String, (String, bool)> = self
                .entries
                .iter()
                .map(|e| (e.key(), (e.when_text.clone(), e.enabled)))
                .collect();
            self.reload(now, false);
            // An entry whose `when` changed, or that was switched on, gets a
            // fresh next time (while off, its old one may have passed).
            for e in &self.entries {
                if before.get(&e.key()) != Some(&(e.when_text.clone(), e.enabled)) {
                    let anchor = self
                        .last
                        .get(&e.key())
                        .and_then(|&t| from_unix(t))
                        .unwrap_or(now);
                    match e.when.next_after(now, anchor) {
                        Some(t) => self.next.insert(e.key(), t),
                        None => self.next.remove(&e.key()),
                    };
                }
            }
        }
        changed
    }

    pub fn next_run(&self, e: &Entry) -> Option<DateTime<Local>> {
        self.next.get(&e.key()).copied()
    }

    pub fn last_run(&self, e: &Entry) -> Option<DateTime<Local>> {
        self.last.get(&e.key()).and_then(|&t| from_unix(t))
    }

    /// Entries due at `now` (each at most once, however many runs were
    /// missed since the last check); records them as run.
    pub fn take_due(&mut self, now: DateTime<Local>) -> Vec<Entry> {
        if self.paused {
            return Vec::new();
        }
        let due: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| e.enabled && self.next.get(&e.key()).is_some_and(|t| *t <= now))
            .cloned()
            .collect();
        for e in &due {
            self.mark_run(e, now);
        }
        due
    }

    /// Record a run (scheduled or by `/schedule run`) and plan the next.
    pub fn mark_run(&mut self, e: &Entry, now: DateTime<Local>) {
        let key = e.key();
        self.last.insert(key.clone(), now.timestamp());
        match e.when.next_after(now, now) {
            Some(t) => self.next.insert(key, t),
            None => self.next.remove(&key),
        };
        self.save();
    }

    /// The variant (or several, with `depth`) to send this time, as the
    /// entry's `pick` says; the returned copy carries it as its text. Advances and saves the state.
    pub fn pick(&mut self, e: &Entry) -> Entry {
        let n = e.bodies.len();
        if n <= 1 || e.pick == Pick::One {
            return e.with_variants(&[0]);
        }
        let p = self.picks.entry(e.key()).or_default();
        let vs = match e.pick {
            Pick::Cycle => {
                let v = p.next % n;
                p.next = (v + 1) % n;
                vec![v]
            }
            _ => p.deal(n, 1 + random_below(e.depth.clamp(1, n))),
        };
        p.last = vs.last().copied();
        self.save();
        e.with_variants(&vs)
    }

    /// Write the state. Another chatus (another project) shares the file:
    /// only this one's entries are replaced, the rest is kept as it is.
    fn save(&self) {
        let Some(p) = &self.state_path else { return };
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mine = |key: &str| {
            self.files.iter().any(|(f, _)| {
                key.strip_prefix(&*f.to_string_lossy())
                    .is_some_and(|rest| rest.starts_with('#'))
            })
        };
        let mut state = State::read(p);
        state.last.retain(|k, _| !mine(k));
        state.picks.retain(|k, _| !mine(k));
        state.last.extend(
            self.last
                .iter()
                .filter(|(k, _)| mine(k))
                .map(|(k, v)| (k.clone(), *v)),
        );
        state.picks.extend(
            self.picks
                .iter()
                .filter(|(k, _)| mine(k))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        if let Ok(j) = serde_json::to_string_pretty(&state) {
            // Whole or not at all: write aside, then rename over.
            let tmp = p.with_extension(format!("json.{}", std::process::id()));
            if std::fs::write(&tmp, j).is_ok() && std::fs::rename(&tmp, p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    pub fn files_display(&self) -> String {
        self.files
            .iter()
            .map(|(p, _)| {
                format!(
                    "{}{}",
                    p.display(),
                    if p.exists() { "" } else { " (not present)" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The enabled continuous entry, if any (paused or not).
    pub fn continuous(&self) -> Option<&Entry> {
        self.entries.iter().find(|e| e.continuous() && e.enabled)
    }

    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn l(s: &str) -> DateTime<Local> {
        local(dt(s)).unwrap()
    }

    #[test]
    fn cron_next() {
        let c = Cron::parse("0 9 * * 1-5").unwrap();
        // 2026-11-27 is a Friday.
        assert_eq!(
            c.next_after(dt("2026-11-27 08:59")),
            Some(dt("2026-11-27 09:00"))
        );
        assert_eq!(
            c.next_after(dt("2026-11-27 09:00")),
            Some(dt("2026-11-30 09:00")),
            "skips the weekend"
        );
        let c = Cron::parse("*/15 * * * *").unwrap();
        assert_eq!(
            c.next_after(dt("2026-11-27 10:07")),
            Some(dt("2026-11-27 10:15"))
        );
        assert_eq!(
            c.next_after(dt("2026-11-27 23:50")),
            Some(dt("2026-11-28 00:00"))
        );
        let c = Cron::parse("30 8 1,15 * *").unwrap();
        assert_eq!(
            c.next_after(dt("2026-11-27 00:00")),
            Some(dt("2026-12-01 08:30"))
        );
        let c = Cron::parse("0 0 29 2 *").unwrap();
        assert_eq!(
            c.next_after(dt("2026-03-01 00:00")),
            Some(dt("2028-02-29 00:00"))
        );
        let c = Cron::parse("0 12 * * sun").unwrap();
        assert_eq!(
            c.next_after(dt("2026-11-27 00:00")),
            Some(dt("2026-11-29 12:00"))
        );
        assert_eq!(Cron::parse("0 12 * * 7").unwrap(), c, "7 is Sunday too");
        // dom and dow both restricted: either matches.
        let c = Cron::parse("0 0 1 * mon").unwrap();
        assert_eq!(
            c.next_after(dt("2026-11-27 00:00")),
            Some(dt("2026-11-30 00:00"))
        );
        assert_eq!(
            Cron::parse("@hourly")
                .unwrap()
                .next_after(dt("2026-11-27 10:30")),
            Some(dt("2026-11-27 11:00"))
        );
    }

    #[test]
    fn cron_errors() {
        assert!(Cron::parse("* * *").is_err());
        assert!(Cron::parse("60 * * * *").is_err());
        assert!(Cron::parse("*/0 * * * *").is_err());
        assert!(Cron::parse("5-1 * * * *").is_err());
        assert!(Cron::parse("x * * * *").is_err());
    }

    #[test]
    fn shorthands() {
        assert_eq!(
            parse_when("every 30m").unwrap(),
            When::Every(Duration::from_secs(1800))
        );
        assert_eq!(
            parse_when("every 2 hours").unwrap(),
            When::Every(Duration::from_secs(7200))
        );
        assert_eq!(
            parse_when("at 14:30").unwrap(),
            When::Daily(NaiveTime::from_hms_opt(14, 30, 0).unwrap())
        );
        assert_eq!(
            parse_when("at 2026-12-01 09:00").unwrap(),
            When::Once(dt("2026-12-01 09:00"))
        );
        assert!(matches!(parse_when("daily").unwrap(), When::Cron(_)));
        assert!(parse_when("every 0m").is_err());
        assert!(parse_when("every 5s").is_err());
        assert!(parse_when("at noon").is_err());
    }

    #[test]
    fn when_next() {
        let now = l("2026-11-27 15:00");
        let daily = parse_when("at 14:30").unwrap();
        assert_eq!(daily.next_after(now, now), Some(l("2026-11-28 14:30")));
        assert_eq!(
            daily.next_after(l("2026-11-27 14:00"), now),
            Some(l("2026-11-27 14:30"))
        );
        let once = parse_when("at 2026-11-27 16:00").unwrap();
        assert_eq!(once.next_after(now, now), Some(l("2026-11-27 16:00")));
        assert_eq!(once.next_after(l("2026-11-27 17:00"), now), None);
        let every = parse_when("every 30m").unwrap();
        assert_eq!(every.next_after(now, now), Some(l("2026-11-27 15:30")));
        // Anchored to the last run, skipping slots already passed.
        assert_eq!(
            every.next_after(now, l("2026-11-27 13:10")),
            Some(l("2026-11-27 15:10"))
        );
    }

    const FILE: &str = "# My schedule\n\nIntro text is ignored.\n\n\
## Morning check\n- when: 0 9 * * 1-5\n- mode: queue\n- missed: once\n\nCheck CI and summarise failures.\n\nSecond paragraph.\n\n\
## Ping\n- when: every 30m\n- mode: interrupt\n\nAre you still on track?\n\n```\n## not a heading inside code\n```\n\n\
## Off\n- when: hourly\n- enabled: false\n\nnot sent\n\n\
## Broken\n- when: 99 * * * *\n\nx\n\n\
## Silent\n- when: every 5m\n\n\
## Morning check\n- when: hourly\n\ndup\n";

    #[test]
    fn parses_file() {
        let (e, err) = parse(FILE, Path::new("/p/SCHEDULE.md"));
        let names: Vec<&str> = e.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["Morning check", "Ping", "Off"]);
        assert_eq!(
            e[0].body,
            "Check CI and summarise failures.\n\nSecond paragraph."
        );
        assert_eq!((e[0].mode, e[0].missed), (Mode::Queue, Missed::Once));
        assert_eq!(e[1].mode, Mode::Interrupt);
        assert!(!e[2].enabled);
        assert_eq!(err.len(), 3, "{err:?}");
        assert!(err[0].contains("'Broken'") && err[0].contains("outside"));
        assert!(
            err[1].contains("'Silent'") && err[1].contains("no message text"),
            "{err:?}"
        );
        assert!(
            e[1].body.contains("## not a heading inside code"),
            "headings in code blocks stay in the body"
        );
        assert!(err[2].contains("duplicate"));
    }

    #[test]
    fn continuous_entries() {
        let text = "## Loop\n- when: continuous\n- pause: 2m\n- max: 12 per hour\n- wait: 15m\n\nGo on.\n\n\
## Plain\n- when: continuously\n\nAgain.\n\n\
## Fast\n- when: continuous\n- pause: fast\n\nx\n\n\
## Pushy\n- when: continuous\n- mode: interrupt\n\nx\n\n\
## Hourly\n- when: every 1h\n- pause: 1m\n\nx\n\n\
## Long\n- when: continuous\n- wait: 1d\n\nx\n\n\
## Short\n- when: continuous\n- wait: 30s\n\nx\n";
        let (e, err) = parse(text, Path::new("/p/SCHEDULE.md"));
        assert_eq!(e.len(), 2, "{err:?}");
        assert!(e[0].continuous());
        assert_eq!(e[0].pause, Duration::from_secs(120));
        assert_eq!(e[0].max_per_hour, 12);
        assert_eq!(e[0].body, "Go on.");
        assert_eq!((e[1].pause, e[1].max_per_hour), (DEFAULT_PAUSE, 30));
        assert_eq!(e[0].wait, Some(Duration::from_secs(900)));
        assert_eq!(e[1].wait, None, "no wait: next_cycle is off");
        assert!(
            err[3].contains("'Long'") && err[3].contains("unit"),
            "{err:?}"
        );
        assert!(
            err[4].contains("'Short'") && err[4].contains("1m to 12h"),
            "{err:?}"
        );
        assert!(err[0].contains("'Fast'"), "{err:?}");
        for zero in ["0", "0s"] {
            let text = format!("## Now\n- when: continuous\n- pause: {zero}\n\nx\n");
            assert_eq!(parse(&text, Path::new("/p")).0[0].pause, Duration::ZERO);
        }
        assert!(err[1].contains("'Pushy'") && err[1].contains("interrupt"));
        assert!(err[2].contains("'Hourly'") && err[2].contains("are for 'when: continuous' only"));
        assert_eq!(parse_per_hour("20/h"), Ok(20));
        assert_eq!(parse_per_hour("0"), Ok(0));
        assert!(parse_per_hour("lots").is_err());
        assert_eq!(parse_span("90 sec"), Ok(Duration::from_secs(90)));
        assert!(parse_span("2d").is_err());
        // Never due by the clock: the app starts it after a reply.
        let now = Local::now();
        assert_eq!(When::Continuous.next_after(now, now), None);
    }

    #[test]
    fn only_one_continuous_entry_runs() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("global.md");
        let b = d.path().join(FILE_NAME);
        std::fs::write(&a, "## A\n- when: continuous\n\na\n").unwrap();
        std::fs::write(
            &b,
            "## Off\n- when: continuous\n- enabled: false\n\nx\n\n## B\n- when: continuous\n\nb\n",
        )
        .unwrap();
        let mut s = Scheduler::load(vec![a, b], None, Local::now());
        assert_eq!(s.continuous().unwrap().name, "A");
        assert!(s.find("Off").is_some(), "a disabled one is listed");
        assert!(s.find("B").is_none());
        assert!(s.errors[0].contains("only one continuous entry runs ('A' does)"));
        assert!(
            s.take_due(Local::now() + chrono::Duration::days(1))
                .is_empty()
        );
    }

    #[test]
    fn scheduler_due_state_and_catch_up() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        let state = dir.path().join("state.json");
        std::fs::write(&file, "## Ping\n- when: every 30m\n\nping\n\n## Daily\n- when: at 09:00\n- missed: once\n\nreport\n").unwrap();
        let t0 = l("2026-11-27 08:00");
        let mut s = Scheduler::load(vec![file.clone()], Some(state.clone()), t0);
        assert!(s.errors.is_empty());
        assert!(s.take_due(t0).is_empty());
        let due: Vec<String> = s
            .take_due(l("2026-11-27 08:31"))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(due, ["Ping"]);
        assert!(
            s.take_due(l("2026-11-27 08:32")).is_empty(),
            "not again until 09:01"
        );
        let due: Vec<String> = s
            .take_due(l("2026-11-27 09:05"))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(due, ["Ping", "Daily"]);
        // Restart two days later: Daily (missed: once) fires once, Ping (skip) does not.
        let later = l("2026-11-29 12:00");
        let mut s2 = Scheduler::load(vec![file.clone()], Some(state.clone()), later);
        let due: Vec<String> = s2.take_due(later).into_iter().map(|e| e.name).collect();
        assert_eq!(due, ["Daily"]);
        assert_eq!(
            s2.next_run(s2.find("daily").unwrap()),
            Some(l("2026-11-30 09:00"))
        );
        // Paused: nothing.
        s2.paused = true;
        assert!(s2.take_due(l("2026-11-30 10:00")).is_empty());
    }

    #[test]
    fn reload_keeps_slots_and_picks_up_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        std::fs::write(&file, "## A\n- when: every 30m\n\na\n").unwrap();
        let t0 = l("2026-11-27 08:00");
        let mut s = Scheduler::load(vec![file.clone()], None, t0);
        assert_eq!(
            s.next_run(&s.entries[0].clone()),
            Some(l("2026-11-27 08:30"))
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &file,
            "## A\n- when: every 30m\n\na2\n\n## B\n- when: at 10:00\n\nb\n",
        )
        .unwrap();
        // Make sure the mtime differs even on coarse filesystems.
        let newer = SystemTime::now() + Duration::from_secs(2);
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(newer).unwrap();
        assert!(s.reload_if_changed(l("2026-11-27 08:10")));
        assert_eq!(s.entries.len(), 2);
        assert_eq!(s.find("a").unwrap().body, "a2");
        assert_eq!(
            s.next_run(&s.find("a").unwrap().clone()),
            Some(l("2026-11-27 08:30")),
            "slot kept"
        );
        assert_eq!(
            s.next_run(&s.find("b").unwrap().clone()),
            Some(l("2026-11-27 10:00"))
        );
        assert!(!s.reload_if_changed(l("2026-11-27 08:11")));
    }

    #[test]
    fn switching_an_entry_on_does_not_fire_a_run_it_slept_through() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join(FILE_NAME);
        let write = |on: bool| {
            let text = format!("## a\n- when: every 1h\n- enabled: {on}\n\nhi\n");
            std::fs::write(&file, text).unwrap();
        };
        write(false);
        let start = Local::now();
        let mut s = Scheduler::load(vec![file.clone()], None, start);
        let later = start + chrono::Duration::minutes(90);
        assert!(s.take_due(later).is_empty());
        write(true);
        assert!(s.reload_if_changed(later));
        assert!(s.take_due(later).is_empty());
        let much_later = later + chrono::Duration::minutes(61);
        assert_eq!(s.take_due(much_later).len(), 1);
    }

    const VARIANTS: &str = "## Watch\n- when: every 1h\n- pick: random\n\nLook at prices.\n\n---\n\n\
Review a trade.\n```\n---\nnot a separator in code\n```\n\n----\n\nDelegate research.\n\n\
## Plain\n- when: every 2h\n\nOne message\n---\nwith a rule in it.\n\n\
## Turns\n- when: every 3h\n- pick: cycle\n\na\n---\nb\n---\nc\n\n\
## Hole\n- when: every 1h\n- pick: random\n\na\n---\n---\nc\n\n\
## Odd\n- when: every 1h\n- pick: sometimes\n\na\n";

    #[test]
    fn variants_are_split_at_rules_only_with_pick() {
        let (e, err) = parse(VARIANTS, Path::new("/p/SCHEDULE.md"));
        let names: Vec<_> = e.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Watch", "Plain", "Turns"]);
        assert_eq!(e[0].pick, Pick::Random);
        assert_eq!(e[0].bodies.len(), 3);
        assert_eq!(e[0].bodies[0], "Look at prices.");
        assert!(e[0].bodies[1].contains("not a separator in code"));
        assert_eq!(e[0].bodies[2], "Delegate research.");
        assert_eq!(e[0].body, e[0].bodies[0]);
        // Without pick: one message, the rule included, as before.
        assert_eq!(e[1].pick, Pick::One);
        assert_eq!(e[1].bodies, ["One message\n---\nwith a rule in it."]);
        assert_eq!(e[1].variant_label(), None);
        assert_eq!(
            e[2].with_variants(&[1]).variant_label().as_deref(),
            Some("2/3")
        );
        assert_eq!(err.len(), 2, "{err:?}");
        assert!(err[0].contains("'Hole'") && err[0].contains("variant 2 of 3"));
        assert!(err[1].contains("pick 'sometimes'"));
    }

    fn scheduler_with(text: &str, state: &Path) -> (tempfile::TempDir, Scheduler) {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join(FILE_NAME);
        std::fs::write(&file, text).unwrap();
        let s = Scheduler::load(vec![file], Some(state.to_path_buf()), Local::now());
        (d, s)
    }

    #[test]
    fn cycle_goes_in_turn_and_carries_on_after_a_restart() {
        let st = tempfile::tempdir().unwrap();
        let state = st.path().join("state.json");
        let text = "## T\n- when: every 1h\n- pick: cycle\n\na\n---\nb\n---\nc\n";
        let (d, mut s) = scheduler_with(text, &state);
        let e = s.entries[0].clone();
        let sent: Vec<_> = (0..4).map(|_| s.pick(&e).body).collect();
        assert_eq!(sent, ["a", "b", "c", "a"]);
        // A new chatus with the same files and state goes on with b.
        let mut s = Scheduler::load(
            s.files.iter().map(|(p, _)| p.clone()).collect(),
            Some(state),
            Local::now(),
        );
        assert_eq!(s.pick(&e).body, "b");
        drop(d);
    }

    #[test]
    fn random_deals_each_variant_once_a_round_never_twice_in_a_row() {
        let st = tempfile::tempdir().unwrap();
        let text = "## R\n- when: every 1h\n- pick: random\n\na\n---\nb\n---\nc\n---\nd\n";
        let (_d, mut s) = scheduler_with(text, &st.path().join("state.json"));
        let e = s.entries[0].clone();
        let mut last = None;
        let mut firsts = HashSet::new();
        for _ in 0..50 {
            let mut round: Vec<usize> = (0..4).map(|_| s.pick(&e).variants[0]).collect();
            assert_ne!(Some(round[0]), last, "a round starts with what just ran");
            firsts.insert(round[0]);
            last = round.last().copied();
            round.sort_unstable();
            assert_eq!(round, [0, 1, 2, 3]);
        }
        assert!(firsts.len() > 1, "the order is shuffled");
        // Two variants: alternates, and an edit down to one still works.
        let d = tempfile::tempdir().unwrap();
        let (_d2, mut s) = scheduler_with(
            "## R\n- when: every 1h\n- pick: random\n\na\n---\nb\n",
            &d.path().join("s.json"),
        );
        let e = s.entries[0].clone();
        let seq: Vec<_> = (0..6).map(|_| s.pick(&e).variants[0]).collect();
        assert!(seq.windows(2).all(|w| w[0] != w[1]), "{seq:?}");
        let mut one = e.clone();
        one.bodies.truncate(1);
        assert_eq!(s.pick(&one).body, "a");
    }

    #[test]
    fn depth_combines_a_random_number_of_variants() {
        let st = tempfile::tempdir().unwrap();
        let state = st.path().join("state.json");
        let text = "## R\n- when: continuous\n- pick: random\n- depth: 3\n\n\
                    a\n---\nb\n---\nc\n---\nd\n---\ne\n---\nf\n---\ng\n---\nh\n";
        let (_d, mut s) = scheduler_with(text, &state);
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let e = s.entries[0].clone();
        assert_eq!((e.depth, e.bodies.len()), (3, 8));
        let (mut sizes, mut times) = ([0; 4], [0i32; 8]);
        let mut before = Vec::new();
        for _ in 0..600 {
            let m = s.pick(&e);
            let texts: Vec<_> = m.variants.iter().map(|v| e.bodies[*v].clone()).collect();
            assert_eq!(m.body, texts.join("\n\n"));
            let mut set = m.variants.clone();
            set.sort_unstable();
            set.dedup();
            assert_eq!(set.len(), m.variants.len(), "none twice in a message");
            assert!(!set.iter().any(|v| before.contains(v)), "nor in the next");
            sizes[set.len()] += 1;
            set.iter().for_each(|v| times[*v] += 1);
            let (min, max) = (times.iter().min().unwrap(), times.iter().max().unwrap());
            assert!(max - min <= 1, "each once per round: {times:?}");
            before = set;
        }
        assert!(sizes[1..].iter().all(|n| *n > 120), "{sizes:?}");
        assert_eq!(
            e.with_variants(&[1, 4, 0]).variant_label().as_deref(),
            Some("2+5+1/8")
        );
        // More than there are: all of them at most.
        let (mut few, d2) = (e.clone(), tempfile::tempdir().unwrap());
        few.bodies.truncate(2);
        few.depth = 9;
        let (_d, mut s) = scheduler_with(text, &d2.path().join("s.json"));
        let most = (0..60).map(|_| s.pick(&few).variants.len()).max();
        assert_eq!(most, Some(2));
    }

    #[test]
    fn depth_needs_random_and_a_number() {
        let entry = |set: &str| {
            let text = format!("## R\n- when: every 1h\n{set}\n\na\n---\nb\n");
            parse(&text, Path::new("/p/SCHEDULE.md"))
        };
        for (set, why) in [
            ("- depth: 2", "'pick: random' only"),
            ("- pick: cycle\n- depth: 2", "'pick: random' only"),
            ("- pick: random\n- depth: 0", "depth '0'"),
            ("- pick: random\n- depth: deep", "depth 'deep'"),
        ] {
            let (e, err) = entry(set);
            assert!(
                e.is_empty() && err.len() == 1 && err[0].contains(why),
                "{err:?}"
            );
        }
        assert_eq!(entry("- pick: random").0[0].depth, 1);
    }

    #[test]
    fn state_file_keeps_old_runs_and_other_projects() {
        let st = tempfile::tempdir().unwrap();
        let state = st.path().join("state.json");
        // The format before variants: the last-run map alone.
        std::fs::write(&state, r#"{"/elsewhere/SCHEDULE.md#X": 1797000000}"#).unwrap();
        let text = "## T\n- when: every 1h\n- pick: cycle\n\na\n---\nb\n";
        let (_d, mut s) = scheduler_with(text, &state);
        let e = s.entries[0].clone();
        s.mark_run(&e, Local::now());
        assert_eq!(s.pick(&e).body, "a");
        let saved = State::read(&state);
        assert_eq!(
            saved.last.get("/elsewhere/SCHEDULE.md#X"),
            Some(&1797000000)
        );
        assert!(saved.last.contains_key(&e.key()));
        assert_eq!(saved.picks[&e.key()].next, 1);
        // Another chatus wrote meanwhile: its entries survive this save.
        let mut other = State::read(&state);
        other.last.insert("/other/SCHEDULE.md#Y".into(), 5);
        std::fs::write(&state, serde_json::to_string(&other).unwrap()).unwrap();
        assert_eq!(s.pick(&e).body, "b");
        let saved = State::read(&state);
        assert_eq!(saved.last.get("/other/SCHEDULE.md#Y"), Some(&5));
        assert_eq!(saved.picks[&e.key()].next, 0);
    }
}
