//! Long-term memory: curated facts + conversation archive.

pub mod types;

mod chunk;
mod commands;
mod embed;
mod extract;
mod retrieval;
mod schema;
mod store;
pub mod vector_ext;

use std::path::Path;
use std::sync::Arc;

use rusqlite::params;

pub use commands::{Command, parse as parse_command, save_ack};
pub use types::{Kind, MemoryError, Paths, RetrievedItem, Scope};

use crate::config::settings::{AppConfig, ServerConfig};
use crate::memory::embed::EmbeddingClient;
use crate::memory::store::{Store, default_paths};
use crate::memory::types::now;

/// Unparseable extraction replies before a session is given up on.
const MAX_BAD_EXTRACTIONS: i64 = 3;

fn bad_extraction_key(session_id: i64) -> String {
    format!("bad_extractions:{session_id}")
}

/// Public facade. All app-side interactions go through this type.
pub struct MemoryService {
    global: Arc<Store>,
    project: Arc<Store>,
    embed: EmbeddingClient,
    top_n: usize,
    decay_half_life_days: u32,
    chunk_limits: crate::memory::chunk::ChunkLimits,
    #[allow(dead_code)]
    embedding_dim: i64,
}

impl MemoryService {
    pub async fn open(config: &AppConfig, project_dir: &Path) -> Result<Self, MemoryError> {
        if !config.memory.enabled {
            return Err(MemoryError::Disabled("memory.enabled = false".into()));
        }
        if config.memory.embedding_model.is_empty() {
            return Err(MemoryError::Disabled(
                "memory.embedding_model not set".into(),
            ));
        }
        let server: ServerConfig = config
            .servers
            .get(&config.memory.embedding_server)
            .cloned()
            .ok_or_else(|| {
                MemoryError::Disabled(format!(
                    "memory.embedding_server '{}' not in [servers]",
                    config.memory.embedding_server
                ))
            })?;

        let embed = EmbeddingClient::new(server, config.memory.embedding_model.clone())
            .with_max_chars(config.memory.embed_max_chars);

        // Probe the embedding dim once at startup by embedding a trivial string.
        // Failure here disables memory for the session.
        let probe = embed.embed(vec!["probe".into()]).await?;
        let dim = match probe {
            Some(vs) if !vs.is_empty() && !vs[0].is_empty() => vs[0].len() as i64,
            _ => return Err(MemoryError::Disabled("embedding probe failed".into())),
        };

        let mut paths: Paths = default_paths(project_dir);
        if let Some(ref g) = config.memory.global_db {
            paths.global_db = g.clone();
        }
        let global = Arc::new(Store::open(
            Scope::Global,
            paths.global_db,
            &config.memory.embedding_model,
            dim,
        )?);
        let project = Arc::new(Store::open(
            Scope::Project,
            paths.project_db,
            &config.memory.embedding_model,
            dim,
        )?);

        Ok(Self {
            global,
            project,
            embed,
            top_n: config.memory.top_n,
            decay_half_life_days: config.memory.decay_half_life_days,
            chunk_limits: crate::memory::chunk::ChunkLimits {
                window_words: config.memory.chunk_words,
                overlap_words: config.memory.chunk_overlap,
                max_chars: config.memory.embed_max_chars,
            },
            embedding_dim: dim,
        })
    }

    #[allow(dead_code)]
    pub fn embedding_dim(&self) -> i64 {
        self.embedding_dim
    }

    /// Save a curated memory. Writes into the requested scope.
    pub async fn save(
        &self,
        content: String,
        kind: Kind,
        scope: Scope,
    ) -> Result<i64, MemoryError> {
        let emb = self
            .embed
            .embed(vec![content.clone()])
            .await?
            .and_then(|mut v| v.pop());

        let store = match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        };

        let emb_json = emb.as_ref().map(|v| serde_json::to_string(v).unwrap());

        tokio::task::spawn_blocking(move || -> Result<i64, MemoryError> {
            let conn = store.conn();
            let mut guard = conn.lock().expect("poisoned");
            let tx = guard.transaction()?;
            let ts = now();
            tx.execute(
                "INSERT INTO memories(kind, content, source, created_at, updated_at,
                                       last_used_at, use_count)
                 VALUES (?, ?, 'user_command', ?, ?, ?, 0)",
                params![kind.as_str(), content, ts, ts, ts],
            )?;
            let id: i64 = tx.last_insert_rowid();
            if let Some(ref json) = emb_json {
                tx.execute(
                    "INSERT INTO memories_vec(rowid, vector)
                     VALUES (?, vector_from_json(?, 'float4'))",
                    params![id, json],
                )?;
            }
            tx.commit()?;
            Ok(id)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    pub async fn forget(&self, id: i64, scope: Scope) -> Result<bool, MemoryError> {
        let store = match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        };
        tokio::task::spawn_blocking(move || -> Result<bool, MemoryError> {
            let conn = store.conn();
            let mut guard = conn.lock().expect("poisoned");
            let tx = guard.transaction()?;
            // Delete from vec first; FTS is handled by triggers on memories.
            tx.execute("DELETE FROM memories_vec WHERE rowid = ?", params![id])?;
            let n = tx.execute("DELETE FROM memories WHERE id = ?", params![id])?;
            tx.commit()?;
            Ok(n > 0)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    pub async fn list(
        &self,
        scope: Scope,
        limit: usize,
    ) -> Result<Vec<crate::memory::types::Memory>, MemoryError> {
        use crate::memory::types::{Kind, Memory, Source};
        let store = match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        };
        tokio::task::spawn_blocking(move || -> Result<Vec<Memory>, MemoryError> {
            let conn = store.conn();
            let guard = conn.lock().expect("poisoned");
            let mut stmt = guard.prepare(
                "SELECT id, kind, content, source, created_at, updated_at, last_used_at, use_count
                 FROM memories ORDER BY last_used_at DESC LIMIT ?",
            )?;
            let rows = stmt.query_map(params![limit as i64], |r| {
                Ok(Memory {
                    id: r.get(0)?,
                    kind: Kind::parse(&r.get::<_, String>(1)?).unwrap_or(Kind::Project),
                    content: r.get(2)?,
                    source: if r.get::<_, String>(3)? == "extracted" {
                        Source::Extracted
                    } else {
                        Source::UserCommand
                    },
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                    last_used_at: r.get(6)?,
                    use_count: r.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// Test support: (archived chunks, chunk vectors) in a scope's DB.
    #[doc(hidden)]
    pub async fn __test_chunk_and_vector_counts(&self, scope: Scope) -> (i64, i64) {
        let store = match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        };
        tokio::task::spawn_blocking(move || {
            let conn = store.conn();
            let g = conn.lock().expect("poisoned");
            let n = |sql: &str| g.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
            (
                n("SELECT count(*) FROM chunks"),
                n("SELECT count(*) FROM chunks_vec"),
            )
        })
        .await
        .expect("join")
    }

    /// Starts a new session row in the project DB. Returns session_id.
    pub async fn begin_session(
        &self,
        server: Option<String>,
        model: Option<String>,
    ) -> Result<i64, MemoryError> {
        let store = Arc::clone(&self.project);
        tokio::task::spawn_blocking(move || -> Result<i64, MemoryError> {
            let conn = store.conn();
            let guard = conn.lock().expect("poisoned");
            guard.execute(
                "INSERT INTO sessions(started_at, server, model) VALUES (?, ?, ?)",
                params![now(), server, model],
            )?;
            Ok(guard.last_insert_rowid())
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// Archive one user or assistant message. Chunks the content, embeds each
    /// chunk, writes all rows in a single transaction. Fire-and-forget caller
    /// convention: errors log and are swallowed at the App level.
    pub async fn archive_turn(
        &self,
        session_id: i64,
        role: &str,
        content: String,
    ) -> Result<(), MemoryError> {
        let chunks = crate::memory::chunk::split_with(&content, self.chunk_limits);
        if chunks.is_empty() {
            return Ok(());
        }

        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let embs = self.embed.embed(texts.clone()).await?;

        let store = Arc::clone(&self.project);
        let role = role.to_string();
        let token_counts: Vec<i64> = chunks.iter().map(|c| c.token_count as i64).collect();

        tokio::task::spawn_blocking(move || -> Result<(), MemoryError> {
            let conn = store.conn();
            let mut guard = conn.lock().expect("poisoned");
            let tx = guard.transaction()?;

            // Next seq within session.
            let next_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), -1) + 1 FROM chunks WHERE session_id = ?",
                params![session_id],
                |r| r.get(0),
            )?;

            for (i, text) in texts.iter().enumerate() {
                tx.execute(
                    "INSERT INTO chunks(session_id, seq, role, content, token_count, created_at)
                     VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        session_id,
                        next_seq + i as i64,
                        role,
                        text,
                        token_counts[i],
                        now()
                    ],
                )?;
                let id = tx.last_insert_rowid();
                // an empty vector = that chunk alone failed to embed: FTS only
                if let Some(ref vs) = embs
                    && let Some(v) = vs.get(i)
                    && !v.is_empty()
                {
                    let json = serde_json::to_string(v).unwrap();
                    tx.execute(
                        "INSERT INTO chunks_vec(rowid, vector)
                         VALUES (?, vector_from_json(?, 'float4'))",
                        params![id, json],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// Mark a session ended. Called from end-of-session path before extraction.
    pub async fn end_session_mark(
        &self,
        session_id: i64,
        title: Option<String>,
    ) -> Result<(), MemoryError> {
        let store = Arc::clone(&self.project);
        tokio::task::spawn_blocking(move || -> Result<(), MemoryError> {
            let conn = store.conn();
            let guard = conn.lock().expect("poisoned");
            guard.execute(
                "UPDATE sessions SET ended_at = ?, title = COALESCE(?, title) WHERE id = ?",
                params![now(), title, session_id],
            )?;
            guard.execute(
                "DELETE FROM meta WHERE k = ?",
                params![bad_extraction_key(session_id)],
            )?;
            Ok(())
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    pub async fn recall(&self, query: &str) -> Result<Vec<RetrievedItem>, MemoryError> {
        use crate::memory::retrieval::retrieve_from;

        // Embed query (optional)
        let q_vec = self
            .embed
            .embed(vec![query.to_string()])
            .await?
            .and_then(|mut v| v.pop());

        let g = Arc::clone(&self.global);
        let p = Arc::clone(&self.project);
        let query = query.to_string();
        let top_n = self.top_n;
        let hl = self.decay_half_life_days;

        let (mut g_items, mut p_items) = tokio::task::spawn_blocking(
            move || -> Result<(Vec<RetrievedItem>, Vec<RetrievedItem>), MemoryError> {
                let g_items = retrieve_from(&g, &query, q_vec.as_deref(), top_n, hl)?;
                let p_items = retrieve_from(&p, &query, q_vec.as_deref(), top_n, hl)?;
                Ok((g_items, p_items))
            },
        )
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))??;

        // Project boost on ties
        for it in &mut p_items {
            it.score *= 1.10;
        }
        g_items.append(&mut p_items);
        g_items.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        g_items.truncate(self.top_n);

        // Bump last_used_at on curated memories we returned. Chunks are not tracked.
        let store_g = Arc::clone(&self.global);
        let store_p = Arc::clone(&self.project);
        let returned = g_items.clone();
        tokio::task::spawn_blocking(move || -> Result<(), MemoryError> {
            let ts = now();
            for it in &returned {
                if it.kind.is_none() {
                    continue;
                }
                let store = match it.scope {
                    Scope::Global => &store_g,
                    Scope::Project => &store_p,
                };
                let conn = store.conn();
                let guard = conn.lock().expect("poisoned");
                // Match by content because RetrievedItem does not carry id upstream.
                // This is a minor inefficiency but keeps the public type simple.
                guard.execute(
                    "UPDATE memories SET last_used_at = ?, use_count = use_count + 1
                     WHERE content = ?",
                    params![ts, it.content],
                )?;
            }
            Ok(())
        })
        .await
        .ok();

        Ok(g_items)
    }

    /// Run end-of-session extraction. Blocking-caller usage: awaited.
    /// Fire-and-forget callers: wrap in tokio::spawn.
    pub async fn extract_session(
        &self,
        api: &crate::api::client::ApiClient,
        session_id: i64,
        model_name: String,
    ) -> Result<(), MemoryError> {
        let result = crate::memory::extract::run(
            api,
            &self.embed,
            Arc::clone(&self.project),
            Arc::clone(&self.global),
            session_id,
            model_name,
        )
        .await;
        match result {
            Ok(title) => self.end_session_mark(session_id, title).await,
            // The session stays open, so recover_orphans retries it. A reply we
            // cannot parse costs a full model run each time, so give up on
            // those after a few; a server that is down costs nothing.
            Err(MemoryError::BadExtraction) => {
                if self.count_bad_extraction(session_id).await? >= MAX_BAD_EXTRACTIONS {
                    self.end_session_mark(session_id, None).await?;
                }
                Err(MemoryError::BadExtraction)
            }
            Err(e) => Err(e),
        }
    }

    /// Count an unparseable extraction reply for this session (kept in `meta`,
    /// so no schema change). Returns the total so far.
    async fn count_bad_extraction(&self, session_id: i64) -> Result<i64, MemoryError> {
        let store = Arc::clone(&self.project);
        tokio::task::spawn_blocking(move || -> Result<i64, MemoryError> {
            let conn = store.conn();
            let guard = conn.lock().expect("poisoned");
            let n: String = guard.query_row(
                "INSERT INTO meta(k, v) VALUES (?, '1')
                 ON CONFLICT(k) DO UPDATE SET v = CAST(v AS INTEGER) + 1
                 RETURNING CAST(v AS TEXT)",
                params![bad_extraction_key(session_id)],
                |r| r.get(0),
            )?;
            Ok(n.parse().unwrap_or(MAX_BAD_EXTRACTIONS))
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// Find sessions with ended_at IS NULL and started_at > 1h ago, and run
    /// extraction against each. Invoked once at startup.
    pub async fn recover_orphans(
        &self,
        api: &crate::api::client::ApiClient,
        model_name: String,
    ) -> Result<usize, MemoryError> {
        let store = Arc::clone(&self.project);
        let cutoff = now() - 3600;
        let orphans: Vec<i64> =
            tokio::task::spawn_blocking(move || -> Result<Vec<i64>, MemoryError> {
                let conn = store.conn();
                let guard = conn.lock().expect("poisoned");
                let mut stmt = guard
                    .prepare("SELECT id FROM sessions WHERE ended_at IS NULL AND started_at < ?")?;
                let ids = stmt
                    .query_map(params![cutoff], |r| r.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok(ids)
            })
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??;

        let mut count = 0;
        for id in orphans {
            if self
                .extract_session(api, id, model_name.clone())
                .await
                .is_ok()
            {
                count += 1;
            }
        }
        Ok(count)
    }
}

/// Test utilities exposed for integration tests.
/// Not part of the public API.
#[doc(hidden)]
#[allow(unused_imports)]
pub mod __test {
    pub use crate::memory::chunk::{ChunkSlice, split as split_chunks};
    pub use crate::memory::schema::init as init_schema;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::client::ApiClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn server(url: String) -> ServerConfig {
        ServerConfig {
            name: "t".into(),
            url,
            api_key: None,
        }
    }

    /// A chat server that always streams `reply`.
    async fn chat_server(reply: &str) -> ApiClient {
        let chunk = serde_json::json!({"id": "a", "choices": [
            {"index": 0, "delta": {"content": reply}, "finish_reason": "stop"}]});
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut req = Vec::new();
                let mut b = [0u8; 4096];
                // the whole request: headers, then Content-Length bytes
                loop {
                    let n = s.read(&mut b).await.unwrap_or(0);
                    req.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let done = text.split_once("\r\n\r\n").is_some_and(|(h, body)| {
                        let len = h.split("content-length: ").nth(1);
                        let len = len.and_then(|l| l.lines().next()?.parse().ok());
                        body.len() >= len.unwrap_or(0)
                    });
                    if n == 0 || done {
                        break;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        ApiClient::new(server(url))
    }

    fn dead_server() -> ServerConfig {
        server("http://127.0.0.1:1".into())
    }

    /// Service with one open session holding one message; no embeddings.
    async fn service() -> (tempfile::TempDir, MemoryService, i64) {
        let d = tempfile::tempdir().unwrap();
        let open = |scope, f: &str| Arc::new(Store::open(scope, d.path().join(f), "t", 3).unwrap());
        let svc = MemoryService {
            global: open(Scope::Global, "g.db"),
            project: open(Scope::Project, "p.db"),
            embed: EmbeddingClient::new(dead_server(), "t".into()),
            top_n: 8,
            decay_half_life_days: 90,
            chunk_limits: Default::default(),
            embedding_dim: 3,
        };
        let id = svc.begin_session(None, None).await.unwrap();
        svc.archive_turn(id, "user", "hello".into()).await.unwrap();
        (d, svc, id)
    }

    fn ended(svc: &MemoryService, id: i64) -> bool {
        let conn = svc.project.conn();
        let guard = conn.lock().unwrap();
        guard
            .query_row(
                "SELECT ended_at IS NOT NULL FROM sessions WHERE id = ?",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    const GOOD: &str = r#"{"title":"t","memories":[{"content":"x","kind":"project"}]}"#;

    #[tokio::test]
    async fn unreachable_model_leaves_session_open_for_retry() {
        let (_d, svc, id) = service().await;
        let down = ApiClient::new(dead_server());
        for _ in 0..5 {
            assert!(svc.extract_session(&down, id, "m".into()).await.is_err());
            assert!(!ended(&svc, id));
        }
        let up = chat_server(GOOD).await;
        svc.extract_session(&up, id, "m".into()).await.unwrap();
        assert!(ended(&svc, id));
        assert_eq!(svc.list(Scope::Project, 9).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn bad_json_is_retried_then_given_up() {
        let (_d, svc, id) = service().await;
        let bad = chat_server("sorry, no JSON today").await;
        for _ in 1..MAX_BAD_EXTRACTIONS {
            let r = svc.extract_session(&bad, id, "m".into()).await;
            assert!(matches!(r, Err(MemoryError::BadExtraction)), "{r:?}");
            assert!(!ended(&svc, id));
        }
        assert!(svc.extract_session(&bad, id, "m".into()).await.is_err());
        assert!(ended(&svc, id));
    }

    #[tokio::test]
    async fn bad_json_then_good_saves_the_memories() {
        let (_d, svc, id) = service().await;
        let bad = chat_server("{").await;
        assert!(svc.extract_session(&bad, id, "m".into()).await.is_err());
        let good = chat_server(GOOD).await;
        svc.extract_session(&good, id, "m".into()).await.unwrap();
        assert!(ended(&svc, id));
        assert_eq!(svc.list(Scope::Project, 9).await.unwrap().len(), 1);
    }
}
