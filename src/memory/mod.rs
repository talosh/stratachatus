//! Long-term memory: curated facts + conversation archive.

pub mod tool;
pub mod types;

mod browse;
mod chunk;
mod commands;
mod embed;
mod extract;
mod maintain;
mod mirror;
mod organize;
mod retrieval;
mod schema;
mod store;
pub mod tree;
mod vectors;

use std::path::Path;
use std::sync::Arc;

use rusqlite::params;

pub use commands::{Command, parse as parse_command, save_ack};
pub use maintain::Report as UpkeepReport;
pub use types::{Kind, MemoryError, Paths, RetrievedItem, Scope};

use crate::config::settings::{AppConfig, ServerConfig};
use crate::memory::embed::EmbeddingClient;
use crate::memory::store::{Store, default_paths};
use crate::memory::types::now;
use crate::memory::vectors::Table;

/// How long a message waits for its vector before words alone are used.
const QUERY_EMBED_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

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
    cutoffs: crate::memory::retrieval::Cutoffs,
    query_prefix: String,
    chunk_limits: crate::memory::chunk::ChunkLimits,
}

/// `Store::open`, whose error names the file.
fn open_store(scope: Scope, path: std::path::PathBuf) -> Result<Store, MemoryError> {
    let shown = path.display().to_string();
    Store::open(scope, path).map_err(|e| MemoryError::Disabled(format!("{shown}: {e}")))
}

impl MemoryService {
    pub async fn open(config: &AppConfig, project_dir: &Path) -> Result<Self, MemoryError> {
        if !config.memory.enabled {
            return Err(MemoryError::Disabled(format!(
                "[memory] enabled = true in {} turns it on",
                crate::config::shown("config.toml")
            )));
        }
        if config.memory.embedding_model.is_empty() {
            return Err(MemoryError::Disabled(format!(
                "[memory] embedding_model is not set in {}",
                crate::config::shown("config.toml")
            )));
        }
        let server: ServerConfig = config
            .servers
            .get(&config.memory.embedding_server)
            .cloned()
            .ok_or_else(|| {
                MemoryError::Disabled(format!(
                    "[memory] embedding_server '{}' is not among the [servers] of {}",
                    config.memory.embedding_server,
                    crate::config::shown("config.toml")
                ))
            })?;

        let embed = EmbeddingClient::new(server, config.memory.embedding_model.clone())
            .with_max_chars(config.memory.embed_max_chars);

        let mut paths: Paths = default_paths(project_dir);
        if let Some(ref g) = config.memory.global_db {
            paths.global_db = g.clone();
        }
        let global = Arc::new(open_store(Scope::Global, paths.global_db)?);
        let project = Arc::new(open_store(Scope::Project, paths.project_db)?);

        Ok(Self {
            global,
            project,
            embed,
            top_n: config.memory.top_n,
            decay_half_life_days: config.memory.decay_half_life_days,
            cutoffs: crate::memory::retrieval::Cutoffs {
                memories: config.memory.min_score,
                chunks: config.memory.min_score_chunks,
            },
            query_prefix: config.memory.embedding_query_prefix.clone(),
            chunk_limits: crate::memory::chunk::ChunkLimits {
                window_words: config.memory.chunk_words,
                overlap_words: config.memory.chunk_overlap,
                max_chars: config.memory.embed_max_chars,
            },
        })
    }

    /// Start the thread that keeps the notes as files (see `mirror`).
    pub fn start_mirror(&self) {
        crate::memory::mirror::spawn(
            [&self.global, &self.project]
                .iter()
                .map(|s| (s.path.clone(), crate::memory::mirror::dir_for(&s.path)))
                .collect(),
        );
    }

    /// Write the files now. Returns each directory and what was written.
    pub async fn export_now(&self) -> Result<Vec<(std::path::PathBuf, usize, usize)>, MemoryError> {
        let pairs: Vec<_> = [&self.global, &self.project]
            .iter()
            .map(|s| (s.path.clone(), crate::memory::mirror::dir_for(&s.path)))
            .collect();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for (db, dir) in pairs {
                let d = crate::memory::mirror::dump(&db, &dir)?;
                out.push((dir, d.files, d.written));
            }
            Ok(out)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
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

        let model = self.embed.model().to_string();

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
            if let Some(v) = emb {
                vectors::put(&tx, Table::Memories, id, &model, &v)?;
            }
            tx.commit()?;
            Ok(id)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// A note the model saved with the memory tool. One that says the same
    /// as an existing note of its kind is merged with it, as extraction does.
    /// Returns its id, and whether it is new.
    pub async fn note(
        &self,
        content: String,
        kind: Kind,
        scope: Scope,
    ) -> Result<(i64, bool), MemoryError> {
        let emb = self
            .embed
            .embed(vec![content.clone()])
            .await?
            .and_then(|mut v| v.pop());
        let store = match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        };
        let model = self.embed.model().to_string();
        tokio::task::spawn_blocking(move || {
            crate::memory::extract::upsert_extracted(store, kind, content, &model, emb)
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
            let guard = conn.lock().expect("poisoned");
            // The vector goes with it (ON DELETE CASCADE), the FTS entry too
            // (triggers).
            let n = guard.execute("DELETE FROM memories WHERE id = ?", params![id])?;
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
                n("SELECT count(*) FROM chunk_vectors"),
            )
        })
        .await
        .expect("join")
    }

    /// Back up both DBs and let go of what is past its age (see
    /// `maintain`). `root`: `<state dir>/chatus`; backups go to
    /// `root/backups/<db>/`, what is let go to `root/logs/memory/<db>/`.
    /// `<db>` is `global`, or the project's folder name.
    pub async fn maintain(
        &self,
        cfg: crate::config::settings::MemoryConfig,
        history: crate::config::settings::HistoryConfig,
        root: std::path::PathBuf,
    ) -> Result<Vec<(Scope, UpkeepReport)>, MemoryError> {
        let stores = [
            (Scope::Global, Arc::clone(&self.global)),
            (Scope::Project, Arc::clone(&self.project)),
        ];
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for (scope, store) in stores {
                let name = Self::db_name(scope, &store.path);
                let policy = maintain::Policy {
                    archive_keep_days: cfg.archive_keep_days,
                    memory_keep_days: cfg.memory_keep_days,
                    backup_keep: cfg.backup_keep,
                    backup_every: std::time::Duration::from_secs(
                        cfg.backup_every_hours.max(1) * 3600,
                    ),
                    backup_dir: root.join("backups").join(&name),
                };
                let mut log = history.log.then(|| {
                    crate::transcript::Transcript::at(
                        root.join("logs").join("memory").join(&name),
                        &history,
                    )
                });
                out.push((scope, maintain::maintain(&store, &policy, log.as_mut())?));
                if let Some(l) = &log {
                    l.purge();
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// `global`, or the project's folder name (its DB is
    /// `<project>/.chatus/memory.db`).
    pub fn db_name(scope: Scope, path: &Path) -> String {
        match scope {
            Scope::Global => "global".into(),
            Scope::Project => crate::transcript::Transcript::folder_name(
                path.parent().and_then(Path::parent).unwrap_or(path),
            ),
        }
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

    /// Reopen the session of a continued chat (so that what is added to it is
    /// extracted too), or start a new one.
    pub async fn resume_or_begin_session(
        &self,
        resumed: Option<i64>,
        server: Option<String>,
        model: Option<String>,
    ) -> Result<i64, MemoryError> {
        if let Some(id) = resumed {
            let store = Arc::clone(&self.project);
            let found = tokio::task::spawn_blocking(move || {
                let conn = store.conn();
                let guard = conn.lock().expect("poisoned");
                guard.execute(
                    "UPDATE sessions SET ended_at = NULL WHERE id = ?",
                    params![id],
                )
            })
            .await
            .map_err(|e| MemoryError::Http(format!("join error: {e}")))??;
            if found > 0 {
                return Ok(id);
            }
        }
        self.begin_session(server, model).await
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
        let model = self.embed.model().to_string();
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
                // an empty vector = that chunk alone failed to embed
                if let Some(ref vs) = embs
                    && let Some(v) = vs.get(i)
                {
                    vectors::put(&tx, Table::Chunks, id, &model, v)?;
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

    /// Saved texts that bear on `query`, best first, at most `top_n`. Texts
    /// already in `conversation` are left out: the model has them, and so
    /// are the scheduled messages and cycle prompts chatus sent itself.
    pub async fn recall(
        &self,
        query: &str,
        conversation: &str,
    ) -> Result<Vec<RetrievedItem>, MemoryError> {
        self.find(query, conversation, self.top_n).await
    }

    /// As [`recall`](Self::recall), with at most `top_n` results.
    pub async fn find(
        &self,
        query: &str,
        conversation: &str,
        top_n: usize,
    ) -> Result<Vec<RetrievedItem>, MemoryError> {
        // Without a vector, words alone decide.
        let embedded = self
            .embed
            .embed(vec![format!("{}{query}", self.query_prefix)]);
        let q_vec = tokio::time::timeout(QUERY_EMBED_TIMEOUT, embedded)
            .await
            .ok()
            .and_then(|r| r.ok().flatten())
            .and_then(|mut v| v.pop())
            .filter(|v| !v.is_empty());

        let stores = [Arc::clone(&self.global), Arc::clone(&self.project)];
        let model = self.embed.model().to_string();
        let query = query.to_string();
        // chunks are stored with their whitespace collapsed
        let one_line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let conversation = one_line(conversation);
        let half_life = self.decay_half_life_days;
        let cutoffs = self.cutoffs;

        tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            for store in &stores {
                let conn = store.conn();
                let guard = conn.lock().expect("poisoned");
                found.extend(crate::memory::retrieval::relevant(
                    &guard,
                    store.scope,
                    &model,
                    &query,
                    q_vec.as_deref(),
                    cutoffs,
                    half_life,
                )?);
            }
            found.sort_by(|a, b| b.score.total_cmp(&a.score));

            let mut out: Vec<RetrievedItem> = Vec::new();
            for mut item in found {
                if out.len() >= top_n {
                    break;
                }
                let store = match item.scope {
                    Scope::Global => &stores[0],
                    Scope::Project => &stores[1],
                };
                let conn = store.conn();
                let guard = conn.lock().expect("poisoned");
                item.content = crate::memory::retrieval::content(&guard, &item)?;
                if item.kind.is_none() && is_sent_prompt(&item.content) {
                    continue;
                }
                let text = one_line(&item.content);
                if conversation.contains(&text) || out.iter().any(|o| one_line(&o.content) == text)
                {
                    continue;
                }
                if item.kind.is_some() {
                    // best effort: another chatus may be writing
                    let _ = guard.execute(
                        "UPDATE memories SET last_used_at = ?, use_count = use_count + 1
                         WHERE id = ?",
                        params![now(), item.id],
                    );
                }
                out.push(item);
            }
            Ok(out)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))?
    }

    /// Probe the configured embedding endpoint without disabling text memory.
    pub async fn check_embeddings(&self) -> Result<(), MemoryError> {
        self.embed.check(std::time::Duration::from_secs(3)).await
    }

    /// Make the vectors that are missing: texts saved while the embedding
    /// server was down, or embedded by another model. Returns how many.
    pub async fn embed_missing(&self) -> Result<usize, MemoryError> {
        const BATCH: usize = 8;
        let model = self.embed.model().to_string();
        let mut done = 0;
        for store in [&self.global, &self.project] {
            for table in [Table::Memories, Table::Chunks] {
                let mut after = 0;
                loop {
                    let (s, m) = (Arc::clone(store), model.clone());
                    let batch = tokio::task::spawn_blocking(move || {
                        let conn = s.conn();
                        let guard = conn.lock().expect("poisoned");
                        vectors::missing(&guard, table, &m, after, BATCH)
                    })
                    .await
                    .map_err(|e| MemoryError::Http(format!("join error: {e}")))??;
                    let Some(last) = batch.last() else { break };
                    after = last.0;
                    let texts = batch.iter().map(|b| b.1.clone()).collect();
                    let Some(vecs) = self.embed.embed(texts).await? else {
                        if batch.len() == 1 {
                            continue; // perhaps only this text
                        }
                        return Ok(done);
                    };
                    let (s, m) = (Arc::clone(store), model.clone());
                    done += vecs.iter().filter(|v| !v.is_empty()).count();
                    tokio::task::spawn_blocking(move || -> Result<(), MemoryError> {
                        let conn = s.conn();
                        let mut guard = conn.lock().expect("poisoned");
                        let tx = guard.transaction()?;
                        for ((id, _), v) in batch.iter().zip(&vecs) {
                            vectors::put(&tx, table, *id, &m, v)?;
                        }
                        tx.commit()?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| MemoryError::Http(format!("join error: {e}")))??;
                }
            }
        }
        Ok(done)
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

    /// Extraction during a session: what was said since the last one, when
    /// it is at least `min_chars`. The session stays open, and the next
    /// extraction (or the one at its end) starts where this one stopped.
    /// Ok(false): too little new, the model was not asked.
    pub async fn checkpoint(
        &self,
        api: &crate::api::client::ApiClient,
        session_id: i64,
        model_name: String,
        min_chars: usize,
    ) -> Result<bool, MemoryError> {
        let store = Arc::clone(&self.project);
        let pending = tokio::task::spawn_blocking(move || {
            crate::memory::extract::pending_chars(&store, session_id)
        })
        .await
        .map_err(|e| MemoryError::Http(format!("join error: {e}")))??;
        if pending < min_chars {
            return Ok(false);
        }
        crate::memory::extract::run(
            api,
            &self.embed,
            Arc::clone(&self.project),
            Arc::clone(&self.global),
            session_id,
            model_name,
        )
        .await?;
        Ok(true)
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
    /// extraction against each, except `skip` (a chat being continued). Invoked
    /// once at startup.
    pub async fn recover_orphans(
        &self,
        api: &crate::api::client::ApiClient,
        model_name: String,
        skip: Option<i64>,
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
        for id in orphans.into_iter().filter(|id| Some(*id) != skip) {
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
    pub use crate::memory::embed::EmbeddingClient;
    pub use crate::memory::retrieval::{Match, matches};
    pub use crate::memory::schema::init as init_schema;
    pub use crate::memory::vectors::{Table, put as put_vector, search as search_vectors};
}

/// A scheduled message or a continuous-operation cycle prompt, as chatus
/// sent it. They are the same few texts again and again, so each new one
/// matches its own earlier copies best, and recalling those only repeats
/// old instructions in front of the new ones.
pub fn is_sent_prompt(text: &str) -> bool {
    let header = |t: &str| {
        t.starts_with("[Continuous operation \"")
            || t.starts_with("[Scheduled message \"")
            || t.starts_with("[Event · ")
    };
    let t = text.trim_start();
    // A timestamp ("[10:51 UTC]") may come first.
    header(t)
        || t.strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .is_some_and(|(stamp, rest)| stamp.len() <= 40 && header(rest.trim_start()))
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
        let open = |scope, f: &str| Arc::new(Store::open(scope, d.path().join(f)).unwrap());
        let svc = MemoryService {
            global: open(Scope::Global, "g.db"),
            project: open(Scope::Project, "p.db"),
            embed: EmbeddingClient::new(dead_server(), "t".into()),
            top_n: 8,
            decay_half_life_days: 90,
            cutoffs: CUTOFFS,
            query_prefix: String::new(),
            chunk_limits: Default::default(),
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

    const CUTOFFS: crate::memory::retrieval::Cutoffs = crate::memory::retrieval::Cutoffs {
        memories: 0.6,
        chunks: 0.7,
    };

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

    /// An embedding server: "tea" points one way, "cars" another, anything
    /// else a third.
    async fn embed_server() -> ServerConfig {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut req = Vec::new();
                let mut b = [0u8; 4096];
                let input = loop {
                    let n = s.read(&mut b).await.unwrap_or(0);
                    req.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&req).into_owned();
                    let body = text.split_once("\r\n\r\n").map(|p| p.1);
                    if let Some(v) =
                        body.and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
                    {
                        break v["input"].as_array().unwrap().clone();
                    }
                    if n == 0 {
                        return;
                    }
                };
                let data: Vec<_> = input
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let t = t.as_str().unwrap();
                        let v = match () {
                            _ if t.contains("tea") => [1.0, 0.1, 0.0],
                            _ if t.contains("cars") => [0.0, 1.0, 0.1],
                            _ => [0.1, 0.0, 1.0],
                        };
                        serde_json::json!({"index": i, "embedding": v})
                    })
                    .collect();
                let body = serde_json::json!({"data": data}).to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        server(url)
    }

    #[tokio::test]
    async fn the_memory_tool_browses_files_and_moves_notes() {
        let (_d, mut svc, _) = service().await;
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        let run = |args: serde_json::Value| {
            let svc = &svc;
            async move { tool::execute(Some(svc), &args.to_string()).await }
        };
        let (top, ok) = run(serde_json::json!({"action": "toc"})).await;
        assert!(
            ok && top.contains("/project/feedback") && top.contains("/global/user"),
            "{top}"
        );

        // an unknown branch says what is there
        let note = "Maker exits cost less than market exits on the paper exchange.";
        let (text, ok) = run(serde_json::json!(
            {"action": "save", "parent": "/project/feedback/trading", "content": note}))
        .await;
        assert!(
            !ok && text.contains("it has no branches yet") && text.contains("action branch"),
            "{text}"
        );

        let (text, ok) = run(serde_json::json!(
            {"action": "branch", "parent": "/project/feedback", "name": "Trading",
             "summary": "rules for the trading chat"}))
        .await;
        assert!(ok && text.contains("/project/feedback/trading"), "{text}");
        let (text, ok) = run(serde_json::json!(
            {"action": "save", "parent": "/project/feedback/trading", "title": "Maker exits",
             "content": note}))
        .await;
        assert!(
            ok && text.contains("under /project/feedback/trading"),
            "{text}"
        );
        let id: i64 = text
            .split('#')
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let (text, ok) =
            run(serde_json::json!({"action": "toc", "path": "/project/feedback"})).await;
        assert!(
            ok && text.contains("rules for the trading chat") && text.contains("[1 note]"),
            "{text}"
        );
        let (text, _) =
            run(serde_json::json!({"action": "toc", "path": "/project/feedback/trading"})).await;
        assert!(
            text.contains(&format!("project#{id}  Maker exits")),
            "{text}"
        );
        let (text, ok) =
            run(serde_json::json!({"action": "open", "path": format!("project#{id}")})).await;
        assert!(
            ok && text.contains(note) && text.contains("in /project/feedback/trading"),
            "{text}"
        );

        // search finds it, with its branch, and `under` narrows
        let (text, _) =
            run(serde_json::json!({"action": "search", "query": "maker exits market"})).await;
        assert!(
            text.contains(&format!("project#{id} in /project/feedback/trading")),
            "{text}"
        );
        let (text, _) = run(serde_json::json!(
            {"action": "search", "query": "maker exits market", "under": "/project/reference"}))
        .await;
        assert!(
            text.starts_with("No saved notes under /project/reference"),
            "{text}"
        );
        let (text, _) = run(serde_json::json!(
            {"action": "search", "query": "maker exits market", "under": "/project/feedback"}))
        .await;
        assert!(text.contains(note), "{text}");

        // moving to another root changes the kind
        let (text, ok) = run(serde_json::json!(
            {"action": "move", "path": format!("project#{id}"), "parent": "/project/reference"}))
        .await;
        assert!(ok && text.contains("/project/reference"), "{text}");
        let listed = svc.list(Scope::Project, 10).await.unwrap();
        assert_eq!(listed[0].kind, Kind::Reference);
        let (text, ok) = run(serde_json::json!(
            {"action": "move", "path": format!("project#{id}"), "parent": "/global/reference"}))
        .await;
        assert!(!ok && text.contains("own memory"), "{text}");
        let (text, ok) = run(serde_json::json!({"action": "open", "path": "project#999"})).await;
        assert!(!ok && text.contains("no note #999"), "{text}");
    }

    #[tokio::test]
    async fn the_memory_tool_edits_and_forgets() {
        let (_d, mut svc, _) = service().await;
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        let run = |args: serde_json::Value| {
            let svc = &svc;
            async move { tool::execute(Some(svc), &args.to_string()).await }
        };
        let id_of = |text: &str| -> i64 {
            text.split('#')
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        run(
            serde_json::json!({"action": "branch", "parent": "/project/project", "name": "book",
                                "summary": "orders"}),
        )
        .await;
        let mut ids = Vec::new();
        for (t, c) in [
            (
                "Book A",
                "Open orders on 2026-12-14 (tea): bid 42926 and ask 44000 for BTC.",
            ),
            (
                "Book B",
                "Open orders on 2026-12-15 (cars): bid 43100 for BTC, nothing else.",
            ),
            (
                "Rule",
                "Maker exits cost less than market exits on the paper exchange.",
            ),
        ] {
            let (text, ok) = run(serde_json::json!(
                {"action": "save", "parent": "/project/project/book", "title": t, "content": c}))
            .await;
            assert!(ok, "{text}");
            ids.push(id_of(&text));
        }

        // edit: same number, same place, new text found by search, old text gone
        let (text, ok) = run(serde_json::json!(
            {"action": "edit", "path": format!("project#{}", ids[2]), "content":
             "Maker exits cost 4 bp less than market exits (measured 2026-12-15)."}))
        .await;
        assert!(
            ok && text.contains(&format!("project#{}", ids[2]))
                && text.contains("/project/project/book"),
            "{text}"
        );
        let (text, _) =
            run(serde_json::json!({"action": "open", "path": format!("project#{}", ids[2])})).await;
        assert!(
            text.contains("4 bp less") && !text.contains("on the paper exchange"),
            "{text}"
        );
        assert!(
            text.contains("Rule"),
            "a title the model chose is kept: {text}"
        );
        let (text, ok) =
            run(serde_json::json!({"action": "edit", "path": "project#999", "content": "x"})).await;
        assert!(!ok && text.contains("no note #999"), "{text}");
        let (text, ok) =
            run(serde_json::json!({"action": "edit", "path": format!("project#{}", ids[2])})).await;
        assert!(!ok && text.contains("between 1 and"), "{text}");

        // forget: several at once; what is not found is said, and the rest still goes
        let (text, ok) = run(serde_json::json!(
            {"action": "forget", "path": format!("project#{} project#{}, project#999", ids[0], ids[1])})).await;
        assert!(
            ok && text.contains("Forgot project#")
                && text.contains("Book A")
                && text.contains("no note #999"),
            "{text}"
        );
        let (text, _) =
            run(serde_json::json!({"action": "search", "query": "open orders bid BTC"})).await;
        assert!(
            !text.contains("42926") && !text.contains("43100"),
            "gone from search: {text}"
        );
        let (text, _) =
            run(serde_json::json!({"action": "toc", "path": "/project/project/book"})).await;
        assert!(
            text.contains(&format!("project#{}", ids[2])) && !text.contains("Book A"),
            "{text}"
        );
        assert_eq!(svc.list(Scope::Project, 10).await.unwrap().len(), 1);

        // a branch goes only when empty, and never a top one
        let (text, ok) =
            run(serde_json::json!({"action": "forget", "path": "/project/project/book"})).await;
        assert!(!ok && text.contains("still holds 1 note"), "{text}");
        let (text, ok) =
            run(serde_json::json!({"action": "forget", "path": "/project/project"})).await;
        assert!(!ok && text.contains("cannot be removed"), "{text}");
        run(serde_json::json!({"action": "forget", "path": format!("project#{}", ids[2])})).await;
        let (text, ok) =
            run(serde_json::json!({"action": "forget", "path": "/project/project/book"})).await;
        assert!(ok && text.contains("Removed the empty branch"), "{text}");
        let (text, ok) = run(serde_json::json!({"action": "forget"})).await;
        assert!(!ok && text.contains("name what to remove"), "{text}");
    }

    #[tokio::test]
    async fn the_memory_tool_saves_merges_and_searches() {
        let (_d, mut svc, _) = service().await;
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        let run = |args: serde_json::Value| {
            let svc = &svc;
            async move { tool::execute(Some(svc), &args.to_string()).await }
        };
        let fact = "The XRP maker line stays closed after the 2026-12-14 review.";
        let (text, ok) = run(serde_json::json!({"action": "save", "content": fact})).await;
        assert!(
            ok && text.starts_with("Saved as note #") && text.contains("(project/project)"),
            "{text}"
        );
        let (text, ok) = run(serde_json::json!({"action": "save", "content": fact})).await;
        assert!(ok && text.contains("already says this"), "{text}");
        let (text, ok) = run(serde_json::json!(
            {"action": "save", "kind": "feedback", "content": "Report in UTC times."}))
        .await;
        assert!(ok && text.contains("(global/feedback)"), "{text}");
        assert_eq!(svc.list(Scope::Project, 10).await.unwrap().len(), 1);
        assert_eq!(svc.list(Scope::Global, 10).await.unwrap().len(), 1);

        let (text, ok) =
            run(serde_json::json!({"action": "search", "query": "XRP maker line"})).await;
        assert!(
            ok && text.contains("project/project") && text.contains(fact),
            "{text}"
        );
        // (The test embedder gives every text the same vector: no words, no vector.)
        let (_e, empty, _) = service().await;
        let (text, ok) =
            tool::execute(Some(&empty), r#"{"action":"search","query":"zebra"}"#).await;
        assert!(ok && text.starts_with("No saved notes"), "{text}");

        for (args, says) in [
            (
                serde_json::json!({"action": "save", "content": " "}),
                "content is empty",
            ),
            (
                serde_json::json!({"action": "save", "content": "x".repeat(2001)}),
                "2001 characters",
            ),
            (
                serde_json::json!({"action": "save", "content": "x", "kind": "todo"}),
                "unknown kind",
            ),
            (
                serde_json::json!({"action": "save", "content": "x", "scope": "team"}),
                "unknown scope",
            ),
            (serde_json::json!({"action": "search"}), "query is empty"),
            (serde_json::json!({"action": "erase"}), "unknown action"),
        ] {
            let (text, ok) = run(args).await;
            assert!(!ok && text.contains(says), "{text}");
        }
        let (text, ok) = tool::execute(None, r#"{"action":"search","query":"x"}"#).await;
        assert!(!ok && text.contains("not available"), "{text}");
    }

    #[tokio::test]
    async fn a_checkpoint_reads_only_what_is_new_and_keeps_the_session_open() {
        let (_d, svc, id) = service().await;
        let down = ApiClient::new(dead_server());
        // "hello" alone: too little to ask the model (it is down, and not asked).
        assert!(!svc.checkpoint(&down, id, "m".into(), 4000).await.unwrap());
        let long = "The spread gate stayed closed through the night. ".repeat(100);
        svc.archive_turn(id, "assistant", long).await.unwrap();
        assert!(svc.checkpoint(&down, id, "m".into(), 4000).await.is_err());
        let up = chat_server(GOOD).await;
        assert!(svc.checkpoint(&up, id, "m".into(), 4000).await.unwrap());
        assert!(!ended(&svc, id), "the session goes on");
        assert_eq!(svc.list(Scope::Project, 10).await.unwrap().len(), 1);
        // Read: the next one has nothing new.
        assert!(!svc.checkpoint(&down, id, "m".into(), 1).await.unwrap());
        svc.archive_turn(id, "user", "And then?".into())
            .await
            .unwrap();
        assert!(svc.checkpoint(&down, id, "m".into(), 1).await.is_err());
    }

    async fn recalled(svc: &MemoryService, q: &str, conversation: &str) -> Vec<String> {
        let items = svc.recall(q, conversation).await.unwrap();
        items.into_iter().map(|i| i.content).collect()
    }

    #[tokio::test]
    async fn recall_adds_only_what_fits_and_is_not_there_already() {
        let (_d, mut svc, _) = service().await;
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        for t in ["likes green tea", "collects old cars"] {
            svc.save(t.into(), Kind::User, Scope::Global).await.unwrap();
        }
        assert_eq!(recalled(&svc, "some tea?", "").await, ["likes green tea"]);
        assert!(recalled(&svc, "what is 2 + 2", "").await.is_empty());
        let before = "noted: likes\n green tea.";
        assert!(recalled(&svc, "some tea?", before).await.is_empty());
        // the newest memory's id is used again; its vector must not be
        assert!(svc.forget(2, Scope::Global).await.unwrap());
        svc.embed = EmbeddingClient::new(dead_server(), "t".into());
        let id = svc
            .save("plays chess".into(), Kind::User, Scope::Global)
            .await;
        assert_eq!(id.unwrap(), 2);
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        assert!(recalled(&svc, "about cars", "").await.is_empty());
    }

    #[tokio::test]
    async fn prompts_chatus_sent_itself_are_not_recalled() {
        let (_d, svc, session) = service().await;
        for text in [
            "[Continuous operation \"Autonomous operation\" · cycle 11]\nReview your operational state and check the current orders.",
            "[Scheduled message \"Operational watchdog\" (every 1h)]\nReview the operational state of the orders.",
            "[Event · market · WARNING · 14:02] XRP/USD up 2.31% in 5 min\nmid 0.6264 (the operational state of the orders is unchanged)",
            "The operational state check found two stale orders on XRP.",
        ] {
            svc.archive_turn(session, "user", text.into())
                .await
                .unwrap();
        }
        assert_eq!(
            recalled(&svc, "operational state orders", "").await,
            ["The operational state check found two stale orders on XRP."]
        );
        assert!(is_sent_prompt(
            "[Sun 14 Dec 00:49] [Continuous operation \"x\" · cycle 2]\nGo"
        ));
        assert!(is_sent_prompt(
            "[10:51 UTC]\n[Scheduled message \"w\" (every 1h)]\nGo"
        ));
        // A text that only mentions one is recalled as usual.
        assert!(!is_sent_prompt(
            "A reply that quotes [Continuous operation \"x\"]"
        ));
        assert!(!is_sent_prompt("[note] see [Continuous operation \"x\"]"));
    }

    #[tokio::test]
    async fn words_alone_decide_while_embeddings_are_down() {
        let (_d, svc, session) = service().await;
        let error = svc.check_embeddings().await.unwrap_err().to_string();
        assert!(error.contains("embedding endpoint at http://127.0.0.1:1 failed for model 't'"));
        svc.archive_turn(
            session,
            "user",
            "The telescope uses a cooled sensor.".into(),
        )
        .await
        .unwrap();
        for t in ["likes green tea", "collects old cars"] {
            svc.save(t.into(), Kind::User, Scope::Global).await.unwrap();
        }
        assert_eq!(
            recalled(&svc, "any green teas?", "").await,
            ["likes green tea"]
        );
        assert_eq!(
            recalled(&svc, "telescope sensor", "").await,
            ["The telescope uses a cooled sensor."]
        );
        assert!(recalled(&svc, "what is this?", "").await.is_empty());
    }

    #[tokio::test]
    async fn texts_without_a_vector_of_this_model_get_one() {
        let (_d, mut svc, _) = service().await; // its message has no vector
        svc.embed = EmbeddingClient::new(embed_server().await, "t".into());
        svc.check_embeddings().await.unwrap();
        svc.save("likes tea".into(), Kind::User, Scope::Global)
            .await
            .unwrap();
        assert_eq!(svc.embed_missing().await.unwrap(), 1);
        assert_eq!(svc.embed_missing().await.unwrap(), 0);
        svc.embed = EmbeddingClient::new(embed_server().await, "another".into());
        assert_eq!(svc.embed_missing().await.unwrap(), 2);
        assert_eq!(recalled(&svc, "tea", "").await, ["likes tea"]);
    }

    #[tokio::test]
    async fn two_windows_keep_each_others_vectors() {
        let d = tempfile::tempdir().unwrap();
        let embed = embed_server().await;
        let open = || MemoryService {
            global: Arc::new(Store::open(Scope::Global, d.path().join("g.db")).unwrap()),
            project: Arc::new(Store::open(Scope::Project, d.path().join("p.db")).unwrap()),
            embed: EmbeddingClient::new(embed.clone(), "t".into()),
            top_n: 3,
            decay_half_life_days: 90,
            cutoffs: CUTOFFS,
            query_prefix: String::new(),
            chunk_limits: Default::default(),
        };
        let (a, b) = (open(), open());
        for i in 0..10 {
            let (x, y) = tokio::join!(
                a.save(format!("tea {i}"), Kind::User, Scope::Global),
                b.save(format!("cars {i}"), Kind::User, Scope::Global)
            );
            x.unwrap();
            y.unwrap();
        }
        for svc in [&a, &b] {
            assert_eq!(svc.embed_missing().await.unwrap(), 0);
            assert!(recalled(svc, "tea", "").await[0].starts_with("tea"));
            assert!(recalled(svc, "cars", "").await[0].starts_with("cars"));
        }
    }
}
