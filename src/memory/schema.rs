//! Schema migrations. Linear, forward-only. Every migration is idempotent
//! because we wrap them in a single transaction and rely on the
//! `meta.schema_version` row to decide what to apply.

use rusqlite::{Connection, TransactionBehavior, params};

use crate::memory::types::{MemoryError, now};

/// Current schema version this build knows how to produce.
/// 1: vectors in sqlite-vector-rs virtual tables; 2: in ordinary tables.
pub const CURRENT_VERSION: i64 = 2;

/// Initialise a fresh DB or migrate an older one.
///
/// Returns the final schema version. Errors if the DB was written by
/// a newer chatus build than this one — refusing to run is safer
/// than silently corrupting the user's data.
pub fn init(conn: &mut Connection) -> Result<i64, MemoryError> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS meta (
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL
        );
    ",
    )?;

    // Immediate: of two chatus processes started at once, one migrates.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found = read_version(&tx)?;
    if found > CURRENT_VERSION {
        return Err(MemoryError::SchemaTooNew {
            found,
            supported: CURRENT_VERSION,
        });
    }
    if found == CURRENT_VERSION {
        return Ok(found);
    }
    if found == 0 {
        apply_v1(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(k, v) VALUES('created_at', ?)",
            params![now().to_string()],
        )?;
    }
    apply_v2(&tx)?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(k, v) VALUES('schema_version', ?)",
        params![CURRENT_VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(CURRENT_VERSION)
}

/// Vectors move to ordinary tables. The old ones are dropped, not copied:
/// they may belong to other texts than their number says. Missing vectors are
/// made again from the texts (MemoryService::embed_missing).
fn apply_v2(tx: &rusqlite::Transaction) -> Result<(), MemoryError> {
    let mut stmt = tx.prepare(
        "SELECT name, sql LIKE 'CREATE VIRTUAL TABLE%' FROM sqlite_master
         WHERE type = 'table'
           AND (name IN ('memories_vec', 'chunks_vec')
                OR name GLOB 'memories_vec_*' OR name GLOB 'chunks_vec_*')",
    )?;
    let old: Vec<(String, bool)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    for (name, _) in old.iter().filter(|(_, is_virtual)| !is_virtual) {
        tx.execute_batch(&format!("DROP TABLE \"{name}\""))?;
    }
    if old.iter().any(|(_, is_virtual)| *is_virtual) {
        // DROP TABLE would need the extension, so remove the entries by hand.
        // They have no pages of their own.
        tx.execute_batch(
            "PRAGMA writable_schema = ON;
             DELETE FROM sqlite_master
             WHERE name IN ('memories_vec', 'chunks_vec') AND rootpage = 0;
             PRAGMA writable_schema = RESET;",
        )?;
    }
    tx.execute_batch(
        "DELETE FROM meta WHERE k IN ('embedding_model', 'embedding_dim');
         CREATE TABLE memory_vectors (
             id     INTEGER PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
             model  TEXT NOT NULL,
             vector BLOB NOT NULL
         );
         CREATE TABLE chunk_vectors (
             id     INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
             model  TEXT NOT NULL,
             vector BLOB NOT NULL
         );",
    )?;
    Ok(())
}

fn read_version(conn: &Connection) -> Result<i64, MemoryError> {
    let v: Option<String> = conn
        .query_row("SELECT v FROM meta WHERE k = 'schema_version'", [], |r| {
            r.get(0)
        })
        .ok();
    Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
}

fn apply_v1(tx: &rusqlite::Transaction) -> Result<(), MemoryError> {
    // Curated memories
    tx.execute_batch(
        "
        CREATE TABLE memories (
            id            INTEGER PRIMARY KEY,
            kind          TEXT NOT NULL CHECK (kind IN ('user','feedback','project','reference')),
            content       TEXT NOT NULL,
            source        TEXT NOT NULL CHECK (source IN ('extracted','user_command')),
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            last_used_at  INTEGER NOT NULL,
            use_count     INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX memories_kind_idx     ON memories(kind);
        CREATE INDEX memories_last_used_ix ON memories(last_used_at);

        CREATE VIRTUAL TABLE memories_fts USING fts5(
            content,
            content='memories',
            content_rowid='id',
            tokenize='porter unicode61'
        );

        CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN
            INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN
            INSERT INTO memories_fts(memories_fts, rowid, content)
                VALUES ('delete', old.id, old.content);
        END;
        CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN
            INSERT INTO memories_fts(memories_fts, rowid, content)
                VALUES ('delete', old.id, old.content);
            INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);
        END;

        CREATE TABLE sessions (
            id         INTEGER PRIMARY KEY,
            started_at INTEGER NOT NULL,
            ended_at   INTEGER,
            server     TEXT,
            model      TEXT,
            title      TEXT
        );

        CREATE TABLE chunks (
            id          INTEGER PRIMARY KEY,
            session_id  INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
            seq         INTEGER NOT NULL,
            role        TEXT NOT NULL CHECK (role IN ('user','assistant')),
            content     TEXT NOT NULL,
            token_count INTEGER NOT NULL,
            created_at  INTEGER NOT NULL
        );
        CREATE INDEX chunks_session_ix ON chunks(session_id, seq);

        CREATE VIRTUAL TABLE chunks_fts USING fts5(
            content,
            content='chunks',
            content_rowid='id',
            tokenize='porter unicode61'
        );

        CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
            INSERT INTO chunks_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
            INSERT INTO chunks_fts(chunks_fts, rowid, content)
                VALUES ('delete', old.id, old.content);
        END;
        CREATE TRIGGER chunks_au AFTER UPDATE ON chunks BEGIN
            INSERT INTO chunks_fts(chunks_fts, rowid, content)
                VALUES ('delete', old.id, old.content);
            INSERT INTO chunks_fts(rowid, content) VALUES (new.id, new.content);
        END;
    ",
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_fresh_db_creates_tables() {
        let mut conn = Connection::open_in_memory().unwrap();
        let v = init(&mut conn).unwrap();
        assert_eq!(v, CURRENT_VERSION);

        // memories table exists
        conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get::<_, i64>(0))
            .unwrap();
        // vector table exists
        conn.query_row("SELECT COUNT(*) FROM memory_vectors", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    }

    #[test]
    fn init_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        init(&mut conn).unwrap();
        let v = init(&mut conn).unwrap();
        assert_eq!(v, CURRENT_VERSION);
    }

    #[test]
    fn refuses_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        init(&mut conn).unwrap();
        conn.execute("UPDATE meta SET v = '99' WHERE k = 'schema_version'", [])
            .unwrap();
        let err = init(&mut conn).unwrap_err();
        match err {
            MemoryError::SchemaTooNew { found, supported } => {
                assert_eq!(found, 99);
                assert_eq!(supported, CURRENT_VERSION);
            }
            _ => panic!("wrong error"),
        }
    }

    #[test]
    fn v1_db_is_migrated_without_the_extension() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("m.db");
        {
            let mut c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);")
                .unwrap();
            let tx = c.transaction().unwrap();
            apply_v1(&tx).unwrap();
            // What the extension's tables look like from outside.
            tx.execute_batch(
                "INSERT INTO meta VALUES ('schema_version', '1'), ('embedding_model', 'x');
                 CREATE TABLE memories_vec_data(id INTEGER PRIMARY KEY AUTOINCREMENT, vector BLOB);
                 CREATE TABLE memories_vec_index(k TEXT PRIMARY KEY, v BLOB);
                 INSERT INTO memories_vec_data(vector) VALUES (x'00');
                 INSERT INTO memories
                     VALUES (7, 'user', 'likes tea', 'user_command', 0, 0, 0, 0);
                 PRAGMA writable_schema = ON;
                 INSERT INTO sqlite_master VALUES ('table', 'memories_vec', 'memories_vec', 0,
                     'CREATE VIRTUAL TABLE memories_vec USING vector(dim=3)');
                 PRAGMA writable_schema = OFF;",
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for _ in 0..2 {
            let mut c = Connection::open(&path).unwrap();
            assert_eq!(init(&mut c).unwrap(), CURRENT_VERSION);
            let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
            assert_eq!(one("PRAGMA integrity_check"), "ok");
            assert_eq!(
                one("SELECT content FROM memories WHERE id = 7"),
                "likes tea"
            );
            assert_eq!(
                one("SELECT count(*) || '' FROM sqlite_master WHERE name LIKE 'memories_vec%'"),
                "0"
            );
            c.execute("DELETE FROM memory_vectors", []).unwrap();
        }
    }
}
