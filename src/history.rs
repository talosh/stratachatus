//! Input history for the prompt line: Up/Down recall previously submitted
//! inputs (messages and slash commands), shell style.
//!
//! The text being typed when navigation starts is kept as a draft and comes
//! back when Down moves past the newest entry. Persisted as JSON lines (one
//! JSON string per entry) when a file is attached; App::new starts without one
//! so tests never touch the user's real history.

use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_ENTRIES: usize = 1000;

#[derive(Debug, Default)]
pub struct InputHistory {
    entries: Vec<String>,
    /// Index into `entries` while navigating; None = editing the draft.
    pos: Option<usize>,
    draft: String,
    file: Option<PathBuf>,
    max: usize,
}

impl InputHistory {
    pub fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            ..Self::default()
        }
    }

    /// Load from `path` (missing or unreadable file = empty history) and append
    /// new entries to it from now on.
    pub fn with_file(path: PathBuf, max: usize) -> Self {
        let mut h = Self::new(max);
        if let Ok(text) = std::fs::read_to_string(&path) {
            h.entries = text
                .lines()
                .filter_map(|l| serde_json::from_str::<String>(l).ok())
                .filter(|s| !s.trim().is_empty())
                .collect();
            let excess = h.entries.len().saturating_sub(h.max);
            if excess > 0 {
                h.entries.drain(..excess);
                // Compact the file so it does not grow without bound.
                let _ = Self::rewrite(&path, &h.entries);
            }
        }
        h.file = Some(path);
        h
    }

    #[allow(dead_code)] // tests and lib API
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Record a submitted input. Consecutive duplicates are stored once.
    /// Ends any navigation in progress.
    pub fn push(&mut self, input: &str) {
        self.pos = None;
        self.draft.clear();
        let input = input.trim_end();
        if input.is_empty() || self.entries.last().is_some_and(|l| l == input) {
            return;
        }
        self.entries.push(input.to_string());
        if self.entries.len() > self.max {
            self.entries.remove(0);
        }
        if let Some(ref path) = self.file {
            let _ = Self::append(path, input);
        }
    }

    /// Up: return the previous (older) entry, saving `current` as the draft
    /// when navigation starts. None when history is empty (input unchanged).
    pub fn prev(&mut self, current: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }
        let next = match self.pos {
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.pos = Some(next);
        Some(&self.entries[next])
    }

    /// Down: return the next (newer) entry, or the saved draft after the
    /// newest one. None when not navigating (input unchanged).
    pub fn newer(&mut self) -> Option<&str> {
        let i = self.pos?;
        if i + 1 < self.entries.len() {
            self.pos = Some(i + 1);
            Some(&self.entries[i + 1])
        } else {
            self.pos = None;
            Some(&self.draft)
        }
    }

    fn append(path: &Path, entry: &str) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(f, "{}", serde_json::to_string(entry).unwrap_or_default())
    }

    fn rewrite(path: &Path, entries: &[String]) -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        let mut out = String::new();
        for e in entries {
            out.push_str(&serde_json::to_string(e).unwrap_or_default());
            out.push('\n');
        }
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist(items: &[&str]) -> InputHistory {
        let mut h = InputHistory::new(100);
        for i in items {
            h.push(i);
        }
        h
    }

    #[test]
    fn empty_history_does_nothing() {
        let mut h = InputHistory::new(10);
        assert_eq!(h.prev("typing"), None);
        assert_eq!(h.newer(), None);
    }

    #[test]
    fn up_walks_back_and_stops_at_oldest() {
        let mut h = hist(&["one", "two", "three"]);
        assert_eq!(h.prev(""), Some("three"));
        assert_eq!(h.prev("three"), Some("two"));
        assert_eq!(h.prev("two"), Some("one"));
        assert_eq!(h.prev("one"), Some("one"));
    }

    #[test]
    fn down_returns_to_draft() {
        let mut h = hist(&["one", "two"]);
        assert_eq!(h.prev("half typed"), Some("two"));
        assert_eq!(h.prev("two"), Some("one"));
        assert_eq!(h.newer(), Some("two"));
        assert_eq!(h.newer(), Some("half typed"));
        assert_eq!(h.newer(), None);
    }

    #[test]
    fn push_skips_blank_and_consecutive_duplicates() {
        let h = hist(&["a", "a", "  ", "b", "a"]);
        assert_eq!(h.entries(), ["a", "b", "a"]);
    }

    #[test]
    fn push_resets_navigation() {
        let mut h = hist(&["one", "two"]);
        h.prev("");
        h.push("new");
        assert_eq!(h.prev(""), Some("new"));
    }

    #[test]
    fn max_entries_drops_oldest() {
        let mut h = InputHistory::new(2);
        for s in ["a", "b", "c"] {
            h.push(s);
        }
        assert_eq!(h.entries(), ["b", "c"]);
    }

    #[test]
    fn persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/history.jsonl");
        {
            let mut h = InputHistory::with_file(path.clone(), 100);
            h.push("first");
            h.push("multi\nline \"quoted\"");
        }
        let h = InputHistory::with_file(path, 100);
        assert_eq!(h.entries(), ["first", "multi\nline \"quoted\""]);
    }

    #[test]
    fn reload_trims_to_max_and_compacts_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        {
            let mut h = InputHistory::with_file(path.clone(), 100);
            for i in 0..10 {
                h.push(&format!("e{i}"));
            }
        }
        let h = InputHistory::with_file(path.clone(), 3);
        assert_eq!(h.entries(), ["e7", "e8", "e9"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);
    }
}
