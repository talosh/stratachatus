//! A `Store` wraps a single `rusqlite::Connection` guarded by a Mutex.
//! Each `MemoryService` holds two `Store`s (global + project).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, TransactionBehavior};

use crate::memory::schema;
use crate::memory::types::{MemoryError, Scope};

pub struct Store {
    pub scope: Scope,
    #[allow(dead_code)]
    pub path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Open (or create) the DB at `path` and run schema migrations.
    pub fn open(scope: Scope, path: PathBuf) -> Result<Self, MemoryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open(&path)?;
        // Several chatus processes share the global DB. A transaction that starts
        // as a reader cannot wait for its turn to write; it just fails.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        schema::init(&mut conn)?;
        // The WAL is cut back to this after each checkpoint: a DB used for
        // months does not keep its largest WAL forever.
        conn.execute_batch("PRAGMA journal_size_limit = 16777216;")?;

        Ok(Self {
            scope,
            path,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Shared handle for spawn_blocking callers.
    pub fn conn(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }
}

/// Derive the two standard DB paths.
pub fn default_paths(project_dir: &Path) -> crate::memory::types::Paths {
    let global = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("chatus")
        .join("memory.db");
    let project = project_dir.join(".chatus").join("memory.db");
    crate::memory::types::Paths {
        global_db: global,
        project_db: project,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn open_creates_file_and_parent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sub/dir/memory.db");
        let _store = Store::open(Scope::Project, path.clone()).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn open_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let _a = Store::open(Scope::Project, path.clone()).unwrap();
        let _b = Store::open(Scope::Project, path).unwrap();
    }

    #[test]
    fn default_paths_uses_project_dir() {
        let dir = tempdir().unwrap();
        let paths = default_paths(dir.path());
        assert!(paths.project_db.starts_with(dir.path()));
        assert!(paths.project_db.ends_with(".chatus/memory.db"));
    }
}

#[cfg(test)]
mod copies {
    /// Run by hand on copies of real databases:
    /// CHATUS_COPY_DBS=a.db,b.db cargo test migrates_copies -- --ignored --nocapture
    #[test]
    #[ignore]
    fn migrates_copies() {
        let Ok(list) = std::env::var("CHATUS_COPY_DBS") else {
            return;
        };
        for p in list.split(',') {
            let before = rusqlite::Connection::open(p)
                .unwrap()
                .query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))
                .unwrap();
            let s = super::Store::open(crate::memory::Scope::Project, p.into()).unwrap();
            let conn = s.conn();
            let c = conn.lock().unwrap();
            let after: i64 = c
                .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
                .unwrap();
            let filed: i64 = c
                .query_row(
                    "SELECT count(*) FROM memories WHERE branch_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let fts: i64 = c
                .query_row(
                    "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'the'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let check: String = c
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            println!(
                "{p}: notes {before} -> {after}, filed {filed}, fts hits for 'the' {fts}, integrity {check}"
            );
            assert_eq!((before, filed), (after, after));
        }
    }
}
