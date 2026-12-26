//! Checkpoints: the server's compactions of a chat, kept as files.
//!
//! A seamless server (strata) replaces the first `k` messages of a chat by
//! its own memory of them. Each new compaction is fetched
//! (`GET /v1/seamless/base/KEY`, or the server's `records.json` on this
//! machine) and saved in the project's chat folder as
//! `checkpoints/<time>-n<N>-<key>.json` (the record as the server keeps it)
//! with a `.md` next to it for reading. `/checkpoint start` begins a new
//! chat from one: its memory, and the messages that followed it when it is
//! this chat's.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::types::Message;

/// One compaction, as saved.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    pub key: String,
    /// The messages it stands for, from the start of the chat.
    pub k: usize,
    /// The server's compaction number.
    pub n: Option<u64>,
    /// When the server made it (seconds since 1970).
    pub created: Option<f64>,
    pub memory_tokens: Option<u64>,
    /// The chat it was made for (the chat folder's name).
    pub chat: Option<String>,
    /// The signature of the first `k` messages as they were sent
    /// (`WireCache::prefix_of`): a carry-over checks them first.
    pub prefix: Option<u64>,
    /// The conversation index those `k` end at (more than `k` when the chat
    /// was itself sent with carried-over memory).
    pub from: Option<usize>,
    /// The messages that stand for the first `k`.
    pub replacement: Vec<Value>,
    /// The whole record, as the server keeps it.
    pub record: Value,
}

impl Checkpoint {
    /// From a server record (`key`, `k`, `replacement`, numbers).
    pub fn from_record(record: Value, chat: Option<String>) -> Option<Checkpoint> {
        let key = record.get("key")?.as_str()?.to_string();
        let k = record.get("k")?.as_u64()? as usize;
        let replacement = record.get("replacement")?.as_array()?.clone();
        if key.is_empty() || k == 0 || replacement.is_empty() {
            return None;
        }
        let chat = chat.or_else(|| {
            record
                .get("chatus_chat")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        Some(Checkpoint {
            key,
            k,
            n: record.get("n").and_then(Value::as_u64),
            created: record.get("created").and_then(Value::as_f64),
            memory_tokens: record.get("memory_tokens").and_then(Value::as_u64),
            chat,
            prefix: record
                .get("chatus_prefix")
                .and_then(Value::as_str)
                .and_then(|h| u64::from_str_radix(h, 16).ok()),
            from: record
                .get("chatus_from")
                .and_then(Value::as_u64)
                .map(|f| f as usize),
            replacement,
            record,
        })
    }

    /// The memory: the text of the messages that are not system messages.
    pub fn memory_text(&self) -> String {
        self.replacement
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
            .filter_map(|m| text_of(m.get("content")?))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The memory's section headings ("Objectives", "Pending", ...).
    pub fn sections(&self) -> Vec<String> {
        self.memory_text()
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                let h = t.trim_start_matches('#');
                (h.len() < t.len() && h.starts_with(' '))
                    .then(|| h.split(" (").next().unwrap_or(h).trim().to_string())
            })
            .filter(|h| !h.is_empty())
            .collect()
    }

    /// The messages a new chat starts with: all but the system messages
    /// (the new chat has its own). Content in parts becomes its text.
    pub fn messages(&self) -> Vec<Message> {
        self.replacement
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
            .filter_map(|m| {
                serde_json::from_value::<Message>(m.clone())
                    .ok()
                    .or_else(|| {
                        Some(Message {
                            role: m.get("role")?.as_str()?.to_string(),
                            content: m.get("content").and_then(text_of),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        })
                    })
            })
            .collect()
    }

    fn when(&self) -> chrono::DateTime<chrono::Local> {
        self.created
            .and_then(|s| chrono::DateTime::from_timestamp(s as i64, 0))
            .map(|t| t.with_timezone(&chrono::Local))
            .unwrap_or_else(chrono::Local::now)
    }

    /// `20261225-040012-n108-b883e4da`.
    pub fn stem(&self) -> String {
        let n = self.n.map_or(String::new(), |n| format!("-n{n}"));
        format!(
            "{}{n}-{}",
            self.when().format("%Y%m%d-%H%M%S"),
            &self.key[..self.key.len().min(8)]
        )
    }

    /// One line for `/checkpoint`.
    pub fn line(&self) -> String {
        let n = self
            .n
            .map_or(String::new(), |n| format!(" · compaction {n}"));
        let tokens = self.memory_tokens.map_or(String::new(), |t| {
            format!(" · memory {} tokens", crate::api::context::short(t))
        });
        format!(
            "{}{n} · {} messages{tokens} · {} sections",
            self.when().format("%Y-%m-%d %H:%M"),
            self.k,
            self.sections().len()
        )
    }

    /// The `.md` for reading.
    pub fn markdown(&self) -> String {
        let mut out = format!("# Checkpoint {}\n\n", self.stem());
        out.push_str(&format!(
            "- made: {}\n- stands for the first {} messages\n",
            self.when().format("%Y-%m-%d %H:%M:%S %Z"),
            self.k
        ));
        if let Some(n) = self.n {
            out.push_str(&format!("- compaction number: {n}\n"));
        }
        if let Some(t) = self.memory_tokens {
            out.push_str(&format!("- memory: {t} tokens\n"));
        }
        if let Some(c) = &self.chat {
            out.push_str(&format!("- chat: {c}\n"));
        }
        out.push_str(&format!("- key: {}\n", self.key));
        for m in &self.replacement {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("?");
            if role == "system" {
                continue;
            }
            let text = m.get("content").and_then(text_of).unwrap_or_default();
            out.push_str(&format!(
                "\n---\n\n<!-- {role} -->\n\n{}\n",
                text.trim_end()
            ));
        }
        out
    }
}

fn text_of(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// `~/x` -> the home folder's `x`.
pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map_or_else(|| PathBuf::from(path), |h| h.join(rest)),
        None => PathBuf::from(path),
    }
}

/// The record with `key` in a strata `records.json` (a list of records).
pub fn find_record(records: &Value, key: &str) -> Option<Value> {
    records
        .as_array()?
        .iter()
        .find(|r| r.get("key").and_then(Value::as_str) == Some(key))
        .cloned()
}

/// Whether a checkpoint with this key is saved in `dir` already.
pub fn saved(dir: &Path, key: &str) -> bool {
    let tag = format!("-{}.json", &key[..key.len().min(8)]);
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(&tag))
    })
}

/// Write `cp` into `dir` (the record, and the `.md`), private to the user,
/// then keep only the newest `keep`. The path of the `.json`.
pub fn save(dir: &Path, cp: &Checkpoint, keep: usize) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut record = cp.record.clone();
    if let Some(o) = record.as_object_mut() {
        if let Some(chat) = &cp.chat {
            o.insert("chatus_chat".into(), Value::String(chat.clone()));
        }
        if let Some(p) = cp.prefix {
            o.insert("chatus_prefix".into(), Value::String(format!("{p:016x}")));
        }
        if let Some(f) = cp.from {
            o.insert("chatus_from".into(), Value::from(f as u64));
        }
    }
    let stem = cp.stem();
    let write = |name: String, bytes: &[u8]| -> std::io::Result<PathBuf> {
        let path = dir.join(name);
        let tmp = path.with_extension("tmp");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(path)
    };
    write(format!("{stem}.md"), cp.markdown().as_bytes())?;
    let path = write(
        format!("{stem}.json"),
        &serde_json::to_vec(&record).map_err(std::io::Error::other)?,
    )?;
    let all = list_paths(dir);
    for old in all.iter().skip(keep.max(1)) {
        let _ = std::fs::remove_file(old);
        let _ = std::fs::remove_file(old.with_extension("md"));
    }
    Ok(path)
}

/// The `.json` files in `dir`, newest first (names start with the time).
fn list_paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths.reverse();
    paths
}

pub fn load(path: &Path) -> Option<Checkpoint> {
    let record: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Checkpoint::from_record(record, None)
}

/// The checkpoints in `dir`, newest first.
pub fn list(dir: &Path) -> Vec<(PathBuf, Checkpoint)> {
    list_paths(dir)
        .into_iter()
        .filter_map(|p| load(&p).map(|c| (p, c)))
        .collect()
}

/// Sections the newest has lost against the one before it: a memory that
/// came out short is not one to start from.
pub fn lost_sections(newer: &Checkpoint, older: &Checkpoint) -> Vec<String> {
    let now = newer.sections();
    older
        .sections()
        .into_iter()
        .filter(|s| !now.contains(s))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "b883e4da74cabe0937a826c87fee39055d5b448148a90960fb8d4db86135d5fc";

    fn record(key: &str, n: u64, memory: &str) -> Value {
        json!({
            "key": key, "k": 3400, "strip_to": 3431, "n": n,
            "created": 1_798_215_997.6 + n as f64, "memory_tokens": 7009,
            "replacement": [
                {"role": "system", "content": "the system prompt"},
                {"role": "user", "content": memory},
                {"role": "user", "content": "Background task finished."}
            ]
        })
    }

    const MEMORY: &str = "Working memory carried over:\n## Objectives (at most 8)\n- trade\n## Facts\n- BTC 98k at 04:00\n## Pending\n- check";

    #[test]
    fn a_record_becomes_a_checkpoint_and_comes_back_from_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let cp = Checkpoint::from_record(record(KEY, 108, MEMORY), Some("chat-a".into())).unwrap();
        assert_eq!(cp.sections(), ["Objectives", "Facts", "Pending"]);
        assert_eq!(cp.messages().len(), 2, "the system copy is left out");
        assert!(cp.stem().ends_with("-n108-b883e4da"));
        assert!(!saved(dir.path(), KEY));
        let path = save(dir.path(), &cp, 10).unwrap();
        assert!(saved(dir.path(), KEY));
        let md = std::fs::read_to_string(path.with_extension("md")).unwrap();
        assert!(md.contains("## Facts") && !md.contains("the system prompt"));
        let back = load(&path).unwrap();
        assert_eq!(back.chat.as_deref(), Some("chat-a"));
        assert_eq!((back.k, back.n, back.key.as_str()), (3400, Some(108), KEY));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "chat content: private");
    }

    #[test]
    fn only_the_newest_are_kept_and_listed_first() {
        let dir = tempfile::tempdir().unwrap();
        for n in 1..=5u64 {
            let key = format!("{n:064x}");
            let cp = Checkpoint::from_record(record(&key, n, MEMORY), None).unwrap();
            save(dir.path(), &cp, 3).unwrap();
        }
        let got: Vec<Option<u64>> = list(dir.path()).iter().map(|(_, c)| c.n).collect();
        assert_eq!(got, [Some(5), Some(4), Some(3)]);
        let mds = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
            .count();
        assert_eq!(mds, 3);
    }

    #[test]
    fn a_memory_that_lost_sections_is_told() {
        let full = Checkpoint::from_record(record(KEY, 1, MEMORY), None).unwrap();
        let short = Checkpoint::from_record(
            record(KEY, 2, "## Objectives\n- trade\n## Pending\n- check"),
            None,
        )
        .unwrap();
        assert_eq!(lost_sections(&short, &full), ["Facts"]);
        assert!(lost_sections(&full, &short).is_empty());
    }

    #[test]
    fn records_are_found_by_key_and_bad_ones_refused() {
        let records = json!([record("aa", 1, MEMORY), record(KEY, 2, MEMORY)]);
        assert_eq!(find_record(&records, KEY).unwrap()["n"], 2);
        assert!(find_record(&records, "zz").is_none());
        assert!(
            Checkpoint::from_record(json!({"key": KEY, "k": 0, "replacement": [{}]}), None)
                .is_none()
        );
        assert!(
            Checkpoint::from_record(json!({"key": KEY, "k": 5, "replacement": []}), None).is_none()
        );
    }
}
