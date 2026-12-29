//! End-of-session extraction: ask the model to mine durable memories from
//! a transcript, dedupe against existing memories, insert the survivors.

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::api::client::ApiClient;
use crate::api::types::{ChatRequest, Message};
use crate::memory::embed::EmbeddingClient;
use crate::memory::store::Store;
use crate::memory::types::{Kind, MemoryError, Source, now};
use crate::memory::vectors::{self, Table};

pub const EXTRACTION_PROMPT: &str = "\
You analyse a chat transcript and extract DURABLE facts worth remembering \
across future conversations. Do NOT extract ephemeral task state, transient \
debugging details, or temporary context. Return STRICT JSON: a top-level \
object with two fields — `title` (short string, or null) and `memories` (array). \
Each memory has `content` (string) and `kind` (one of: user, feedback, project, \
reference). If nothing durable, return {\"title\": null, \"memories\": []}. \
Output ONLY the JSON — no prose.";

pub const DEDUP_THRESHOLD: f32 = 0.92;

#[derive(Deserialize, Serialize)]
pub struct ExtractedPayload {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub memories: Vec<Extracted>,
}

#[derive(Deserialize, Serialize)]
pub struct Extracted {
    pub content: String,
    pub kind: String,
}

pub fn parse_payload(raw: &str) -> Option<ExtractedPayload> {
    // Tolerate models that wrap JSON in ```json fences.
    let trimmed = raw.trim();
    let body = if let Some(stripped) = trimmed.strip_prefix("```json") {
        stripped
            .trim_start_matches('\n')
            .trim_end_matches("```")
            .trim()
    } else if let Some(stripped) = trimmed.strip_prefix("```") {
        stripped
            .trim_start_matches('\n')
            .trim_end_matches("```")
            .trim()
    } else {
        trimmed
    };
    serde_json::from_str::<ExtractedPayload>(body).ok()
}

/// The most of a session one extraction reads: its newest passages. A
/// chat that runs for months is extracted a part at a time (each /exit or
/// restart), never all at once: that request would not fit.
pub const EXTRACT_MAX_CHARS: usize = 120_000;

/// `meta` key: the last passage (seq) of a session already extracted.
pub fn extracted_key(session_id: i64) -> String {
    format!("extracted_seq:{session_id}")
}

/// A session's passages not extracted yet, role-prefixed for the model:
/// the newest of them, up to [`EXTRACT_MAX_CHARS`]. Also the last seq read.
pub fn load_transcript(
    store: &Store,
    session_id: i64,
) -> Result<(String, Option<i64>), MemoryError> {
    let conn = store.conn();
    let guard = conn.lock().expect("poisoned");
    let after: i64 = guard
        .query_row(
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = ?",
            params![extracted_key(session_id)],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(-1);
    let mut stmt = guard.prepare(
        "SELECT seq, role, content FROM chunks WHERE session_id = ? AND seq > ? ORDER BY seq DESC",
    )?;
    let mut rows = stmt.query(params![session_id, after])?;
    let mut newest_first: Vec<(String, String)> = Vec::new();
    let mut last = None;
    let mut size = 0;
    while let Some(r) = rows.next()? {
        let (seq, role, content): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        last.get_or_insert(seq);
        size += role.len() + content.len() + 4;
        if size > EXTRACT_MAX_CHARS && !newest_first.is_empty() {
            break;
        }
        newest_first.push((role, content));
    }
    let mut out = String::new();
    for (role, content) in newest_first.into_iter().rev() {
        out.push_str(&role);
        out.push_str(": ");
        out.push_str(&content);
        out.push_str("\n\n");
    }
    Ok((out, last))
}

/// Characters of a session's passages not extracted yet.
pub fn pending_chars(store: &Store, session_id: i64) -> Result<usize, MemoryError> {
    let conn = store.conn();
    let guard = conn.lock().expect("poisoned");
    let n: i64 = guard.query_row(
        "SELECT COALESCE(SUM(length(content)), 0) FROM chunks
         WHERE session_id = ?1 AND seq > COALESCE(
             (SELECT CAST(v AS INTEGER) FROM meta WHERE k = ?2), -1)",
        params![session_id, extracted_key(session_id)],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}

/// Note that a session was extracted up to `seq`.
fn mark_extracted(store: &Store, session_id: i64, seq: i64) -> Result<(), MemoryError> {
    let conn = store.conn();
    let guard = conn.lock().expect("poisoned");
    guard.execute(
        "INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)",
        params![extracted_key(session_id), seq.to_string()],
    )?;
    Ok(())
}

/// An existing memory of the same kind that says the same thing: identical
/// text, or cosine similarity >= DEDUP_THRESHOLD.
fn find_duplicate(
    conn: &rusqlite::Connection,
    kind: Kind,
    content: &str,
    model: &str,
    emb: Option<&[f32]>,
) -> Result<Option<i64>, MemoryError> {
    let same_text = conn
        .query_row(
            "SELECT id FROM memories WHERE kind = ? AND content = ? LIMIT 1",
            params![kind.as_str(), content],
            |r| r.get(0),
        )
        .optional()?;
    let Some(v) = emb.filter(|v| !v.is_empty()) else {
        return Ok(same_text);
    };
    if same_text.is_some() {
        return Ok(same_text);
    }

    for (id, similarity) in vectors::search(conn, Table::Memories, model, v)? {
        if similarity < DEDUP_THRESHOLD {
            break; // best first
        }
        let same_kind = conn
            .query_row(
                "SELECT 1 FROM memories WHERE id = ? AND kind = ?",
                params![id, kind.as_str()],
                |_| Ok(()),
            )
            .optional()?;
        if same_kind.is_some() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Insert or bump an extracted memory. Returns its id, and whether it is
/// new (false: an existing one said the same).
pub fn upsert_extracted(
    store: Arc<Store>,
    kind: Kind,
    content: String,
    model: &str,
    emb: Option<Vec<f32>>,
) -> Result<(i64, bool), MemoryError> {
    let conn = store.conn();
    let mut guard = conn.lock().expect("poisoned");
    let ts = now();

    let dup_id = find_duplicate(&guard, kind, &content, model, emb.as_deref())?;

    let tx = guard.transaction()?;
    let saved = if let Some(id) = dup_id {
        tx.execute(
            "UPDATE memories SET updated_at = ?, use_count = use_count + 1 WHERE id = ?",
            params![ts, id],
        )?;
        (id, false)
    } else {
        tx.execute(
            "INSERT INTO memories(kind, content, source, created_at, updated_at,
                                   last_used_at, use_count)
             VALUES (?, ?, ?, ?, ?, ?, 0)",
            params![
                kind.as_str(),
                content,
                Source::Extracted.as_str(),
                ts,
                ts,
                ts
            ],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(v) = emb {
            vectors::put(&tx, Table::Memories, id, model, &v)?;
        }
        (id, true)
    };
    tx.commit()?;
    Ok(saved)
}

/// Longest extraction reply, in tokens.
const EXTRACTION_MAX_TOKENS: u32 = 2048;

/// High-level driver: load transcript, ask the model, parse, dedup, write.
/// Returns the extracted title (if any). Errors if the server failed (`Http`)
/// or its reply was not the JSON asked for (`BadExtraction`).
pub async fn run(
    api: &ApiClient,
    embed: &EmbeddingClient,
    store: Arc<Store>,
    global: Arc<Store>,
    session_id: i64,
    model_name: String,
) -> Result<Option<String>, MemoryError> {
    let (transcript, last_seq) = {
        let s = Arc::clone(&store);
        tokio::task::spawn_blocking(move || load_transcript(&s, session_id))
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??
    };
    if transcript.trim().is_empty() {
        return Ok(None);
    }

    let req = ChatRequest {
        model: model_name,
        messages: vec![
            Message {
                role: "system".into(),
                content: Some(EXTRACTION_PROMPT.into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            Message {
                role: "user".into(),
                content: Some(transcript),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        ],
        stream: true, // we buffer tokens below
        tools: None,
        think: false,
        // A few memories as JSON. Without a cap and with thinking left to
        // the server's default, strata thought for up to ~190k tokens.
        max_tokens: Some(EXTRACTION_MAX_TOKENS),
        chat_template_kwargs: None,
        reasoning_effort: crate::thinking::quiet_word(),
        reasoning_budget_tokens: None,
        wire: None,
    };

    // Joined, not spawned: a caller's timeout then also drops the request,
    // instead of leaving the server generating for nobody.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let collect = async {
        let mut buf = String::new();
        while let Some(ev) = rx.recv().await {
            if let crate::api::client::StreamEvent::Token(t) = ev {
                buf.push_str(&t);
            }
        }
        buf
    };
    // One-off: strata keeps no conversation checkpoint for it, so the
    // user's cached chats stay.
    let extra = serde_json::json!({"strata_checkpoint": false});
    let (sent, buf) = tokio::join!(api.chat_stream_with(req, extra, tx), collect);
    sent.map_err(|e| MemoryError::Http(format!("{e:#}")))?;

    let payload = parse_payload(&buf).ok_or(MemoryError::BadExtraction)?;

    // Global-vs-project kind routing: user & feedback go global;
    // project & reference go project.
    for m in payload.memories {
        let Some(kind) = Kind::parse(&m.kind) else {
            continue;
        };
        let target = match kind {
            Kind::User | Kind::Feedback => Arc::clone(&global),
            Kind::Project | Kind::Reference => Arc::clone(&store),
        };
        let emb = embed
            .embed(vec![m.content.clone()])
            .await?
            .and_then(|mut v| v.pop());
        let content = m.content;
        let t = Arc::clone(&target);
        let model = embed.model().to_string();
        tokio::task::spawn_blocking(move || upsert_extracted(t, kind, content, &model, emb))
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??;
    }
    if let Some(seq) = last_seq {
        let s = Arc::clone(&store);
        tokio::task::spawn_blocking(move || mark_extracted(&s, session_id, seq))
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??;
    }

    Ok(payload.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_json() {
        let s = r#"{"title":"hello","memories":[{"content":"x","kind":"user"}]}"#;
        let p = parse_payload(s).unwrap();
        assert_eq!(p.title.as_deref(), Some("hello"));
        assert_eq!(p.memories.len(), 1);
    }

    #[test]
    fn parse_fenced_json() {
        let s = "```json\n{\"memories\":[]}\n```";
        let p = parse_payload(s).unwrap();
        assert!(p.memories.is_empty());
    }

    #[test]
    fn parse_malformed_returns_none() {
        assert!(parse_payload("{").is_none());
        assert!(parse_payload("hello world").is_none());
    }

    fn store() -> (tempfile::TempDir, Arc<Store>) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(crate::memory::types::Scope::Project, d.path().join("m.db")).unwrap();
        (d, Arc::new(s))
    }

    fn add(s: &Arc<Store>, kind: Kind, text: &str, v: Option<[f32; 3]>) -> i64 {
        upsert_extracted(Arc::clone(s), kind, text.into(), "m", v.map(|v| v.to_vec())).unwrap();
        s.conn()
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn transcripts_are_read_from_where_the_last_extraction_ended_and_capped() {
        let (_d, s) = store();
        {
            let conn = s.conn();
            let g = conn.lock().unwrap();
            g.execute("INSERT INTO sessions(id, started_at) VALUES (1, 0)", [])
                .unwrap();
            let text = "w".repeat(10_000);
            for seq in 0..30 {
                g.execute(
                    "INSERT INTO chunks(session_id, seq, role, content, token_count, created_at)
                     VALUES (1, ?, 'user', ?, 1, 0)",
                    params![seq, format!("{seq}:{text}")],
                )
                .unwrap();
            }
        }
        let (t, last) = load_transcript(&s, 1).unwrap();
        assert_eq!(last, Some(29));
        assert!(t.len() <= EXTRACT_MAX_CHARS, "{}", t.len());
        assert!(t.ends_with(&format!("29:{}\n\n", "w".repeat(10_000))));
        assert!(!t.contains("user: 0:"), "the oldest left out");
        mark_extracted(&s, 1, 25).unwrap();
        let (t, last) = load_transcript(&s, 1).unwrap();
        assert_eq!(last, Some(29));
        assert!(t.starts_with("user: 26:"), "only what is new");
        mark_extracted(&s, 1, 29).unwrap();
        assert_eq!(load_transcript(&s, 1).unwrap(), (String::new(), None));
    }

    #[test]
    fn near_duplicate_found_when_not_the_first_of_its_kind() {
        let (_d, s) = store();
        assert_eq!(add(&s, Kind::Project, "a", Some([1.0, 0.0, 0.0])), 1);
        assert_eq!(add(&s, Kind::Project, "b", Some([0.0, 1.0, 0.0])), 2);
        assert_eq!(add(&s, Kind::Project, "b again", Some([0.0, 1.0, 0.05])), 2);
        assert_eq!(add(&s, Kind::Project, "c", Some([0.0, 0.0, 1.0])), 3);
    }

    #[test]
    fn duplicate_found_behind_a_nearer_memory_of_another_kind() {
        let (_d, s) = store();
        add(&s, Kind::User, "other kind", Some([0.0, 1.0, 0.0]));
        assert_eq!(add(&s, Kind::Project, "b", Some([0.0, 1.0, 0.1])), 2);
        assert_eq!(add(&s, Kind::Project, "b again", Some([0.0, 1.0, 0.0])), 2);
    }

    #[test]
    fn identical_text_is_a_duplicate_without_embeddings() {
        let (_d, s) = store();
        assert_eq!(add(&s, Kind::Project, "same", None), 1);
        assert_eq!(add(&s, Kind::Project, "same", None), 1);
        assert_eq!(add(&s, Kind::User, "same", None), 2);
    }
}
