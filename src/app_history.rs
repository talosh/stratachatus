//! Keeping a chat that runs for months the same size: entries past
//! `[history] scrollback` and the compression ledger's spent provenance go
//! to the transcript log (see `crate::transcript`), and once a day old log
//! files, saved tool outputs and research files are cleaned up.

use std::time::{Duration, Instant};

use crate::app::{App, ChatEntry};

const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(24 * 3600);

/// The least new conversation worth a memory extraction.
const CHECKPOINT_MIN_CHARS: usize = 4000;
/// Longest a memory extraction during the session may take.
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(600);
/// After an extraction gave way to a turn: when it tries again.
const CHECKPOINT_RETRY: Duration = Duration::from_secs(20 * 60);

impl App {
    /// Run after every batch of events, before the chat is saved.
    pub fn keep_bounded(&mut self) {
        self.trim_scrollback();
        self.prune_ledger();
        self.maybe_housekeeping();
    }

    /// Where the transcript log is, as the screen says it.
    pub fn transcript_hint(&self) -> String {
        match &self.transcript {
            Some(t) => format!("zstdcat {}/*.zst", t.dir().display()),
            None => "not kept: [history] log = false".into(),
        }
    }

    /// /history: what is kept where.
    pub fn history_report(&self) -> String {
        let h = &self.config.history;
        let screen = if h.scrollback == 0 {
            format!(
                "{} entries (all kept: [history] scrollback = 0)",
                self.messages.len()
            )
        } else {
            format!(
                "{} entries, the last {} kept; {} moved to the transcript log so far",
                self.messages.len(),
                h.scrollback,
                self.scrollback_dropped
            )
        };
        let log = match &self.transcript {
            Some(t) => format!(
                "{}\n  read with: zstdcat FILE | jq · a new file every {} MiB · deleted after {} \
                 · at most {}",
                t.describe(),
                h.log_rotate_mb,
                match h.log_keep_days {
                    0 => "no age limit".to_string(),
                    d => format!("{d} days"),
                },
                match h.log_max_mb {
                    0 => "no size limit".to_string(),
                    m => format!("{m} MiB"),
                }
            ),
            None => "not kept ([history] log = false)".into(),
        };
        let saved = match self
            .chat_store
            .as_ref()
            .and_then(|s| Some((s.chat_id()?, s.sizes())))
        {
            None => "not saved yet".into(),
            Some((id, Some((disk, plain)))) if plain > 0 => format!(
                "{id} ({:.1} MiB on disk, conversation {:.1} MiB uncompressed; closed chats: \
                 {} kept, {} days, {})",
                disk as f64 / 1048576.0,
                plain as f64 / 1048576.0,
                h.chats_keep,
                h.chats_keep_days,
                match h.chats_max_mb {
                    0 => "no size limit".to_string(),
                    m => format!("{m} MiB"),
                }
            ),
            Some((id, _)) => id,
        };
        let m = &self.config.memory;
        let memory = match &self.memory {
            None => "off".to_string(),
            Some(_) => format!(
                "passages kept {}, unused memories kept {}; {} backups every {}h in {}",
                match m.archive_keep_days {
                    0 => "forever".to_string(),
                    d => format!("{d} days"),
                },
                match m.memory_keep_days {
                    0 => "forever".to_string(),
                    d => format!("{d} days"),
                },
                m.backup_keep,
                m.backup_every_hours,
                crate::transcript::Transcript::default_root()
                    .map(|r| r.join("backups").display().to_string())
                    .unwrap_or_default()
            ),
        };
        format!(
            "History\n  screen: {screen}\n  saved chat: {saved}\n  compression ledger: {} \
             records, {} archived messages\n  transcript log: {log}\n  memory: {memory}\n  \
             caches: files older than {} days are deleted",
            self.ledger.records.len(),
            self.ledger.archive.len(),
            h.cache_keep_days
        )
    }

    fn chat_id(&self) -> String {
        self.chat_store
            .as_ref()
            .and_then(|s| s.chat_id())
            .unwrap_or_else(|| "unsaved".into())
    }

    /// Append to the transcript log. False if it could not be written (said
    /// once); true also when no log is kept.
    fn append_transcript(&mut self, kind: &str, items: Vec<serde_json::Value>) -> bool {
        let chat = self.chat_id();
        let Some(t) = self.transcript.as_mut() else {
            return true;
        };
        match t.append(&chat, kind, items) {
            Ok(()) => {
                self.transcript_failed = false;
                true
            }
            Err(e) => {
                if !self.transcript_failed {
                    self.transcript_failed = true;
                    self.messages.push(ChatEntry::System(format!(
                        "The transcript log in {} could not be written ({e}): older entries stay on \
                         screen until it can, up to twice [history] scrollback.",
                        self.transcript
                            .as_ref()
                            .map_or_else(String::new, |t| t.dir().display().to_string())
                    )));
                }
                false
            }
        }
    }

    /// Keep the screen to `[history] scrollback` entries, moving older ones
    /// to the transcript log. It trims in steps of a tenth, so it runs
    /// rarely, and waits while you are scrolled back, up to twice the limit.
    pub fn trim_scrollback(&mut self) {
        let keep = self.config.history.scrollback;
        if keep == 0 {
            return;
        }
        let n = self.messages.len();
        let over_twice = n >= keep.saturating_mul(2);
        if n <= keep + (keep / 10).max(1) || (self.scroll_top.is_some() && !over_twice) {
            return;
        }
        let cut = n - keep;
        let items: Vec<serde_json::Value> = self.messages[..cut]
            .iter()
            .map(|e| serde_json::to_value(e).unwrap_or_default())
            .collect();
        if !self.append_transcript("entry", items) && !over_twice {
            return;
        }
        self.messages.drain(..cut);
        self.scrollback_dropped += cut as u64;
    }

    /// Let the ledger drop what only provenance needs, into the log.
    pub fn prune_ledger(&mut self) {
        if self.ledger_pruned_at == Some(self.ledger.revision) {
            return;
        }
        let gone = self.ledger.prune();
        if !gone.is_empty() {
            self.append_transcript("ledger", gone);
        }
        self.ledger_pruned_at = Some(self.ledger.revision);
    }

    /// Once a day (and at the start): delete transcript files past their
    /// age or size limit, and cached files older than `cache_keep_days`;
    /// cut chatus's own log files back. The file work runs on a thread.
    fn maybe_housekeeping(&mut self) {
        if self
            .last_housekeeping
            .is_some_and(|t| t.elapsed() < HOUSEKEEPING_EVERY)
        {
            return;
        }
        self.last_housekeeping = Some(Instant::now());
        if let Some(t) = &self.transcript {
            t.purge();
        }
        let mut dirs = Vec::new();
        dirs.extend(self.tool_output_dir.clone());
        dirs.extend(dirs::cache_dir().map(|d| d.join("chatus/research")));
        dirs.push(crate::api::media::media_dir());
        let keep_days = self.config.history.cache_keep_days;
        let logs = crate::transcript::chatus_logs();
        std::thread::spawn(move || crate::transcript::housekeeping(&dirs, &logs, keep_days));
        self.memory_upkeep();
    }

    /// Save memories from what was said since the last extraction, every
    /// `memory.extract_every_minutes`. A model call, so only while nothing
    /// else runs: a turn, compaction or warm-up stops it (`preempt_maintenance`)
    /// and a continuous cycle waits for it as for compression.
    pub fn maybe_memory_checkpoint(&mut self) {
        let every = self.config.memory.extract_every_minutes;
        let (Some(svc), Some(sid)) = (self.memory.clone(), self.memory_session_id) else {
            return;
        };
        if every == 0
            || self.memory_checkpoint.is_some()
            || Instant::now() < self.next_checkpoint
            || self.should_quit
            || !self.idle()
            || self.compaction.is_some()
            || self.warming
            || self.subagents_pending > 0
            || self.btw.as_ref().is_some_and(|b| !b.finished())
            || self.clear_task.as_ref().is_some_and(|t| !t.is_finished())
        {
            return;
        }
        let api = self.api_client.clone();
        let model = self.active_model.clone();
        let tx = self.event_tx.clone();
        self.memory_checkpoint = Some(tokio::spawn(async move {
            let result = match tokio::time::timeout(
                CHECKPOINT_TIMEOUT,
                svc.checkpoint(&api, sid, model.clone(), CHECKPOINT_MIN_CHARS),
            )
            .await
            {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err(format!("timed out after {}s", CHECKPOINT_TIMEOUT.as_secs())),
            };
            // The librarian: file what is still loose, one batch a time. Its
            // own timeout; a turn that starts aborts this whole task, and a
            // batch is applied only once whole, so nothing is left half done.
            if result.is_ok()
                && let Ok(Ok(f)) =
                    tokio::time::timeout(CHECKPOINT_TIMEOUT, svc.organize(&api, model)).await
                && f.notes > 0
            {
                let _ = tx.send(crate::event::AppEvent::Notice(format!(
                    "Memory: {} notes filed under topic branches ({} still loose).",
                    f.notes, f.unsorted
                )));
            }
            let _ = tx.send(crate::event::AppEvent::MemoryCheckpointDone { result });
        }));
    }

    /// A turn starts: the extraction gives way and tries again later. What
    /// it read is read again then (it is marked done only at its end).
    pub(crate) fn pause_memory_checkpoint(&mut self) {
        if let Some(task) = self.memory_checkpoint.take() {
            task.abort();
            self.next_checkpoint = Instant::now() + CHECKPOINT_RETRY;
        }
    }

    pub fn on_memory_checkpoint(&mut self, result: Result<bool, String>) {
        if self.memory_checkpoint.take().is_none() {
            return; // given way meanwhile
        }
        let every = Duration::from_secs(self.config.memory.extract_every_minutes * 60);
        self.next_checkpoint = Instant::now() + every;
        let hours = every.as_secs_f64() / 3600.0;
        match result {
            Ok(false) => {}
            Ok(true) => {
                self.messages.push(ChatEntry::System(format!(
                    "Memories saved from this session so far (every {hours:.1}h; /memory lists them)."
                )));
                self.rewarm_after_checkpoint();
            }
            Err(e) => self.messages.push(ChatEntry::System(format!(
                "Memories not saved: {e}. Next try in {hours:.1}h."
            ))),
        }
    }

    /// Back up the memory DBs and let go of what is past its age, in the
    /// background. Says so in the chat when something was let go or it
    /// failed.
    fn memory_upkeep(&self) {
        let (Some(svc), Some(root)) = (
            self.memory.clone(),
            crate::transcript::Transcript::default_root(),
        ) else {
            return;
        };
        let cfg = self.config.memory.clone();
        let history = self.config.history.clone();
        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            let days = (cfg.archive_keep_days, cfg.memory_keep_days);
            match svc.maintain(cfg, history, root.clone()).await {
                Ok(reports) => {
                    let (p, m): (usize, usize) = reports
                        .iter()
                        .fold((0, 0), |(p, m), (_, r)| (p + r.passages, m + r.memories));
                    if p + m > 0 {
                        let mut parts = Vec::new();
                        if p > 0 {
                            parts.push(format!("{p} archived passages older than {} days", days.0));
                        }
                        if m > 0 {
                            parts.push(format!("{m} memories unused for {} days", days.1));
                        }
                        let _ = tx.send(crate::event::AppEvent::Notice(format!(
                            "Memory: moved {} to {}.",
                            parts.join(" and "),
                            root.join("logs/memory").display()
                        )));
                    }
                }
                Err(e) => {
                    let _ = tx.send(crate::event::AppEvent::Error(format!(
                        "memory upkeep (backup, age limits): {e}"
                    )));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::HistoryConfig;

    fn app_with_log(dir: &std::path::Path, scrollback: usize) -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        app.config.history.scrollback = scrollback;
        app.transcript = Some(crate::transcript::Transcript::new(
            dir,
            std::path::Path::new("/p"),
            &HistoryConfig::default(),
        ));
        app
    }

    fn logged(dir: &std::path::Path) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir.join("logs/-p")).unwrap().flatten() {
            let text = zstd::stream::decode_all(std::fs::File::open(e.path()).unwrap()).unwrap();
            for line in String::from_utf8(text).unwrap().lines() {
                out.push(serde_json::from_str(line).unwrap());
            }
        }
        out
    }

    #[tokio::test]
    async fn a_memory_checkpoint_gives_way_to_a_turn_and_says_when_it_saved() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        let pending = || Some(tokio::spawn(std::future::pending::<()>()));
        app.memory_checkpoint = pending();
        assert_eq!(app.maintenance().as_deref(), Some("saving memories"));

        // A turn starts: it stops, and tries again in 20 minutes.
        app.preempt_maintenance();
        assert!(app.memory_checkpoint.is_none() && app.maintenance().is_none());
        let wait = app.next_checkpoint - Instant::now();
        assert!(wait > Duration::from_secs(19 * 60) && wait <= CHECKPOINT_RETRY);
        // Its result, if it still arrives, changes nothing.
        let n = app.messages.len();
        app.on_memory_checkpoint(Ok(true));
        assert_eq!(app.messages.len(), n);

        app.memory_checkpoint = pending();
        app.on_memory_checkpoint(Ok(false));
        assert_eq!(app.messages.len(), n, "nothing new: nothing to say");
        let every = Duration::from_secs(app.config.memory.extract_every_minutes * 60);
        assert!(app.next_checkpoint - Instant::now() > every - Duration::from_secs(60));

        app.memory_checkpoint = pending();
        app.on_memory_checkpoint(Ok(true));
        app.memory_checkpoint = pending();
        app.on_memory_checkpoint(Err("timed out after 600s".into()));
        let said: Vec<_> = app.messages[n..]
            .iter()
            .map(|m| match m {
                ChatEntry::System(t) => t.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            said,
            [
                "Memories saved from this session so far (every 3.0h; /memory lists them).",
                "Memories not saved: timed out after 600s. Next try in 3.0h."
            ]
        );
    }

    #[tokio::test]
    async fn old_entries_move_to_the_log_in_steps() {
        let d = tempfile::tempdir().unwrap();
        let mut app = app_with_log(d.path(), 100);
        for i in 0..110 {
            app.messages.push(ChatEntry::User(format!("m{i}")));
        }
        app.trim_scrollback();
        assert_eq!(app.messages.len(), 110, "within the step");
        app.messages.push(ChatEntry::User("m110".into()));
        app.trim_scrollback();
        assert_eq!(app.messages.len(), 100);
        assert_eq!(app.scrollback_dropped, 11);
        assert!(matches!(&app.messages[0], ChatEntry::User(t) if t == "m11"));
        let lines = logged(d.path());
        assert_eq!(lines.len(), 11);
        assert_eq!(lines[0]["kind"], "entry");
        assert_eq!(lines[0]["data"]["User"], "m0");
        assert_eq!(lines[10]["data"]["User"], "m10");

        // Scrolled back: it waits, up to twice the limit.
        app.scroll_top = Some(3);
        for i in 0..50 {
            app.messages.push(ChatEntry::User(format!("n{i}")));
        }
        app.trim_scrollback();
        assert_eq!(app.messages.len(), 150);
        for i in 0..50 {
            app.messages.push(ChatEntry::User(format!("o{i}")));
        }
        app.trim_scrollback();
        assert_eq!(app.messages.len(), 100);
        assert_eq!(app.scrollback_dropped, 111);
        assert!(app.transcript_hint().starts_with("zstdcat "));
        let report = app.history_report();
        assert!(
            report.contains("100 entries, the last 100 kept; 111 moved"),
            "{report}"
        );
        assert!(report.contains("1 file, "), "{report}");
    }

    #[tokio::test]
    async fn the_ledger_lets_go_into_the_log_once_per_revision() {
        let d = tempfile::tempdir().unwrap();
        let mut app = app_with_log(d.path(), 0);
        app.trim_scrollback(); // 0: keep all
        let mut gone = crate::compression_ledger::Ledger::default();
        gone.archive.insert(1, crate::compact::user("old".into()));
        app.ledger = gone;
        app.prune_ledger();
        assert!(app.ledger.archive.is_empty());
        let lines = logged(d.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["kind"], "ledger");
        assert_eq!(lines[0]["data"]["message_id"], 1);
        let rev = app.ledger.revision;
        app.prune_ledger();
        assert_eq!(app.ledger.revision, rev);
    }
}
