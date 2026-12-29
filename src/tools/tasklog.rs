//! A project's background tasks, kept across sessions, so bg_status can
//! answer about any of them: what ran, when, why, how it went, and what it
//! printed.
//!
//! - `.chatus/handover/tasks.jsonl`: one JSON line each time a task starts
//!   or ends (the newest line for a task wins), compacted to the newest
//!   [`KEEP`] tasks when it grows.
//! - `<record>.log` next to each task's Markdown record: its output and
//!   progress reports as they came, up to [`LOG_MAX`].
//!
//! Like MCP's tasks (`tasks/list` with status and `statusMessage`) and
//! background job tools elsewhere (an id, metadata, listing, output kept in
//! a file instead of the context), but the result still comes back to the
//! model on its own: there is nothing to poll.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

pub const INDEX: &str = "tasks.jsonl";
/// The most a task's log keeps.
pub const LOG_MAX: u64 = 10 * 1024 * 1024;
/// Tasks the index keeps when it is compacted.
pub const KEEP: usize = 1000;
/// Compact the index past this size.
const COMPACT_AT: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Entry {
    /// The record's file name without `.md`: `2026-12-24_041200_claude-7`.
    pub id: String,
    pub label: String,
    pub tool: String,
    /// What it runs, shortened: the command, the prompt's start.
    pub what: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handover: Option<String>,
    /// running, completed, failed, cancelled
    pub status: String,
    pub started: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secs: Option<u64>,
    /// The agent stopped with a `## Questions` section.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub questions: bool,
    /// The result's start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// The continuous-operation cycle that started it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle: Option<u64>,
}

impl Entry {
    pub fn started_at(&self) -> Option<DateTime<Local>> {
        DateTime::parse_from_rfc3339(&self.started)
            .ok()
            .map(|t| t.with_timezone(&Local))
    }
}

pub fn index_path(project: &Path) -> PathBuf {
    project.join(crate::tools::handover::DIR).join(INDEX)
}

/// The log next to a record.
pub fn log_path(record: &Path) -> PathBuf {
    record.with_extension("log")
}

pub fn id_of(record: &Path) -> String {
    record
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Add a task's current state to the index.
pub fn save(project: &Path, e: &Entry) -> std::io::Result<()> {
    let path = index_path(project);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{}", serde_json::to_string(e).unwrap_or_default())?;
    if f.metadata().map(|m| m.len()).unwrap_or(0) > COMPACT_AT {
        compact(project)?;
    }
    Ok(())
}

/// Every task in the index, the newest state of each, oldest first. A
/// line that does not parse (a write cut short) is skipped.
pub fn load(project: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(index_path(project)) else {
        return Vec::new();
    };
    fold(&text)
}

fn fold(text: &str) -> Vec<Entry> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: std::collections::HashMap<String, Entry> = Default::default();
    for line in text.lines() {
        let Ok(e) = serde_json::from_str::<Entry>(line) else {
            continue;
        };
        if e.id.is_empty() {
            continue;
        }
        if !by_id.contains_key(&e.id) {
            order.push(e.id.clone());
        }
        by_id.insert(e.id.clone(), e);
    }
    let mut v: Vec<Entry> = order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();
    v.sort_by(|a, b| a.started.cmp(&b.started));
    v
}

/// Rewrite the index with the newest state of the newest [`KEEP`] tasks.
fn compact(project: &Path) -> std::io::Result<()> {
    let all = load(project);
    let keep = &all[all.len().saturating_sub(KEEP)..];
    let path = index_path(project);
    let tmp = path.with_extension("jsonl.tmp");
    let mut text = String::new();
    for e in keep {
        text.push_str(&serde_json::to_string(e).unwrap_or_default());
        text.push('\n');
    }
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

/// Append to a task's log, up to [`LOG_MAX`] (then once a note that the
/// rest is left out).
pub fn append_log(path: &Path, chunk: &str) -> std::io::Result<()> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len >= LOG_MAX {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if len + chunk.len() as u64 + 1 > LOG_MAX {
        writeln!(
            f,
            "[the log is full at {} MiB: the rest is left out]",
            LOG_MAX >> 20
        )?;
        return Ok(());
    }
    f.write_all(chunk.as_bytes())?;
    if !chunk.ends_with('\n') {
        f.write_all(b"\n")?;
    }
    Ok(())
}

/// What a list asks for.
#[derive(Debug, Default, Clone)]
pub struct Query {
    /// running, completed, failed, cancelled, finished (any but running),
    /// questions
    pub status: Option<String>,
    pub tag: Option<String>,
    /// Words that must all appear (any case) in the label, tool, command,
    /// tags, note or result.
    pub text: Option<String>,
    pub since: Option<Duration>,
}

impl Query {
    pub fn matches(&self, e: &Entry, now: DateTime<Local>) -> bool {
        if let Some(s) = &self.status {
            let ok = match s.as_str() {
                "finished" | "done" => e.status != "running",
                "questions" => e.questions,
                s => e.status == s,
            };
            if !ok {
                return false;
            }
        }
        if let Some(t) = &self.tag
            && !e.tags.iter().any(|x| x.eq_ignore_ascii_case(t))
        {
            return false;
        }
        if let Some(d) = self.since {
            let from = now - chrono::Duration::from_std(d).unwrap_or_default();
            if e.started_at().is_none_or(|s| s < from) {
                return false;
            }
        }
        if let Some(q) = &self.text {
            let hay = format!(
                "{} {} {} {} {} {}",
                e.label,
                e.tool,
                e.what,
                e.tags.join(" "),
                e.handover.as_deref().unwrap_or(""),
                e.result_head.as_deref().unwrap_or("")
            )
            .to_lowercase();
            if !q.to_lowercase().split_whitespace().all(|w| hay.contains(w)) {
                return false;
            }
        }
        true
    }
}

/// "90s", "15m", "6h", "3d", "2w" (a bare number is minutes).
pub fn parse_since(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().ok()?;
    let secs = match unit.trim() {
        "s" => n,
        "" | "m" | "min" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        "w" => n * 7 * 86400,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
}

/// One line of a list: "[claude-7] completed, asks questions · 12-24 04:12
/// · 25m 03s · mcp_agents_claude_task: Analyse S077… · #s077 #btc".
pub fn line(e: &Entry, status: &str) -> String {
    let when = e
        .started_at()
        .map(|t| t.format("%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let mut s = format!("[{}] {status}", e.label);
    if e.questions {
        s.push_str(", asks questions");
    }
    s.push_str(&format!(" · {when}"));
    if let Some(n) = e.secs {
        s.push_str(&format!(
            " · {}",
            crate::tools::handover::took(Duration::from_secs(n))
        ));
    }
    s.push_str(&format!(" · {}", e.what));
    for t in &e.tags {
        s.push_str(&format!(" #{t}"));
    }
    s
}

/// Lines of a log: matching `grep` (any case, with line numbers, up to
/// `limit`), from `offset` (1-based), or the last `limit`.
pub fn read_log(
    path: &Path,
    grep: Option<&str>,
    offset: Option<usize>,
    limit: usize,
) -> Option<(String, usize)> {
    let text = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let mut out = String::new();
    if let Some(g) = grep.map(str::to_lowercase) {
        let mut n = 0;
        for (i, l) in lines.iter().enumerate() {
            if l.to_lowercase().contains(&g) {
                n += 1;
                if n <= limit {
                    out.push_str(&format!("{:>6}: {l}\n", i + 1));
                }
            }
        }
        if n > limit {
            out.push_str(&format!("[{} more matches]\n", n - limit));
        }
        if n == 0 {
            out.push_str("[no line matches]\n");
        }
    } else {
        let from = match offset {
            Some(o) => o.saturating_sub(1).min(total),
            None => total.saturating_sub(limit),
        };
        let to = (from + limit).min(total);
        for (i, l) in lines[from..to].iter().enumerate() {
            out.push_str(&format!("{:>6}: {l}\n", from + i + 1));
        }
        if to < total {
            out.push_str(&format!(
                "[lines {}–{total} follow: offset {}]\n",
                to + 1,
                to + 1
            ));
        }
    }
    Some((out, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, status: &str, tags: &[&str]) -> Entry {
        Entry {
            id: id.into(),
            label: id.rsplit('_').next().unwrap().into(),
            tool: "shell".into(),
            what: "python3 scripts/s077.py".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            status: status.into(),
            started: Local::now().to_rfc3339(),
            ..Default::default()
        }
    }

    #[test]
    fn the_newest_state_of_each_task_wins_and_a_torn_line_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let at = |e: Entry, t: &str| Entry {
            started: t.into(),
            ..e
        };
        let a0 = "2026-12-24T04:00:00+00:00";
        save(
            d.path(),
            &at(entry("2026-12-24_040000_a", "running", &[]), a0),
        )
        .unwrap();
        let b = entry("2026-12-24_040100_b", "running", &["s077"]);
        save(d.path(), &at(b, "2026-12-24T04:01:00+00:00")).unwrap();
        let mut done = at(entry("2026-12-24_040000_a", "completed", &[]), a0);
        done.secs = Some(312);
        save(d.path(), &done).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(index_path(d.path()))
            .unwrap();
        writeln!(f, "{{\"id\":\"cut").unwrap();
        let all = load(d.path());
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].label.as_str(), all[0].status.as_str()),
            ("a", "completed")
        );
        assert_eq!(all[1].tags, ["s077"]);
    }

    #[test]
    fn a_query_filters_by_status_tag_words_and_age() {
        let now = Local::now();
        let mut e = entry("x_claude-7", "completed", &["S077"]);
        e.handover = Some("check the contingent spread on BTC-GBP".into());
        e.questions = true;
        let q = |e: &Entry, f: fn(&mut Query)| {
            let mut q = Query::default();
            f(&mut q);
            q.matches(e, now)
        };
        assert!(q(&e, |q| q.status = Some("finished".into())));
        assert!(q(&e, |q| q.status = Some("questions".into())));
        assert!(!q(&e, |q| q.status = Some("running".into())));
        assert!(q(&e, |q| q.tag = Some("s077".into())));
        assert!(!q(&e, |q| q.tag = Some("s078".into())));
        assert!(q(&e, |q| q.text = Some("btc-gbp SPREAD".into())));
        assert!(!q(&e, |q| q.text = Some("btc eth".into())));
        assert!(q(&e, |q| q.since = Some(Duration::from_secs(60))));
        e.started = (now - chrono::Duration::hours(3)).to_rfc3339();
        assert!(!q(&e, |q| q.since = Some(Duration::from_secs(3600))));
        assert_eq!(parse_since("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_since("6h"), Some(Duration::from_secs(6 * 3600)));
        assert_eq!(parse_since("2d"), Some(Duration::from_secs(2 * 86400)));
        assert_eq!(parse_since("15"), Some(Duration::from_secs(900)));
        assert_eq!(parse_since("soon"), None);
    }

    #[test]
    fn the_log_is_read_by_tail_offset_or_search() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.log");
        for i in 1..=10 {
            append_log(
                &p,
                &format!("line {i}{}", if i == 7 { " ERROR here" } else { "" }),
            )
            .unwrap();
        }
        let (tail, total) = read_log(&p, None, None, 3).unwrap();
        assert_eq!(total, 10);
        assert_eq!(tail, "     8: line 8\n     9: line 9\n    10: line 10\n");
        let (page, _) = read_log(&p, None, Some(2), 2).unwrap();
        assert_eq!(
            page,
            "     2: line 2\n     3: line 3\n[lines 4–10 follow: offset 4]\n"
        );
        let (hits, _) = read_log(&p, Some("error"), None, 5).unwrap();
        assert_eq!(hits, "     7: line 7 ERROR here\n");
        assert!(read_log(&d.path().join("none.log"), None, None, 3).is_none());
    }

    #[test]
    fn a_full_log_says_so_once() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.log");
        std::fs::write(&p, vec![b'x'; (LOG_MAX - 10) as usize]).unwrap();
        append_log(&p, "a longer line than ten bytes").unwrap();
        append_log(&p, "more").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("the log is full").count(), 1);
        assert!(!text.contains("more"));
    }

    #[test]
    fn the_index_keeps_the_newest_tasks_when_compacted() {
        let d = tempfile::tempdir().unwrap();
        let mut text = String::new();
        for i in 0..KEEP + 5 {
            let mut e = entry(&format!("2026-12-24_{i:06}_t{i}"), "completed", &[]);
            e.started = format!("2026-12-24T00:00:00.{i:06}+00:00");
            text.push_str(&serde_json::to_string(&e).unwrap());
            text.push('\n');
        }
        std::fs::create_dir_all(index_path(d.path()).parent().unwrap()).unwrap();
        std::fs::write(index_path(d.path()), text).unwrap();
        compact(d.path()).unwrap();
        let all = load(d.path());
        assert_eq!(all.len(), KEEP);
        assert_eq!(all[0].label, "t5");
    }
}
