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

/// Fetch the transcript for a session, concatenated role-prefixed for the LLM.
pub fn load_transcript(store: &Store, session_id: i64) -> Result<String, MemoryError> {
    let conn = store.conn();
    let guard = conn.lock().expect("poisoned");
    let mut stmt =
        guard.prepare("SELECT role, content FROM chunks WHERE session_id = ? ORDER BY seq")?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = String::new();
    for (role, content) in rows {
        out.push_str(&role);
        out.push_str(": ");
        out.push_str(&content);
        out.push_str("\n\n");
    }
    Ok(out)
}

/// Nearest neighbours looked at when checking for a duplicate.
const DEDUP_CANDIDATES: i64 = 20;

/// An existing memory of the same kind that says the same thing: identical
/// text, or cosine similarity >= DEDUP_THRESHOLD.
///
/// The KNN query must not be joined with `memories`: SQLite then walks
/// `memories` by kind and probes the vector table per row, so `LIMIT 1` is the
/// first memory of that kind instead of the nearest one.
fn find_duplicate(
    conn: &rusqlite::Connection,
    kind: Kind,
    content: &str,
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

    let mut knn = conn.prepare(
        "SELECT rowid, distance FROM memories_vec
         WHERE knn_match(distance, vector_from_json(?, 'float4'))
         LIMIT ?",
    )?;
    let hits: Vec<(i64, f64)> = knn
        .query_map(params![serde_json::to_string(v)?, DEDUP_CANDIDATES], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    for (id, distance) in hits {
        // cosine distance in sqlite-vector-rs is 1 - similarity
        if (1.0 - distance as f32) < DEDUP_THRESHOLD {
            continue;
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

/// Insert or bump an extracted memory.
pub fn upsert_extracted(
    store: Arc<Store>,
    kind: Kind,
    content: String,
    emb: Option<Vec<f32>>,
) -> Result<(), MemoryError> {
    let conn = store.conn();
    let mut guard = conn.lock().expect("poisoned");
    let ts = now();

    let dup_id = find_duplicate(&guard, kind, &content, emb.as_deref())?;

    let tx = guard.transaction()?;
    if let Some(id) = dup_id {
        tx.execute(
            "UPDATE memories SET updated_at = ?, use_count = use_count + 1 WHERE id = ?",
            params![ts, id],
        )?;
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
            tx.execute(
                "INSERT INTO memories_vec(rowid, vector)
                 VALUES (?, vector_from_json(?, 'float4'))",
                params![id, serde_json::to_string(&v).unwrap()],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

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
    let transcript = {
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
        max_tokens: None,
        chat_template_kwargs: None,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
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
    let (sent, buf) = tokio::join!(api.chat_stream(req, tx), collect);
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
        tokio::task::spawn_blocking(move || upsert_extracted(t, kind, content, emb))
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
        let s = Store::open(
            crate::memory::types::Scope::Project,
            d.path().join("m.db"),
            "test",
            3,
        )
        .unwrap();
        (d, Arc::new(s))
    }

    fn add(s: &Arc<Store>, kind: Kind, text: &str, v: Option<[f32; 3]>) -> i64 {
        upsert_extracted(Arc::clone(s), kind, text.into(), v.map(|v| v.to_vec())).unwrap();
        s.conn()
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
            .unwrap()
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
