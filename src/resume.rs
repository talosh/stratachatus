//! `chatus --continue`: every chat is saved as it goes, and reopened with
//! exactly the messages the model had, tool calls and results included.
//!
//! One file per chat in `<state dir>/chatus/chats/<folder>/`, replaced
//! whole on each change. A lock file next to it is held while the chat is open,
//! so that two windows never write to the same one. The file is written and
//! synced by a thread of its own, one write at a time, so the screen never
//! waits for the disk; what a long chat lets go of is in the transcript log
//! (see `crate::transcript`), so the file stays small.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::types::Message;
use crate::app::{App, ChatEntry, TodoItem};
use crate::thinking::Level;

/// Chats kept per folder.
const KEEP: usize = 20;

const CLOSED: &str = "The chat was closed before a result arrived. This may or may not have run: \
                      check before doing it again.";

#[derive(Debug, Serialize, Deserialize)]
pub struct SavedChat {
    project: PathBuf,
    saved_at: i64,
    conversation: Vec<Message>,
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

pub struct ChatStore {
    dir: PathBuf,
    project: PathBuf,
    /// The file of this chat; None until it is first saved.
    open: Option<(PathBuf, File)>,
    mark: Option<Mark>,
    failed: bool,
    /// The write in progress.
    pending: Option<std::thread::JoinHandle<std::io::Result<()>>>,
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
            pending: None,
        }
    }

    pub fn default_root() -> Option<PathBuf> {
        dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| d.join("chatus/chats"))
    }

    /// Chat files, newest first.
    fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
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

    /// Open the last chat of this folder; Ok(None) if there is none.
    pub fn load_last(&mut self) -> Result<Option<SavedChat>, String> {
        for path in self.files() {
            let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
            // Read once locked: not while another window may be writing.
            let lock = Self::lock(&path).map_err(|e| err(&e))?;
            let text = fs::read_to_string(&path).map_err(|e| err(&e))?;
            let chat: SavedChat = serde_json::from_str(&text).map_err(|e| err(&e))?;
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
            self.open = Some((path, lock));
            return Ok(Some(chat));
        }
        Ok(None)
    }

    /// This chat's name: its file's, without the extension.
    pub fn chat_id(&self) -> Option<String> {
        let (path, _) = self.open.as_ref()?;
        Some(path.file_stem()?.to_string_lossy().into_owned())
    }

    /// The file to write, created (and locked) on the first save.
    fn ensure_open(&mut self) -> std::io::Result<PathBuf> {
        if self.open.is_none() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.dir)?;
            let id = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
            let path = self.dir.join(format!("{id}-{}.json", std::process::id()));
            let lock = Self::lock(&path)?.ok_or_else(|| std::io::Error::other("in use"))?;
            self.open = Some((path, lock));
            self.prune();
        }
        let Some((path, _)) = &self.open else {
            return Err(std::io::Error::other("no chat file"));
        };
        Ok(path.clone())
    }

    fn write_file(path: &Path, chat: &SavedChat) -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        let mut f = private().truncate(true).open(&tmp)?;
        f.write_all(&serde_json::to_vec(chat)?)?;
        // on disk before it replaces the good copy
        f.sync_data()?;
        fs::rename(&tmp, path)
    }

    /// The result of the write in progress once it has finished; with
    /// `wait`, after waiting for it.
    fn finished(&mut self, wait: bool) -> Option<std::io::Result<()>> {
        if !wait && !self.pending.as_ref()?.is_finished() {
            return None;
        }
        let h = self.pending.take()?;
        Some(
            h.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the save thread panicked"))),
        )
    }
}

impl Drop for ChatStore {
    /// The last write reaches the disk before the chat is let go.
    fn drop(&mut self) {
        let _ = self.finished(true);
    }
}

impl ChatStore {

    /// Delete the oldest chats, except open ones.
    fn prune(&self) {
        for path in self.files().into_iter().skip(KEEP - 1) {
            if let Ok(Some(_lock)) = Self::lock(&path) {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(path.with_extension("lock"));
            }
        }
    }

    /// /clear: the next save starts a new file.
    pub fn new_chat(&mut self) {
        // The old chat's last write finishes first.
        let _ = self.finished(true);
        self.open = None;
        self.mark = None;
    }
}

/// Chats may hold anything the user or a tool printed: owner only.
fn private() -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).mode(0o600);
    o
}

impl App {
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
        }
    }

    /// Save the chat if it changed. Called after every batch of events. The
    /// file is written by a thread; while one write runs, changes wait for
    /// the next call.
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
            match store.ensure_open() {
                Ok(path) => {
                    let chat = self.saved_chat(store.project.clone());
                    store.pending = Some(std::thread::spawn(move || {
                        ChatStore::write_file(&path, &chat)
                    }));
                    store.mark = Some(mark);
                }
                Err(e) => self.saved(&mut store, Err(e)),
            }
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
                        "This chat could not be saved for --continue: {e}"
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
        self.context_used = chat.context_used;
        self.usage_conv_len = chat.usage_conv_len;
        self.last_summary = chat.last_summary;
        self.legacy_archive = chat.archive;
        self.legacy_staged = chat.staged;
        self.compacted_since_reply = chat.compacted_since_reply;
        self.last_compact_after = chat.last_compact_after;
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
        let mode = fs::metadata(&files[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

