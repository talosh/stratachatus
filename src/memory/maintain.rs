//! Keeping the memory DBs bounded and backed up, for chats that run for
//! months. Once a day (and at the start):
//!
//! 1. A backup: a consistent copy (`VACUUM INTO`) compressed with zstd, as
//!    `<backup dir>/YYYYMMDD-HHMMSS.db.zst`; the newest `backup_keep` stay.
//!    It is taken before anything is deleted. Restore: stop chatus,
//!    `zstd -d FILE -o memory.db`, put it in place of the DB.
//! 2. Archived conversation passages older than `archive_keep_days`, and
//!    (if set) saved memories unused for `memory_keep_days`, are written to
//!    a compressed log (`crate::transcript`, kind `memory`), then deleted
//!    with their vectors and search entries. Sessions left without passages
//!    go too. If the log cannot be written, nothing is deleted.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::params;

use crate::memory::store::Store;
use crate::memory::types::{MemoryError, now};
use crate::transcript::Transcript;

const DAY: i64 = 86_400;
const BATCH: usize = 500;
const EXT: &str = ".db.zst";

/// What to keep, for one DB.
pub struct Policy {
    pub archive_keep_days: u64,
    pub memory_keep_days: u64,
    pub backup_keep: usize,
    pub backup_every: Duration,
    /// Where this DB's backups go.
    pub backup_dir: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub backup: Option<PathBuf>,
    pub passages: usize,
    pub sessions: usize,
    pub memories: usize,
}

impl Report {
    pub fn pruned(&self) -> usize {
        self.passages + self.sessions + self.memories
    }
}

/// Back up, then prune, one DB. `log`: where pruned rows go (None: they
/// are deleted without a copy, as with `[history] log = false`).
pub fn maintain(
    store: &Store,
    policy: &Policy,
    mut log: Option<&mut Transcript>,
) -> Result<Report, MemoryError> {
    let mut report = Report {
        backup: backup(store, policy)?,
        ..Default::default()
    };
    if policy.archive_keep_days > 0 {
        let cutoff = now() - policy.archive_keep_days as i64 * DAY;
        report.passages = prune_rows(
            store,
            &mut log,
            "passage",
            "SELECT id, session_id, seq, role, content, created_at FROM chunks
             WHERE created_at < ? ORDER BY id LIMIT ?",
            "DELETE FROM chunks WHERE id = ?",
            cutoff,
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, i64>(0)?, "session_id": r.get::<_, i64>(1)?,
                    "seq": r.get::<_, i64>(2)?, "role": r.get::<_, String>(3)?,
                    "content": r.get::<_, String>(4)?, "created_at": r.get::<_, i64>(5)?,
                }))
            },
        )?;
        report.sessions = prune_rows(
            store,
            &mut log,
            "session",
            "SELECT id, started_at, ended_at, title FROM sessions s
             WHERE ended_at IS NOT NULL AND ended_at < ?
               AND NOT EXISTS (SELECT 1 FROM chunks c WHERE c.session_id = s.id)
             ORDER BY id LIMIT ?",
            "DELETE FROM sessions WHERE id = ?",
            cutoff,
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, i64>(0)?, "started_at": r.get::<_, i64>(1)?,
                    "ended_at": r.get::<_, Option<i64>>(2)?, "title": r.get::<_, Option<String>>(3)?,
                }))
            },
        )?;
        // Session notes of sessions that are gone.
        let conn = store.conn();
        let g = conn.lock().expect("poisoned");
        g.execute(
            "DELETE FROM meta WHERE (k GLOB 'extracted_seq:*' OR k GLOB 'bad_extractions:*')
               AND CAST(substr(k, instr(k, ':') + 1) AS INTEGER) NOT IN (SELECT id FROM sessions)",
            [],
        )?;
    }
    if policy.memory_keep_days > 0 {
        let cutoff = now() - policy.memory_keep_days as i64 * DAY;
        report.memories = prune_rows(
            store,
            &mut log,
            "memory",
            "SELECT id, kind, content, source, created_at, last_used_at, use_count FROM memories
             WHERE last_used_at < ? ORDER BY id LIMIT ?",
            "DELETE FROM memories WHERE id = ?",
            cutoff,
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?,
                    "content": r.get::<_, String>(2)?, "source": r.get::<_, String>(3)?,
                    "created_at": r.get::<_, i64>(4)?, "last_used_at": r.get::<_, i64>(5)?,
                    "use_count": r.get::<_, i64>(6)?,
                }))
            },
        )?;
    }
    if report.pruned() > 0 {
        // The WAL grew with the deletes; give the space back.
        let conn = store.conn();
        let g = conn.lock().expect("poisoned");
        let _ = g.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    Ok(report)
}

/// Copy rows matching `select` (bound to `cutoff` and a batch size) to the
/// log, then delete them with `delete` (bound to the first column, the
/// id), a batch at a time. The lock is let go between batches.
#[allow(clippy::too_many_arguments)]
fn prune_rows(
    store: &Store,
    log: &mut Option<&mut Transcript>,
    what: &str,
    select: &str,
    delete: &str,
    cutoff: i64,
    row: impl Fn(&rusqlite::Row) -> rusqlite::Result<serde_json::Value>,
) -> Result<usize, MemoryError> {
    let mut total = 0;
    loop {
        let conn = store.conn();
        let mut g = conn.lock().expect("poisoned");
        let rows: Vec<serde_json::Value> = {
            let mut stmt = g.prepare(select)?;
            stmt.query_map(params![cutoff, BATCH as i64], &row)?
                .collect::<Result<_, _>>()?
        };
        if rows.is_empty() {
            return Ok(total);
        }
        let ids: Vec<i64> = rows.iter().filter_map(|r| r["id"].as_i64()).collect();
        if let Some(log) = log.as_deref_mut() {
            let items = rows
                .into_iter()
                .map(|data| serde_json::json!({"db": store.path, "table": what, "row": data}));
            // Not written: nothing is deleted.
            log.append("memory", "memory", items)?;
        }
        let tx = g.transaction()?;
        {
            let mut del = tx.prepare(delete)?;
            for id in &ids {
                del.execute(params![id])?;
            }
        }
        tx.commit()?;
        total += ids.len();
        if ids.len() < BATCH {
            return Ok(total);
        }
    }
}

/// Backups in `dir`, oldest first (the names are times).
fn backups(dir: &Path) -> Vec<(PathBuf, fs::Metadata)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(EXT))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// A compressed copy of the DB, if the last is older than `backup_every`;
/// then only the newest `backup_keep` stay.
fn backup(store: &Store, policy: &Policy) -> Result<Option<PathBuf>, MemoryError> {
    if policy.backup_keep == 0 {
        return Ok(None);
    }
    let dir = &policy.backup_dir;
    let recent = backups(dir).last().is_some_and(|(_, m)| {
        m.modified()
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < policy.backup_every)
    });
    if recent {
        return Ok(None);
    }
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let copy = dir.join(format!(".{stamp}-{}.db", std::process::id()));
    let _ = fs::remove_file(&copy);
    {
        let conn = store.conn();
        let g = conn.lock().expect("poisoned");
        // A consistent copy, WAL included, without stopping other chatus
        // processes; compacted as it goes.
        g.execute("VACUUM INTO ?", params![copy.to_string_lossy()])?;
    }
    let target = dir.join(format!("{stamp}{EXT}"));
    let part = dir.join(format!(".{stamp}-{}{EXT}.part", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let out = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&part)?;
        zstd::stream::copy_encode(fs::File::open(&copy)?, &out, 3)?;
        out.sync_all()?;
        fs::rename(&part, &target)
    })();
    let _ = fs::remove_file(&copy);
    if let Err(e) = written {
        let _ = fs::remove_file(&part);
        return Err(e.into());
    }
    let all = backups(dir);
    for (old, _) in all
        .iter()
        .take(all.len().saturating_sub(policy.backup_keep))
    {
        let _ = fs::remove_file(old);
    }
    Ok(Some(target))
}

/// Open a backup to read (tests, and a check that it restores).
#[cfg(test)]
fn restore(backup: &Path, to: &Path) -> rusqlite::Connection {
    let bytes = zstd::stream::decode_all(fs::File::open(backup).unwrap()).unwrap();
    fs::write(to, bytes).unwrap();
    rusqlite::Connection::open(to).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::HistoryConfig;
    use crate::memory::types::Scope;

    fn policy(dir: &Path) -> Policy {
        Policy {
            archive_keep_days: 30,
            memory_keep_days: 0,
            backup_keep: 2,
            backup_every: Duration::from_secs(3600),
            backup_dir: dir.join("backups"),
        }
    }

    /// Two sessions: an old ended one, and a current one with old and new
    /// passages. A memory unused for a year.
    fn filled(dir: &Path) -> Store {
        let s = Store::open(Scope::Project, dir.join("memory.db")).unwrap();
        {
            let conn = s.conn();
            let g = conn.lock().unwrap();
            let old = now() - 100 * DAY;
            g.execute(
                "INSERT INTO sessions(id, started_at, ended_at) VALUES (1, ?, ?)",
                params![old, old],
            )
            .unwrap();
            g.execute(
                "INSERT INTO sessions(id, started_at) VALUES (2, ?)",
                params![old],
            )
            .unwrap();
            for (id, session, at) in [(1, 1, old), (2, 1, old), (3, 2, old), (4, 2, now())] {
                g.execute(
                    "INSERT INTO chunks(id, session_id, seq, role, content, token_count, created_at)
                     VALUES (?, ?, ?, 'user', ?, 1, ?)",
                    params![id, session, id, format!("passage {id}"), at],
                )
                .unwrap();
                crate::memory::vectors::put(
                    &g,
                    crate::memory::vectors::Table::Chunks,
                    id,
                    "m",
                    &[1.0, 0.0],
                )
                .unwrap();
            }
            g.execute(
                "INSERT INTO memories(id, kind, content, source, created_at, updated_at, last_used_at)
                 VALUES (1, 'project', 'stale fact', 'extracted', ?, ?, ?)",
                params![old, old, now() - 365 * DAY],
            )
            .unwrap();
            g.execute("INSERT INTO meta(k, v) VALUES ('extracted_seq:1', '2')", [])
                .unwrap();
        }
        s
    }

    fn count(s: &Store, sql: &str) -> i64 {
        s.conn()
            .lock()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn old_passages_go_to_the_log_after_a_backup_that_still_has_them() {
        let d = tempfile::tempdir().unwrap();
        let s = filled(d.path());
        let mut log = Transcript::at(d.path().join("log"), &HistoryConfig::default());
        let r = maintain(&s, &policy(d.path()), Some(&mut log)).unwrap();
        assert_eq!((r.passages, r.sessions, r.memories), (3, 1, 0));
        assert_eq!(count(&s, "SELECT count(*) FROM chunks"), 1);
        assert_eq!(
            count(&s, "SELECT count(*) FROM chunk_vectors"),
            1,
            "vectors go along"
        );
        assert_eq!(
            count(
                &s,
                "SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH 'passage'"
            ),
            1,
            "and search entries"
        );
        assert_eq!(
            count(&s, "SELECT count(*) FROM sessions"),
            1,
            "the current one stays"
        );
        assert_eq!(
            count(
                &s,
                "SELECT count(*) FROM meta WHERE k GLOB 'extracted_seq:*'"
            ),
            0
        );
        assert_eq!(
            count(&s, "SELECT count(*) FROM memories"),
            1,
            "memory_keep_days = 0"
        );

        // The log has them.
        let f = fs::read_dir(d.path().join("log"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let text =
            String::from_utf8(zstd::stream::decode_all(fs::File::open(f.path()).unwrap()).unwrap())
                .unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["kind"], "memory");
        assert_eq!(lines[0]["data"]["table"], "passage");
        assert_eq!(lines[0]["data"]["row"]["content"], "passage 1");
        assert_eq!(lines[3]["data"]["table"], "session");

        // The backup was taken first: it has all four, and opens.
        let b = r.backup.unwrap();
        assert!(b.to_string_lossy().ends_with(EXT));
        let restored = restore(&b, &d.path().join("restored.db"));
        let n: i64 = restored
            .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 4);
        // Not again within backup_every.
        let again = maintain(&s, &policy(d.path()), Some(&mut log)).unwrap();
        assert_eq!(again, Report::default());
    }

    #[test]
    fn unused_memories_expire_and_backups_rotate() {
        let d = tempfile::tempdir().unwrap();
        let s = filled(d.path());
        let mut p = policy(d.path());
        p.memory_keep_days = 180;
        p.backup_every = Duration::ZERO;
        let r = maintain(&s, &p, None).unwrap();
        assert_eq!(r.memories, 1);
        assert_eq!(count(&s, "SELECT count(*) FROM memories"), 0);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(1100));
            maintain(&s, &p, None).unwrap();
        }
        assert_eq!(backups(&p.backup_dir).len(), 2, "backup_keep");
        let leftovers = fs::read_dir(&p.backup_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(leftovers, 0, "no partial files");
    }

    #[test]
    fn nothing_is_deleted_when_the_log_cannot_be_written() {
        let d = tempfile::tempdir().unwrap();
        let s = filled(d.path());
        let blocked = d.path().join("not-a-dir");
        fs::write(&blocked, "").unwrap();
        let mut log = Transcript::at(blocked.join("log"), &HistoryConfig::default());
        let mut p = policy(d.path());
        p.backup_keep = 0;
        assert!(maintain(&s, &p, Some(&mut log)).is_err());
        assert_eq!(count(&s, "SELECT count(*) FROM chunks"), 4);
    }
}
