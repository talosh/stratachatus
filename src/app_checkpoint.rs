//! Checkpoints of the server's compactions (`crate::checkpoint`): saved
//! after the reply that first names a new base, listed and started from with
//! `/checkpoint`.

use std::path::PathBuf;

use crate::api::client::ApiClient;
use crate::app::{App, ChatEntry};
use crate::checkpoint::{self, Checkpoint};
use crate::event::AppEvent;

/// What became of one compaction.
#[derive(Debug)]
pub enum Outcome {
    /// Saved: the line to show.
    Saved(String),
    /// It was saved before.
    Already,
    /// Neither the server nor a records file hands compactions out: not
    /// asked again in this session.
    Unsupported(String),
    /// Tried again after the next reply.
    Failed(String),
}

impl App {
    /// The project's checkpoint folder (next to its chats).
    pub(crate) fn checkpoint_dir(&self) -> Option<PathBuf> {
        self.chat_store
            .as_ref()
            .map(|s| s.project_dir().join("checkpoints"))
    }

    /// A compaction the replies named that is not saved yet: fetch and save it
    /// in the background.
    pub(crate) fn maybe_checkpoint(&mut self) {
        if !self.config.seamless.checkpoints || self.checkpoint_off.is_some() {
            return;
        }
        let Some(base) = self.wire_cache.base() else {
            return;
        };
        if self.checkpoint_key.as_deref() == Some(base.key.as_str()) {
            return;
        }
        let Some(dir) = self.checkpoint_dir() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.checkpoint_key = Some(base.key.clone());
        let mark = (
            base.k,
            base.prefix(),
            self.wire_cache
                .conversation_index(base.k, &self.conversation),
        );
        let client = ApiClient::new(self.api_client.server().clone());
        let records = self.config.seamless.records_file.clone();
        let keep = self.config.seamless.keep_checkpoints;
        let chat = self.chat_store.as_ref().and_then(|s| s.chat_id());
        let tx = self.event_tx.clone();
        rt.spawn(async move {
            let key = base.key.clone();
            let outcome = fetch_and_save(&client, &key, &records, dir, keep, chat, mark).await;
            let _ = tx.send(AppEvent::Checkpoint { key, outcome });
        });
    }

    pub fn checkpoint_done(&mut self, key: String, outcome: Outcome) {
        match outcome {
            Outcome::Saved(line) => self.messages.push(ChatEntry::System(line)),
            Outcome::Already => {}
            Outcome::Unsupported(why) => {
                self.messages.push(ChatEntry::System(format!(
                    "Checkpoints are not saved: {why}. On a strata server on this machine, \
                     [seamless] records_file = \"…/seamless/records.json\" in {} reads \
                     them from its records file.",
                    crate::config::shown("config.toml")
                )));
                self.checkpoint_off = Some(why);
            }
            Outcome::Failed(why) => {
                // the next reply tries again; said once a session
                if self.checkpoint_key.as_deref() == Some(key.as_str()) {
                    self.checkpoint_key = None;
                }
                if !self.checkpoint_warned {
                    self.checkpoint_warned = true;
                    self.messages.push(ChatEntry::System(format!(
                        "Checkpoint not saved: {why}. Tried again after the next reply."
                    )));
                }
            }
        }
    }

    /// `/checkpoint [list|save|start [N]]`.
    pub fn handle_checkpoint_command(&mut self, arg: Option<&str>) {
        let mut words = arg.unwrap_or("").split_whitespace();
        let verb = words.next().unwrap_or("list");
        let pick = words.next();
        let Some(dir) = self.checkpoint_dir() else {
            self.messages.push(ChatEntry::System(
                "Checkpoints need the saved chat (this session does not save it).".into(),
            ));
            return;
        };
        match verb {
            "list" | "ls" => self.list_checkpoints(&dir),
            "save" => {
                self.checkpoint_key = None;
                self.checkpoint_off = None;
                if self.wire_cache.base().is_none() {
                    self.messages.push(ChatEntry::System(
                        "No compaction of this chat is known yet: the server names one in its \
                         reply header after it has compacted."
                            .into(),
                    ));
                } else {
                    self.maybe_checkpoint();
                }
            }
            // Not the newest for a number that is none: it starts a new chat.
            "start" | "new" => match pick.map_or(Ok(1), str::parse::<usize>) {
                Ok(n) if n > 0 => self.start_from_checkpoint(&dir, n),
                _ => self
                    .messages
                    .push(ChatEntry::System(crate::app_commands::usage("/checkpoint"))),
            },
            other => self
                .messages
                .push(ChatEntry::System(crate::app_commands::unknown_sub(
                    "/checkpoint",
                    other,
                ))),
        }
    }

    fn list_checkpoints(&mut self, dir: &std::path::Path) {
        let all = checkpoint::list(dir);
        if all.is_empty() {
            let why = self
                .checkpoint_off
                .as_ref()
                .map_or(String::new(), |w| format!(" ({w})"));
            self.messages.push(ChatEntry::System(format!(
                "No checkpoints yet{why}. One is saved after each compaction the server makes \
                 of this chat."
            )));
            return;
        }
        let this = self.chat_store.as_ref().and_then(|s| s.chat_id());
        let mut out = format!("Checkpoints (newest first, {}):\n", dir.display());
        for (i, (_, cp)) in all.iter().take(10).enumerate() {
            let mine = if cp.chat.is_some() && cp.chat == this {
                " · this chat"
            } else {
                ""
            };
            let lost = all
                .get(i + 1)
                .map(|(_, older)| checkpoint::lost_sections(cp, older))
                .filter(|l| !l.is_empty())
                .map_or(String::new(), |l| format!(" · lost: {}", l.join(", ")));
            out.push_str(&format!("  {}. {}{mine}{lost}\n", i + 1, cp.line()));
        }
        if all.len() > 10 {
            out.push_str(&format!("  … and {} older\n", all.len() - 10));
        }
        out.push_str(
            "/checkpoint start [N] begins a new chat from one (the newest by default): its \
             memory, and when it is this chat's newest, the messages that followed it.",
        );
        self.messages.push(ChatEntry::System(out));
    }

    /// A new chat from checkpoint `n` (1 = newest).
    fn start_from_checkpoint(&mut self, dir: &std::path::Path, n: usize) {
        if !self.idle() {
            self.messages.push(ChatEntry::System(
                "/checkpoint start: wait for the turn to end (or /stop it) first.".into(),
            ));
            return;
        }
        let all = checkpoint::list(dir);
        let Some((path, cp)) = all.get(n.saturating_sub(1)).cloned() else {
            self.messages.push(ChatEntry::System(format!(
                "/checkpoint start: there is no checkpoint {n} ({} saved).",
                all.len()
            )));
            return;
        };
        let messages = cp.messages();
        if messages.is_empty() {
            self.messages.push(ChatEntry::System(format!(
                "/checkpoint start: {} holds no messages to start from.",
                path.display()
            )));
            return;
        }
        // The messages that followed it, while the server's newest
        // compaction of this very chat is this one: its view exactly.
        let from = match self.wire_cache.base() {
            Some(b) if b.key == cp.key => {
                self.wire_cache.conversation_index(b.k, &self.conversation)
            }
            _ => None,
        };
        let tail: Vec<crate::api::types::Message> = match from {
            Some(f) if f <= self.conversation.len() => self.conversation[f..].to_vec(),
            _ => Vec::new(),
        };
        self.handle_checkpoint_clear();
        let (memory, followed) = (messages.len(), tail.len());
        for m in messages.into_iter().chain(tail) {
            self.conversation.push(m);
        }
        self.context_revision += 1;
        let rest = if followed > 0 {
            format!(" and the {followed} messages that followed it")
        } else {
            String::new()
        };
        self.messages.push(ChatEntry::System(format!(
            "New chat from checkpoint {}: its memory ({memory} messages){rest}. The old chat is \
             saved as it was.",
            cp.line()
        )));
    }

    /// `/clear`, as the command does it.
    fn handle_checkpoint_clear(&mut self) {
        self.handle_slash_command("/clear");
    }

    /// Whether a request should stop when the server has lost its base, so
    /// that [`Self::carry_over`] can put a checkpoint in its place (once a
    /// base).
    pub(crate) fn may_carry_over(&self) -> bool {
        self.config.seamless.checkpoints
            && self.chat_store.is_some()
            && self
                .wire_cache
                .base()
                .is_some_and(|b| self.carry_tried.as_deref() != Some(b.key.as_str()))
    }

    /// The server does not hold the compaction this chat's requests build on
    /// (a new or restarted server, another model): instead of the whole
    /// history, which it would summarise from the start (4.9M tokens, about
    /// three hours, on 26 Dec 2026), send the newest checkpoint that stands
    /// for the start of this very conversation, and what followed it. The
    /// chat itself is not changed. Whether one was found.
    pub(crate) fn carry_over(&mut self) -> bool {
        let lost = self.wire_cache.base();
        self.carry_tried = lost.as_ref().map(|b| b.key.clone());
        let Some(dir) = self.checkpoint_dir() else {
            return false;
        };
        let ids = self.conversation.ids().to_vec();
        let wire = self.wire_cache.build(&ids, &self.conversation);
        let len = self.conversation.len();
        let picked = checkpoint::list(&dir).into_iter().find_map(|(_, cp)| {
            let from = match (cp.prefix, cp.from) {
                (Some(p), Some(f))
                    if crate::api::wire::WireCache::prefix_of(&wire, cp.k) == Some(p) =>
                {
                    Some(f)
                }
                // saved before checkpoints were marked: the lost base itself
                _ => lost
                    .as_ref()
                    .filter(|b| {
                        b.key == cp.key
                            && b.k == cp.k
                            && crate::api::wire::WireCache::prefix_of(&wire, b.k)
                                == Some(b.prefix())
                    })
                    .and_then(|b| self.wire_cache.conversation_index(b.k, &self.conversation)),
            }?;
            let memory = cp.messages();
            (!memory.is_empty() && from >= 1 && from <= len).then_some((cp, from, memory))
        });
        let Some((cp, from, memory)) = picked else {
            return false;
        };
        self.wire_cache.carry(crate::api::wire::SavedCarry {
            key: cp.key.clone(),
            from,
            memory,
        });
        self.context_revision += 1;
        self.messages.push(ChatEntry::System(format!(
            "The server does not hold this chat's compaction (a new or restarted server). \
             Sending checkpoint {} in its place, with the {} messages after it, instead of the \
             whole history ({len} messages) for it to summarise from the start. The chat here \
             is unchanged.",
            cp.line(),
            len - from
        )));
        true
    }
}

/// Fetch the record of compaction `key` (the server, else its records file)
/// and save it in `dir`.
async fn fetch_and_save(
    client: &ApiClient,
    key: &str,
    records: &str,
    dir: PathBuf,
    keep: usize,
    chat: Option<String>,
    (k, prefix, from): (usize, u64, Option<usize>),
) -> Outcome {
    if checkpoint::saved(&dir, key) {
        return Outcome::Already;
    }
    let (mut record, mut why, mut unsupported) = (None, String::new(), false);
    match client.seamless_record(key).await {
        Ok(Some(v)) => record = Some(v),
        Ok(None) => {
            why = "the server does not hand out its compactions (GET /v1/seamless/base/KEY \
                   answered 404)"
                .into();
            unsupported = true;
        }
        Err(e) => why = format!("GET /v1/seamless/base/KEY: {e}"),
    }
    if record.is_none() && !records.trim().is_empty() {
        let path = crate::checkpoint::expand_home(records.trim());
        let key = key.to_string();
        let read =
            tokio::task::spawn_blocking(move || -> Result<Option<serde_json::Value>, String> {
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let all: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                Ok(checkpoint::find_record(&all, &key))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        match read {
            Ok(Some(v)) => record = Some(v),
            // written after the reply: the next one finds it
            Ok(None) => return Outcome::Failed("not in the records file yet".into()),
            Err(e) => return Outcome::Failed(e),
        }
    }
    let Some(record) = record else {
        return if unsupported {
            Outcome::Unsupported(why)
        } else {
            Outcome::Failed(why)
        };
    };
    let Some(mut cp) = Checkpoint::from_record(record, chat) else {
        return Outcome::Failed("the record has no key, k or messages".into());
    };
    // what the record's `k` messages were as this chat sent them
    if cp.k == k {
        cp.prefix = Some(prefix);
        cp.from = from;
    }
    let saved = tokio::task::spawn_blocking(move || {
        let r = checkpoint::save(&dir, &cp, keep);
        let lost = checkpoint::list(&dir)
            .get(1)
            .map(|(_, older)| checkpoint::lost_sections(&cp, older))
            .unwrap_or_default();
        r.map(|path| (path, cp, lost))
    })
    .await;
    match saved {
        Ok(Ok((path, cp, lost))) => {
            let lost = if lost.is_empty() {
                String::new()
            } else {
                format!(". It lost sections the one before had: {}", lost.join(", "))
            };
            Outcome::Saved(format!(
                "Checkpoint saved: {} ({}){lost}",
                cp.line(),
                path.with_extension("md").display()
            ))
        }
        Ok(Err(e)) => Outcome::Failed(e.to_string()),
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;
    use serde_json::json;

    const KEY: &str = "b883e4da74cabe0937a826c87fee39055d5b448148a90960fb8d4db86135d5fc";

    fn app_in(dir: &std::path::Path) -> App {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let mut a = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        a.chat_store = Some(crate::resume::ChatStore::new(
            dir,
            std::path::Path::new("/p"),
        ));
        a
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

    fn record(k: usize) -> serde_json::Value {
        json!({"key": KEY, "k": k, "n": 108, "created": 1_798_215_997.0, "memory_tokens": 7009,
               "replacement": [{"role": "system", "content": "old system"},
                               {"role": "user", "content": "Working memory:\n## Facts\n- x"}]})
    }

    #[test]
    fn a_new_chat_starts_from_the_memory_and_what_followed_it() {
        let d = tempfile::tempdir().unwrap();
        let mut a = app_in(d.path());
        let head = a.conversation.len();
        for i in 0..4 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("m{i}")));
        }
        // the server compacted all but the last two messages
        let k = a.conversation.len() - 2;
        let ids = a.conversation.ids().to_vec();
        let wire = a.wire_cache.build(&ids, &a.conversation);
        wire.learn(
            "u",
            &format!("compacted; replaced={k}; prompt=9; base={KEY}"),
        );
        let cp = Checkpoint::from_record(record(k), None).unwrap();
        checkpoint::save(&a.checkpoint_dir().unwrap(), &cp, 10).unwrap();

        a.handle_checkpoint_command(Some("start"));
        let texts: Vec<_> = a.conversation[head..]
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(texts, ["Working memory:\n## Facts\n- x", "m2", "m3"]);
        assert!(a.wire_cache.base().is_none(), "a new chat: no base");
        // another chat's (or an older) checkpoint: the memory alone
        a.handle_checkpoint_command(Some("start 1"));
        assert_eq!(a.conversation.len(), head + 1);
        a.handle_checkpoint_command(Some("start 5"));
        assert!(
            matches!(a.messages.last(), Some(ChatEntry::System(t)) if t.contains("no checkpoint 5"))
        );
    }

    #[test]
    fn checkpoints_the_server_cannot_give_are_not_asked_for_again() {
        let d = tempfile::tempdir().unwrap();
        let mut a = app_in(d.path());
        a.checkpoint_key = Some(KEY.into());
        a.checkpoint_done(KEY.into(), Outcome::Failed("busy".into()));
        assert_eq!(a.checkpoint_key, None, "tried again after the next reply");
        let shown = a.messages.len();
        a.checkpoint_done(KEY.into(), Outcome::Failed("busy".into()));
        assert_eq!(a.messages.len(), shown, "said once");
        a.checkpoint_done(KEY.into(), Outcome::Unsupported("404".into()));
        assert_eq!(a.checkpoint_off.as_deref(), Some("404"));
    }

    #[tokio::test]
    async fn without_the_endpoint_the_records_file_is_read() {
        let d = tempfile::tempdir().unwrap();
        let records = d.path().join("records.json");
        std::fs::write(&records, serde_json::to_vec(&json!([record(40)])).unwrap()).unwrap();
        let client = ApiClient::new(crate::config::settings::ServerConfig {
            name: "t".into(),
            url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
        });
        let dir = d.path().join("checkpoints");
        let got = fetch_and_save(
            &client,
            KEY,
            records.to_str().unwrap(),
            dir.clone(),
            5,
            None,
            (40, 7, Some(40)),
        )
        .await;
        assert!(
            matches!(got, Outcome::Saved(ref l) if l.contains("compaction 108")),
            "{got:?}"
        );
        let again = fetch_and_save(
            &client,
            KEY,
            records.to_str().unwrap(),
            dir.clone(),
            5,
            None,
            (40, 7, Some(40)),
        )
        .await;
        assert!(matches!(again, Outcome::Already));
        let other = "c".repeat(64);
        let missing = fetch_and_save(
            &client,
            &other,
            records.to_str().unwrap(),
            dir,
            5,
            None,
            (40, 7, None),
        )
        .await;
        assert!(matches!(missing, Outcome::Failed(_)));
    }

    /// A chat the server compacted (all but the last `tail` messages), with a
    /// checkpoint of that compaction saved the way `maybe_checkpoint` saves
    /// it (`marked`) or as 0.5.79 did.
    fn compacted_chat(d: &std::path::Path, tail: usize, marked: bool) -> (App, usize) {
        let mut a = app_in(d);
        for i in 0..10 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("m{i}")));
        }
        let k = a.conversation.len() - tail;
        let ids = a.conversation.ids().to_vec();
        let wire = a.wire_cache.build(&ids, &a.conversation);
        wire.learn(
            "u",
            &format!("compacted; replaced={k}; prompt=9; base={KEY}"),
        );
        let mut cp = Checkpoint::from_record(record(k), None).unwrap();
        if marked {
            let b = a.wire_cache.base().unwrap();
            cp.prefix = Some(b.prefix());
            cp.from = a.wire_cache.conversation_index(b.k, &a.conversation);
        }
        checkpoint::save(&a.checkpoint_dir().unwrap(), &cp, 10).unwrap();
        (a, k)
    }

    fn sent_texts(a: &mut App) -> Vec<String> {
        a.conversation_request(None)
            .wire
            .unwrap()
            .messages
            .iter()
            .map(|w| {
                let v: serde_json::Value = serde_json::from_str(w).unwrap();
                v["content"].as_str().unwrap_or("").to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_server_without_the_compaction_gets_the_checkpoint_not_the_whole_chat() {
        for marked in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let (mut a, k) = compacted_chat(d.path(), 3, marked);
            let before: Vec<_> = a.conversation.iter().cloned().collect();
            assert!(a.conversation_request(None).wire.unwrap().carry_on_lost);
            a.handle_stream_failed(crate::api::wire::CARRY_OVER.into());
            let carried = a.wire_cache.carried().expect("carried over").clone();
            assert_eq!(carried.from, k);
            assert!(a.wire_cache.base().is_none());
            let texts = sent_texts(&mut a);
            let head = usize::from(a.conversation[0].role == "system");
            assert_eq!(
                texts[head..],
                ["Working memory:\n## Facts\n- x", "m7", "m8", "m9"],
                "marked: {marked}"
            );
            let after: Vec<_> = a.conversation.iter().cloned().collect();
            assert_eq!(before.len(), after.len(), "the chat itself is not changed");
            assert!(a.messages.iter().any(
                |m| matches!(m, ChatEntry::System(s) if s.contains("instead of the whole history"))
            ));
        }
    }

    #[tokio::test]
    async fn without_a_checkpoint_the_whole_chat_goes_once() {
        let d = tempfile::tempdir().unwrap();
        let mut a = app_in(d.path());
        for i in 0..6 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("m{i}")));
        }
        let ids = a.conversation.ids().to_vec();
        let wire = a.wire_cache.build(&ids, &a.conversation);
        wire.learn("u", &format!("compacted; replaced=4; prompt=9; base={KEY}"));
        a.handle_stream_failed(crate::api::wire::CARRY_OVER.into());
        assert!(a.wire_cache.carried().is_none());
        assert!(!a.may_carry_over(), "not asked again for this base");
        assert!(a.messages.iter().any(
            |m| matches!(m, ChatEntry::System(s) if s.contains("no checkpoint of this chat"))
        ));
    }

    #[test]
    fn a_checkpoint_of_other_messages_is_not_carried_over() {
        let d = tempfile::tempdir().unwrap();
        let (mut a, _) = compacted_chat(d.path(), 3, true);
        // another conversation under the same base key: its prefix differs
        let n = a.conversation.len();
        a.conversation.truncate(1);
        for i in 0..n - 1 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("other {i}")));
        }
        assert!(!a.carry_over());
        // nor one saved before checkpoints were marked
        let d = tempfile::tempdir().unwrap();
        let (mut a, _) = compacted_chat(d.path(), 3, false);
        a.conversation.truncate(1);
        for i in 0..n - 1 {
            a.conversation
                .push(msg(["user", "assistant"][i % 2], &format!("other {i}")));
        }
        assert!(!a.carry_over());
    }
}
