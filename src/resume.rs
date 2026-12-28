//! `chatus --continue`: every chat is saved as it goes, and reopened with
//! exactly the messages the model had, tool calls and results included.
//!
//! One folder per chat in `<state dir>/chatus/chats/<project>/`:
//! `<id>.chat/` with `state.json` (everything small, replaced atomically:
//! the commit point), `conv/` (the conversation as a segmented log, cold
//! segments zstd-compressed; see `crate::chat_log`), and the screen and the
//! compression ledger as zstd files named by the state. A save writes only
//! what changed, on a thread of its own, one write at a time, so the screen
//! never waits for the disk. A lock file `<id>.lock` is held while the chat
//! is open, so that two windows never write to the same one. Chats saved as
//! one `<id>.json` file by older versions are read and converted on their
//! first save. Closed chats are deleted past `[history] chats_keep`,
//! `chats_keep_days` and `chats_max_mb`.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::types::Message;
use crate::app::{App, ChatEntry, TodoItem};
use crate::chat_log::{self, Change, ConvLog, Segment};
use crate::thinking::Level;

/// Chats kept per folder by default ([history] chats_keep).
const KEEP: usize = 20;
/// The format of `state.json`.
const FORMAT: u32 = 2;
/// zstd level for the screen and the ledger (rewritten on change: fast).
const SIDE_LEVEL: i32 = 3;

const CLOSED: &str = "The chat was closed before a result arrived. This may or may not have run: \
                      check before doing it again.";

#[derive(Debug, Serialize, Deserialize)]
pub struct SavedChat {
    project: PathBuf,
    saved_at: i64,
    /// In `state.json` empty: the conversation is in `conv/`.
    #[serde(default)]
    conversation: Vec<Message>,
    /// In `state.json` empty: the screen has a file of its own.
    #[serde(default)]
    messages: Vec<ChatEntry>,
    server: String,
    model: String,
    thinking_level: Level,
    thinking_budget: Option<u32>,
    todo_items: Vec<TodoItem>,
    queued_input: Vec<String>,
    /// Labels of background tasks that were running.
    background: Vec<String>,
    memory_session: Option<i64>,
    context_used: Option<(u64, bool)>,
    usage_conv_len: usize,
    last_summary: Option<String>,
    #[serde(default)]
    identity: Option<crate::compression_ledger::Identity>,
    #[serde(default)]
    ledger: crate::compression_ledger::Ledger,
    #[serde(default)]
    archive: Vec<crate::app_context::Segment>,
    #[serde(default)]
    staged: Vec<crate::app_context::Segment>,
    compacted_since_reply: bool,
    last_compact_after: Option<u64>,
    /// Entries moved to the transcript log so far.
    #[serde(default)]
    scrollback_dropped: u64,
    /// The server's compacted form of the first messages (`strata_base`):
    /// after a restart only what follows is sent.
    #[serde(default)]
    seamless_base: Option<crate::api::wire::SavedBase>,
    /// A checkpoint's memory sent in place of the first messages, on a
    /// server that did not hold the chat's compaction (`carry_over`).
    #[serde(default)]
    seamless_carry: Option<crate::api::wire::SavedCarry>,
}

/// What a save is for; unchanged = nothing to save.
type Mark = (
    u64,
    u64,
    u64,
    usize,
    usize,
    usize,
    usize,
    String,
    String,
    Level,
    Option<u32>,
);

/// `state.json`: the chat without its large parts, and where they are.
#[derive(Serialize, Deserialize)]
struct StateFile {
    format: u32,
    chat: SavedChat,
    /// The last message ID handed out.
    next_id: u64,
    segments: Vec<Segment>,
    /// File-name generation of the log's segments.
    log_generation: u64,
    /// File-name generation of the screen and ledger files.
    generation: u64,
    screen: Option<String>,
    ledger: Option<String>,
    /// The ledger revision in `ledger`.
    ledger_revision: u64,
}

/// What is on disk for the open chat. The writer thread holds it while it
/// writes and gives it back.
struct Disk {
    /// `<id>.chat`
    dir: PathBuf,
    log: ConvLog,
    generation: u64,
    screen: Option<String>,
    ledger: Option<(u64, String)>,
    /// A one-file chat of an older version, deleted once converted.
    legacy: Option<PathBuf>,
}

impl Disk {
    fn new(dir: PathBuf) -> Self {
        Self {
            log: ConvLog::new(dir.join("conv")),
            dir,
            generation: 0,
            screen: None,
            ledger: None,
            legacy: None,
        }
    }
}

/// One save: what the writer thread gets.
struct Job {
    chat: SavedChat,
    next_id: u64,
    change: Change,
    screen: Vec<ChatEntry>,
    /// When it changed since the last save.
    ledger: Option<crate::compression_ledger::Ledger>,
}

type Written = (Disk, std::io::Result<()>);

/// Limits for closed chats ([history]).
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub keep: usize,
    pub keep_days: u64,
    pub max_mb: u64,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            keep: KEEP,
            keep_days: 0,
            max_mb: 0,
        }
    }
}

pub struct ChatStore {
    dir: PathBuf,
    project: PathBuf,
    /// The chat folder (`<id>.chat`) and its lock; None until first saved.
    open: Option<(PathBuf, File)>,
    mark: Option<Mark>,
    failed: bool,
    /// What is on disk; None while a write has it.
    disk: Option<Disk>,
    /// The write in progress.
    pending: Option<std::thread::JoinHandle<Written>>,
    retention: Retention,
}

impl ChatStore {
    pub fn new(root: &Path, project: &Path) -> Self {
        let name = project.to_string_lossy().replace('/', "-");
        // file names are limited to 255 bytes; `project` in the file decides
        let mut cut = name.len().saturating_sub(200);
        while !name.is_char_boundary(cut) {
            cut += 1;
        }
        Self {
            dir: root.join(&name[cut..]),
            project: project.to_path_buf(),
            open: None,
            mark: None,
            failed: false,
            disk: None,
            pending: None,
            retention: Retention::default(),
        }
    }

    pub fn with_retention(mut self, r: Retention) -> Self {
        self.retention = r;
        self
    }

    pub fn default_root() -> Option<PathBuf> {
        dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| d.join("chatus/chats"))
    }

    /// Chats (folders, and one-file chats of older versions), newest first.
    fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let when = match p.extension().and_then(|x| x.to_str()) {
                    Some("chat") => fs::metadata(p.join("state.json")).ok()?.modified().ok()?,
                    Some("json") => e.metadata().ok()?.modified().ok()?,
                    _ => return None,
                };
                Some((when, p))
            })
            .collect();
        v.sort();
        v.into_iter().rev().map(|(_, p)| p).collect()
    }

    fn lock(path: &Path) -> std::io::Result<Option<File>> {
        let f = private().open(path.with_extension("lock"))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Read a chat folder: the chat, and what is on disk.
    fn read_dir(dir: &Path) -> std::io::Result<(SavedChat, Disk)> {
        let state: StateFile = serde_json::from_slice(&fs::read(dir.join("state.json"))?)?;
        if state.format > FORMAT {
            return Err(std::io::Error::other(format!(
                "saved by a newer chatus (format {})",
                state.format
            )));
        }
        let (log, lines) = ConvLog::open(dir.join("conv"), state.segments, state.log_generation)?;
        let mut chat = state.chat;
        let (ids, conversation): (Vec<u64>, Vec<Message>) = lines.into_iter().unzip();
        chat.conversation = conversation;
        chat.identity = Some(crate::compression_ledger::Identity::from_parts(
            ids,
            state.next_id,
        ));
        if let Some(f) = &state.screen {
            chat.messages = serde_json::from_slice(&read_zst(&dir.join(f))?)?;
        }
        let mut ledger = None;
        if let Some(f) = &state.ledger {
            chat.ledger = serde_json::from_slice(&read_zst(&dir.join(f))?)?;
            ledger = Some((state.ledger_revision, f.clone()));
        }
        let disk = Disk {
            dir: dir.to_path_buf(),
            log,
            generation: state.generation,
            screen: state.screen,
            ledger,
            legacy: None,
        };
        Ok((chat, disk))
    }

    /// Open the last chat of this folder; Ok(None) if there is none.
    pub fn load_last(&mut self) -> Result<Option<SavedChat>, String> {
        for path in self.files() {
            let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
            // Read once locked: not while another window may be writing.
            let lock = Self::lock(&path).map_err(|e| err(&e))?;
            let (chat, disk) = if path.extension().is_some_and(|x| x == "chat") {
                Self::read_dir(&path).map_err(|e| err(&e))?
            } else {
                let text = fs::read_to_string(&path).map_err(|e| err(&e))?;
                let chat: SavedChat = serde_json::from_str(&text).map_err(|e| err(&e))?;
                let mut disk = Disk::new(path.with_extension("chat"));
                disk.legacy = Some(path.clone());
                (chat, disk)
            };
            if chat.project != self.project {
                continue;
            }
            let Some(lock) = lock else {
                return Err(
                    "the last chat in this folder is still open in another window. \
                            Close it first, or start a new one with plain `chatus`."
                        .into(),
                );
            };
            if let Some(identity) = &chat.identity {
                chat.ledger
                    .validate_saved(&chat.conversation, identity)
                    .map_err(|e| err(&e))?;
            } else if !chat.ledger.records.is_empty() {
                return Err(err(
                    &"compression ledger is missing its message identity map",
                ));
            }
            self.open = Some((disk.dir.clone(), lock));
            self.disk = Some(disk);
            return Ok(Some(chat));
        }
        Ok(None)
    }

    /// The project's folder of chats (checkpoints live here too).
    pub fn project_dir(&self) -> &Path {
        &self.dir
    }

    /// This chat's name: its folder's, without the extension.
    pub fn chat_id(&self) -> Option<String> {
        let (path, _) = self.open.as_ref()?;
        Some(path.file_stem()?.to_string_lossy().into_owned())
    }

    /// The chat folder, created (and locked) on the first save.
    fn ensure_open(&mut self) -> std::io::Result<()> {
        if self.open.is_none() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.dir)?;
            let id = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
            let path = self.dir.join(format!("{id}-{}.chat", std::process::id()));
            let lock = Self::lock(&path)?.ok_or_else(|| std::io::Error::other("in use"))?;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            self.disk = Some(Disk::new(path.clone()));
            self.open = Some((path, lock));
            self.prune();
        }
        Ok(())
    }

    /// The writer thread: write what changed, then the state that names it.
    fn write(job: Job, mut disk: Disk) -> Written {
        let result = Self::write_inner(job, &mut disk);
        if result.is_err() {
            // Whatever was half done, the next save writes everything again.
            disk.log.ids.clear();
            disk.screen = None;
            disk.ledger = None;
        }
        (disk, result)
    }

    fn write_inner(job: Job, disk: &mut Disk) -> std::io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&disk.dir)?;
        disk.log.apply(job.change)?;
        let mut obsolete = Vec::new();
        disk.generation += 1;
        let screen = format!("screen-{:06}.json.zst", disk.generation);
        write_zst(&disk.dir.join(&screen), &serde_json::to_vec(&job.screen)?)?;
        if let Some(old) = disk.screen.replace(screen) {
            obsolete.push(disk.dir.join(old));
        }
        if let Some(ledger) = &job.ledger {
            let name = format!("ledger-{:06}.json.zst", disk.generation);
            write_zst(&disk.dir.join(&name), &serde_json::to_vec(ledger)?)?;
            if let Some((_, old)) = disk.ledger.replace((ledger.revision, name)) {
                obsolete.push(disk.dir.join(old));
            }
        }
        let state = StateFile {
            format: FORMAT,
            chat: job.chat,
            next_id: job.next_id,
            segments: disk.log.segments.clone(),
            log_generation: disk.log.generation,
            generation: disk.generation,
            screen: disk.screen.clone(),
            ledger: disk.ledger.as_ref().map(|(_, f)| f.clone()),
            ledger_revision: disk.ledger.as_ref().map_or(0, |(r, _)| *r),
        };
        chat_log::write_atomic(&disk.dir.join("state.json"), &serde_json::to_vec(&state)?)?;
        disk.log.committed();
        for p in obsolete {
            let _ = fs::remove_file(p);
        }
        if let Some(old) = disk.legacy.take() {
            let _ = fs::remove_file(old);
        }
        Ok(())
    }

    /// The result of the write in progress once it has finished; with
    /// `wait`, after waiting for it.
    fn finished(&mut self, wait: bool) -> Option<std::io::Result<()>> {
        if !wait && !self.pending.as_ref()?.is_finished() {
            return None;
        }
        let h = self.pending.take()?;
        match h.join() {
            Ok((disk, result)) => {
                self.disk = Some(disk);
                Some(result)
            }
            Err(_) => {
                // The state of the disk is unknown: write the chat anew.
                if let Some((dir, _)) = &self.open {
                    self.disk = Some(Disk::new(dir.clone()));
                }
                Some(Err(std::io::Error::other("the save thread panicked")))
            }
        }
    }
}

impl Drop for ChatStore {
    /// The last write reaches the disk before the chat is let go.
    fn drop(&mut self) {
        let _ = self.finished(true);
    }
}

impl ChatStore {
    /// Delete closed chats past the limits: the oldest beyond `keep`, those
    /// unchanged for `keep_days`, and the oldest while the folder holds more
    /// than `max_mb`. Open (locked) chats stay.
    fn prune(&self) {
        let r = self.retention;
        let now = std::time::SystemTime::now();
        let mut total: u64 = 0;
        for (i, path) in self.files().into_iter().enumerate() {
            let size = du(&path);
            let age = fs::metadata(if path.is_dir() {
                path.join("state.json")
            } else {
                path.clone()
            })
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default();
            let too_old = r.keep_days > 0 && age.as_secs() > r.keep_days * 86_400;
            let too_big = r.max_mb > 0 && total + size > r.max_mb * 1024 * 1024;
            // `i + 1`: the chat being opened counts too.
            let too_many = i + 1 >= r.keep.max(1);
            if (too_old || too_big || too_many)
                && let Ok(Some(_lock)) = Self::lock(&path)
                && self.open.as_ref().is_none_or(|(p, _)| p != &path)
            {
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
                let _ = fs::remove_file(path.with_extension("lock"));
                continue;
            }
            total += size;
        }
    }

    /// /clear: the next save starts a new chat.
    pub fn new_chat(&mut self) {
        // The old chat's last write finishes first.
        let _ = self.finished(true);
        self.open = None;
        self.mark = None;
        self.disk = None;
    }

    /// Bytes of the open chat on disk, and of its conversation uncompressed.
    pub fn sizes(&self) -> Option<(u64, u64)> {
        let (dir, _) = self.open.as_ref()?;
        let plain = self.disk.as_ref().map_or(0, |d| d.log.sizes().1);
        Some((du(dir), plain))
    }
}

/// Bytes under `path` (a file or a folder).
fn du(path: &Path) -> u64 {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| du(&e.path()))
            .sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

fn write_zst(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let z = zstd::bulk::compress(data, SIDE_LEVEL)?;
    let mut f = private().truncate(true).open(path)?;
    f.write_all(&z)?;
    f.sync_data()
}

fn read_zst(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    std::io::Read::read_to_end(
        &mut zstd::stream::read::Decoder::new(File::open(path)?)?,
        &mut out,
    )?;
    Ok(out)
}

/// Chats may hold anything the user or a tool printed: owner only.
fn private() -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).mode(0o600);
    o
}

impl App {
    #[cfg(test)]
    fn saved_chat(&self, project: PathBuf) -> SavedChat {
        SavedChat {
            project,
            saved_at: chrono::Utc::now().timestamp(),
            conversation: self.conversation.to_vec(),
            identity: Some(self.conversation.identity.clone()),
            ledger: self.ledger.clone(),
            messages: self.messages.clone(),
            server: self.active_server_name.clone(),
            model: self.active_model.clone(),
            thinking_level: self.thinking_level,
            thinking_budget: self.thinking_budget,
            todo_items: self.todo_items.clone(),
            queued_input: self
                .steer_input
                .iter()
                .chain(&self.queued_input)
                .cloned()
                .collect(),
            background: self.bg_tasks.running_labels(),
            memory_session: self.memory_session_id.or(self.resume_session),
            context_used: self.context_used,
            usage_conv_len: self.usage_conv_len,
            last_summary: self.last_summary.clone(),
            archive: self.legacy_archive.clone(),
            staged: self.legacy_staged.clone(),
            compacted_since_reply: self.compacted_since_reply,
            last_compact_after: self.last_compact_after,
            scrollback_dropped: self.scrollback_dropped,
            seamless_base: self.wire_cache.base().map(|b| b.saved()),
            seamless_carry: self.wire_cache.carried().cloned(),
        }
    }

    /// The chat without its large parts (they go to files of their own).
    fn saved_meta(&self, project: PathBuf) -> SavedChat {
        SavedChat {
            project,
            saved_at: chrono::Utc::now().timestamp(),
            conversation: Vec::new(),
            identity: None,
            ledger: Default::default(),
            messages: Vec::new(),
            server: self.active_server_name.clone(),
            model: self.active_model.clone(),
            thinking_level: self.thinking_level,
            thinking_budget: self.thinking_budget,
            todo_items: self.todo_items.clone(),
            queued_input: self
                .steer_input
                .iter()
                .chain(&self.queued_input)
                .cloned()
                .collect(),
            background: self.bg_tasks.running_labels(),
            memory_session: self.memory_session_id.or(self.resume_session),
            context_used: self.context_used,
            usage_conv_len: self.usage_conv_len,
            last_summary: self.last_summary.clone(),
            archive: self.legacy_archive.clone(),
            staged: self.legacy_staged.clone(),
            compacted_since_reply: self.compacted_since_reply,
            last_compact_after: self.last_compact_after,
            scrollback_dropped: self.scrollback_dropped,
            seamless_base: self.wire_cache.base().map(|b| b.saved()),
            seamless_carry: self.wire_cache.carried().cloned(),
        }
    }

    /// Save the chat if it changed. Called after every batch of events.
    /// Only what changed is cut out of the conversation (see
    /// `crate::chat_log`), and a thread writes it; while one write runs,
    /// changes wait for the next call.
    pub fn save_chat(&mut self) {
        let Some(mut store) = self.chat_store.take() else {
            return;
        };
        if let Some(result) = store.finished(false) {
            self.saved(&mut store, result);
        }
        if store.pending.is_some() {
            self.chat_store = Some(store);
            return;
        }
        let mark: Mark = (
            self.conversation.generation(),
            self.ledger.revision,
            self.context_revision,
            self.conversation.len(),
            self.messages.len(),
            self.queued_input.len(),
            self.bg_tasks.running_labels().len() * 1000
                + self.todo_items.iter().filter(|t| t.done).count(),
            self.active_server_name.clone(),
            self.active_model.clone(),
            self.thinking_level,
            self.thinking_budget,
        );
        let started = self.conversation.iter().any(|m| m.role != "system");
        if started && store.mark.as_ref() != Some(&mark) {
            if let Err(e) = store.ensure_open() {
                self.saved(&mut store, Err(e));
                self.chat_store = Some(store);
                return;
            }
            let Some(disk) = store.disk.take() else {
                self.chat_store = Some(store);
                return;
            };
            let ids = self.conversation.ids();
            let plan = chat_log::plan(&disk.log.ids, ids);
            let ledger_changed =
                disk.ledger.as_ref().map(|(r, _)| *r) != Some(self.ledger.revision);
            let job = Job {
                chat: self.saved_meta(store.project.clone()),
                next_id: self.conversation.identity.next(),
                change: Change::of(&plan, ids, &self.conversation),
                screen: self.messages.clone(),
                ledger: ledger_changed.then(|| self.ledger.clone()),
            };
            store.pending = Some(std::thread::spawn(move || ChatStore::write(job, disk)));
            store.mark = Some(mark);
        }
        self.chat_store = Some(store);
    }

    /// A write's result: a failure is told once, and the chat is written
    /// again at the next call.
    fn saved(&mut self, store: &mut ChatStore, result: std::io::Result<()>) {
        match result {
            Ok(()) => store.failed = false,
            Err(e) => {
                store.mark = None;
                if !store.failed {
                    store.failed = true;
                    self.messages.push(ChatEntry::System(format!(
                        "This chat could not be saved for --continue in {}: {e}. The next save tries again.",
                        store.dir.display()
                    )));
                }
            }
        }
    }

    /// The last save, on the way out.
    pub fn save_chat_on_quit(&mut self) {
        self.preempt_maintenance();
        if self.busy() {
            self.answer_open_tool_calls(CLOSED);
            self.stop_turn();
        }
        self.flush_chat();
        if let Some(s) = &mut self.chat_store {
            s.mark = None;
        }
        self.save_chat();
        self.flush_chat();
    }

    /// Wait for the write in progress.
    pub fn flush_chat(&mut self) {
        let Some(mut store) = self.chat_store.take() else {
            return;
        };
        if let Some(result) = store.finished(true) {
            self.saved(&mut store, result);
        }
        self.chat_store = Some(store);
    }

    /// Put a saved chat back (before the first event).
    pub fn restore_chat(&mut self, chat: SavedChat) {
        let head = |c: &[Message]| -> Vec<Option<String>> {
            let n = crate::compact::head_len(c);
            c[..n].iter().map(|m| m.content.clone()).collect()
        };
        let mut notes = Vec::new();
        // The model keeps what it was told, also if the files changed since:
        // the same conversation, and the server's cache of it stays valid.
        if head(&chat.conversation) != head(&self.conversation) {
            notes.push(
                "SYSTEM.md, the project rules or the skills have changed since. This chat keeps \
                 the old ones; /system reload takes the new SYSTEM.md."
                    .to_string(),
            );
        }
        self.discard_compaction();
        self.cancel_warm();
        self.context_revision += 1;
        self.idle_checked = None;
        self.conversation = chat.conversation.into();
        self.ledger = chat.ledger;
        if let Some(identity) = chat.identity {
            self.conversation.identity = identity;
        } else if chat.last_summary.is_some() || !chat.archive.is_empty() || !chat.staged.is_empty()
        {
            self.ledger.legacy_ids.extend(self.conversation.ids());
        }
        self.ledger.recover();
        self.messages = chat.messages;

        let known = self.config.servers.values().find(|s| s.name == chat.server);
        if chat.server == self.active_server_name {
            self.active_model = chat.model;
        } else if let Some(server) = known.cloned() {
            self.api_client.set_server(server);
            self.active_server_name = chat.server;
            self.active_model = chat.model;
        } else {
            notes.push(format!(
                "Server '{}' is no longer configured; using {} ({}).",
                chat.server, self.active_server_name, self.active_model
            ));
        }
        self.thinking_level = chat.thinking_level;
        self.thinking_budget = chat.thinking_budget;
        self.todo_items = chat.todo_items;
        self.resume_session = chat.memory_session;
        // A saved estimate is not restored: the next reply counts, and an
        // estimate saved on a seamless server (of the whole local history)
        // showed a 50k chat as ≈6.9M tokens and warned it was too large.
        self.context_used = chat.context_used.filter(|(_, estimated)| !estimated);
        self.usage_conv_len = chat.usage_conv_len;
        self.last_summary = chat.last_summary;
        self.legacy_archive = chat.archive;
        self.legacy_staged = chat.staged;
        self.compacted_since_reply = chat.compacted_since_reply;
        self.last_compact_after = chat.last_compact_after;
        self.wire_cache.forget();
        if let Some(carry) = chat.seamless_carry {
            self.wire_cache.carry(carry);
        }
        if let Some(base) = chat.seamless_base {
            let ids = self.conversation.ids().to_vec();
            if self.wire_cache.restore(base, &ids, &self.conversation) {
                notes.push(
                    "The server's compacted form of this chat is known: only what follows it \
                     is sent (the whole chat if the server no longer holds it)."
                        .into(),
                );
            }
        }
        self.scrollback_dropped = chat.scrollback_dropped;

        // Whatever was going on when it closed (crash, closed terminal).
        for m in &mut self.messages {
            if let ChatEntry::ToolCall { status, .. } = m
                && status == "pending"
            {
                *status = "denied".into();
            }
        }
        let before = self.conversation.len();
        self.answer_open_tool_calls(CLOSED);
        if self.conversation.len() > before {
            notes.push("A tool was still running when it closed; its result is lost.".into());
        } else if self
            .conversation
            .last()
            .is_some_and(|m| m.role != "assistant")
        {
            notes.push("The model had not answered yet; write something to go on.".into());
        }
        if !chat.background.is_empty() {
            let text = format!(
                "[Background tasks ended when the chat was closed, results lost: {}]",
                chat.background.join(", ")
            );
            self.conversation.push(Message {
                role: "system".into(),
                content: Some(text.clone()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
            notes.push(text);
        }
        self.queued_input = chat.queued_input;
        self.unqueue_input();

        let when = chrono::DateTime::from_timestamp(chat.saved_at, 0).unwrap_or_default();
        let when = when.with_timezone(&chrono::Local).format("%a %d %b %H:%M");
        notes.insert(0, format!("Continued the chat of {when}."));
        self.messages.push(ChatEntry::System(notes.join("\n")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{FunctionCall, ToolCall};

    fn app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(Default::default(), Default::default(), tx, None).unwrap()
    }

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn call(id: &str) -> Message {
        Message {
            content: None,
            reasoning_content: Some("hm".into()),
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }]),
            ..msg("assistant", "")
        }
    }

    fn wire(c: &[Message]) -> String {
        serde_json::to_string(c).unwrap()
    }

    fn chat_in(d: &Path, p: &str) -> App {
        let mut a = app();
        a.chat_store = Some(ChatStore::new(d, Path::new(p)));
        a
    }

    #[test]
    fn comes_back_exactly_and_goes_on_in_the_same_file() {
        let d = tempfile::tempdir().unwrap();
        let mut a = chat_in(d.path(), "/p/x");
        a.save_chat();
        assert!(!d.path().join("-p-x").exists()); // nothing said yet
        a.conversation.extend([
            msg("user", "hi ü"),
            call("1"),
            Message {
                tool_call_id: Some("1".into()),
                ..msg("tool", "out")
            },
            msg("assistant", "done"),
        ]);
        a.messages.push(ChatEntry::User("hi ü".into()));
        a.active_model = "m2".into();
        a.thinking_level = Level::High;
        a.memory_session_id = Some(7);
        a.save_chat_on_quit();

        let mut s = ChatStore::new(d.path(), Path::new("/p/x"));
        assert!(s.load_last().is_err()); // still open
        a.chat_store = None;
        let saved = s.load_last().unwrap().unwrap();
        let mut b = app();
        b.restore_chat(saved);
        b.chat_store = Some(s);
        assert_eq!(wire(&b.conversation), wire(&a.conversation));
        assert_eq!(b.active_model, "m2");
        assert_eq!(b.thinking_level, Level::High);
        assert_eq!((b.memory_session_id, b.resume_session), (None, Some(7)));
        assert_eq!(b.messages.len(), 2);
        b.save_chat();
        assert_eq!(b.chat_store.as_ref().unwrap().files().len(), 1);

        b.chat_store.as_mut().unwrap().new_chat();
        b.save_chat();
        b.flush_chat();
        assert_eq!(b.chat_store.as_ref().unwrap().files().len(), 2);
    }

    #[test]
    fn other_folders_are_not_continued() {
        let d = tempfile::tempdir().unwrap();
        let mut a = chat_in(d.path(), "/p/x");
        a.conversation.push(msg("user", "hi"));
        a.save_chat();
        a.chat_store = None;
        for p in ["/p", "/p-x"] {
            let mut s = ChatStore::new(d.path(), Path::new(p));
            assert!(s.load_last().unwrap().is_none());
        }
    }

    #[test]
    fn the_servers_compacted_part_is_still_left_out_after_a_restart() {
        let key = "ab".repeat(32);
        let mut a = app();
        a.conversation.push(msg("user", "hi"));
        a.conversation.push(msg("assistant", "hello"));
        let ids = a.conversation.ids().to_vec();
        let wire = a.wire_cache.build(&ids, &a.conversation);
        wire.learn(
            "http://s/v1",
            &format!("compacted; replaced=2; prompt=9; base={key}"),
        );
        let saved = a.saved_chat("/p".into());
        let mut b = app();
        b.restore_chat(saved);
        assert_eq!(
            b.wire_cache.base().map(|x| (x.k, x.key)),
            Some((2, key.clone()))
        );
        // the messages it stood for changed on disk: the base is not taken
        let mut saved = a.saved_chat("/p".into());
        saved.conversation[1].content = Some("edited".into());
        let mut c = app();
        c.restore_chat(saved);
        assert!(c.wire_cache.base().is_none());
    }

    #[test]
    fn carried_over_memory_and_the_base_on_it_survive_a_restart() {
        let key = "cd".repeat(32);
        let mut a = app();
        for i in 0..6 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("m{i}")));
        }
        let head = usize::from(a.conversation[0].role == "system");
        a.wire_cache.carry(crate::api::wire::SavedCarry {
            key: "ef".repeat(32),
            from: head + 4,
            memory: vec![msg("user", "memory")],
        });
        let ids = a.conversation.ids().to_vec();
        let wire = a.wire_cache.build(&ids, &a.conversation);
        assert_eq!(
            wire.messages.len(),
            head + 1 + a.conversation.len() - (head + 4)
        );
        // the new server compacted the carried list's first head + 2
        wire.learn(
            "http://s/v1",
            &format!("compacted; replaced={}; prompt=9; base={key}", head + 2),
        );
        let mut b = app();
        b.restore_chat(a.saved_chat("/p".into()));
        assert_eq!(b.wire_cache.carried(), a.wire_cache.carried());
        assert_eq!(b.wire_cache.base().map(|x| x.key), Some(key));
        assert_eq!(
            b.conversation.len(),
            a.conversation.len(),
            "the chat is whole"
        );
    }

    #[test]
    fn a_saved_estimate_is_not_restored_but_a_count_is() {
        let mut a = app();
        a.conversation.push(msg("user", "hi"));
        a.context_used = Some((6_904_574, true));
        let mut b = app();
        b.restore_chat(a.saved_chat("/p".into()));
        assert_eq!(b.context_used, None, "shown as — until the server counts");
        a.context_used = Some((50_123, false));
        let mut c = app();
        c.restore_chat(a.saved_chat("/p".into()));
        assert_eq!(c.context_used, Some((50_123, false)));
    }

    #[test]
    fn interrupted_tool_call_is_answered() {
        let mut a = app();
        a.conversation.extend([msg("user", "go"), call("9")]);
        let saved = a.saved_chat("/p".into());
        let mut b = app();
        b.restore_chat(saved);
        let last = b.conversation.last().unwrap();
        assert_eq!(last.tool_call_id.as_deref(), Some("9"));
        assert_eq!(last.content.as_deref(), Some(CLOSED));
    }

    #[test]
    fn old_chats_are_pruned_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mut a = chat_in(d.path(), "/p");
        a.conversation.push(msg("user", "hi"));
        for _ in 0..KEEP + 3 {
            a.chat_store.as_mut().unwrap().new_chat();
            a.save_chat();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        a.flush_chat();
        let files = a.chat_store.as_ref().unwrap().files();
        assert_eq!(files.len(), KEEP);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&files[0]), 0o700);
        assert_eq!(mode(&files[0].join("conv")), 0o700);
        assert_eq!(mode(&files[0].join("state.json")), 0o600);
        for e in fs::read_dir(files[0].join("conv")).unwrap() {
            assert_eq!(mode(&e.unwrap().path()), 0o600);
        }
    }

    #[test]
    fn a_one_file_chat_of_an_older_version_is_converted() {
        let d = tempfile::tempdir().unwrap();
        let mut a = app();
        a.conversation
            .extend([msg("user", "old"), msg("assistant", "times")]);
        a.messages.push(ChatEntry::User("old".into()));
        let folder = d.path().join("-p-x");
        fs::create_dir_all(&folder).unwrap();
        let legacy = folder.join("20261201-000000.000-1.json");
        fs::write(
            &legacy,
            serde_json::to_vec(&a.saved_chat("/p/x".into())).unwrap(),
        )
        .unwrap();

        let mut s = ChatStore::new(d.path(), Path::new("/p/x"));
        let mut b = app();
        b.restore_chat(s.load_last().unwrap().unwrap());
        b.chat_store = Some(s);
        assert_eq!(wire(&b.conversation[..2]), wire(&a.conversation[..2]));
        b.conversation.push(msg("user", "new"));
        b.save_chat_on_quit();
        b.chat_store = None;
        assert!(!legacy.exists(), "converted, and the old file deleted");
        assert!(
            folder
                .join("20261201-000000.000-1.chat/state.json")
                .exists()
        );

        let mut s = ChatStore::new(d.path(), Path::new("/p/x"));
        let mut c = app();
        c.restore_chat(s.load_last().unwrap().unwrap());
        assert_eq!(wire(&c.conversation), wire(&b.conversation));
    }

    #[test]
    fn saves_write_only_what_changed() {
        let d = tempfile::tempdir().unwrap();
        let mut a = chat_in(d.path(), "/p/x");
        for i in 0..50 {
            a.conversation.push(msg("user", &format!("message {i}")));
        }
        a.save_chat();
        a.flush_chat();
        let conv = |a: &App| {
            let (dir, _) = a.chat_store.as_ref().unwrap().open.as_ref().unwrap();
            dir.join("conv")
        };
        let files = |a: &App| -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(conv(a))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        let before = files(&a);
        // A new message is appended to the same segment file.
        a.conversation.push(msg("assistant", "appended"));
        a.save_chat();
        a.flush_chat();
        assert_eq!(files(&a), before, "appended in place");
        // An edit rewrites that segment under a new name.
        a.conversation.set_content(3, "edited".into());
        a.save_chat();
        a.flush_chat();
        assert_ne!(files(&a), before);
        a.chat_store = None;
        let mut s = ChatStore::new(d.path(), Path::new("/p/x"));
        let mut b = app();
        b.restore_chat(s.load_last().unwrap().unwrap());
        assert_eq!(
            wire(&b.conversation[..a.conversation.len()]),
            wire(&a.conversation)
        );
        assert_eq!(
            b.conversation.ids()[..a.conversation.len()],
            a.conversation.ids()[..]
        );
    }

    #[test]
    fn closed_chats_go_by_age_but_the_open_one_stays() {
        let d = tempfile::tempdir().unwrap();
        let mut a = chat_in(d.path(), "/p");
        a.conversation.push(msg("user", "hi"));
        a.save_chat();
        a.flush_chat();
        let first = a.chat_store.as_ref().unwrap().files()[0].clone();
        // Age the first chat by a year.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(365 * 86_400);
        File::options()
            .write(true)
            .open(first.join("state.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let store = a.chat_store.take().unwrap();
        drop(store); // closed (unlocked)
        let mut b = app();
        b.chat_store = Some(
            ChatStore::new(d.path(), Path::new("/p")).with_retention(Retention {
                keep: 20,
                keep_days: 30,
                max_mb: 0,
            }),
        );
        b.conversation.push(msg("user", "new"));
        b.save_chat();
        b.flush_chat();
        let files = b.chat_store.as_ref().unwrap().files();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_ne!(files[0], first);
    }
}
