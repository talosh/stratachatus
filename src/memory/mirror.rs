//! A copy of the table of contents as files, for people to browse. The
//! database is the truth; the files are made from it and overwritten, so
//! editing one does nothing. Next to each database, in `memory-tree/`:
//!
//! ```text
//! memory-tree/INDEX.md                      the top, with a note on what this is
//! memory-tree/feedback/INDEX.md             a branch: summary, branches, notes
//! memory-tree/feedback/trading/24-maker-exits.md
//! ```
//!
//! A background thread at the lowest priority looks at the database every
//! `TICK`, and writes when it has changed and then stayed still for a tick,
//! only the files whose text differs. It makes no model calls and takes no
//! lock the chat needs (its own read-only connection; the database is in WAL
//! mode).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::memory::tree::{slugify, title_of};
use crate::memory::types::MemoryError;

pub const DIR: &str = "memory-tree";
const TICK: Duration = Duration::from_secs(20);

/// Where the files of a database go.
pub fn dir_for(db: &Path) -> PathBuf {
    db.parent().unwrap_or(Path::new(".")).join(DIR)
}

fn date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
}

struct Br {
    parent: Option<i64>,
    slug: String,
    title: String,
    summary: String,
}

struct Nt {
    id: i64,
    kind: String,
    title: String,
    content: String,
    created: i64,
    updated: i64,
    branch: i64,
}

fn open_read(db: &Path) -> Result<Connection, MemoryError> {
    let c = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_secs(5))?;
    Ok(c)
}

/// Changes whenever a note, its place or its title, or a branch changes.
fn signature(c: &Connection) -> Result<String, MemoryError> {
    let n: (i64, i64, i64, i64) = c.query_row(
        "SELECT count(*), COALESCE(max(updated_at), 0), COALESCE(sum(branch_id), 0),
                COALESCE(sum(length(COALESCE(title, ''))), 0) FROM memories",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let b: (i64, i64) = c.query_row(
        "SELECT count(*), COALESCE(sum(length(summary) + length(title)), 0) FROM branches",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(format!("{n:?}{b:?}"))
}

/// Every file the database calls for: relative path to text.
fn render(c: &Connection) -> Result<BTreeMap<PathBuf, String>, MemoryError> {
    let mut branches: HashMap<i64, Br> = HashMap::new();
    let mut stmt = c.prepare("SELECT id, parent_id, slug, title, summary FROM branches")?;
    for r in stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            Br {
                parent: r.get(1)?,
                slug: r.get(2)?,
                title: r.get(3)?,
                summary: r.get(4)?,
            },
        ))
    })? {
        let (id, b) = r?;
        branches.insert(id, b);
    }
    let mut notes: Vec<Nt> = Vec::new();
    let mut stmt = c.prepare(
        "SELECT id, kind, title, content, created_at, updated_at, COALESCE(branch_id, 0)
         FROM memories ORDER BY id",
    )?;
    for r in stmt.query_map([], |r| {
        let title: Option<String> = r.get(2)?;
        let content: String = r.get(3)?;
        Ok(Nt {
            id: r.get(0)?,
            kind: r.get(1)?,
            title: title_of(title.as_deref(), &content),
            content,
            created: r.get(4)?,
            updated: r.get(5)?,
            branch: r.get(6)?,
        })
    })? {
        notes.push(r?);
    }

    let dir_of = |mut id: i64| -> PathBuf {
        let mut segs = Vec::new();
        while let Some(b) = branches.get(&id) {
            segs.push(b.slug.clone());
            match b.parent {
                Some(p) => id = p,
                None => break,
            }
            if segs.len() > 16 {
                break;
            }
        }
        segs.iter().rev().collect()
    };

    let mut files: BTreeMap<PathBuf, String> = BTreeMap::new();
    // notes per branch, and notes below it
    let mut direct: HashMap<i64, Vec<&Nt>> = HashMap::new();
    for n in &notes {
        direct.entry(n.branch).or_default().push(n);
    }
    let mut below: HashMap<i64, usize> = HashMap::new();
    for n in &notes {
        let mut at = Some(n.branch);
        let mut guard = 0;
        while let Some(i) = at {
            *below.entry(i).or_default() += 1;
            at = branches.get(&i).and_then(|b| b.parent);
            guard += 1;
            if guard > 16 {
                break;
            }
        }
    }
    let note_file = |n: &Nt| {
        format!("{}-{}.md", n.id, {
            let s = slugify(&n.title);
            if s.is_empty() { "note".to_string() } else { s }
        })
    };

    for n in &notes {
        let dir = dir_of(n.branch);
        let text = format!(
            "# {}\n\nid: {}\nkind: {}\nfiled under: /{}\nsaved: {}\nchanged: {}\n\n{}\n",
            n.title,
            n.id,
            n.kind,
            dir.display(),
            date(n.created),
            date(n.updated),
            n.content.trim()
        );
        files.insert(dir.join(note_file(n)), text);
    }

    let mut ids: Vec<&i64> = branches.keys().collect();
    ids.sort();
    for id in ids {
        let b = &branches[id];
        let dir = dir_of(*id);
        let mut text = format!("# {}\n\n", b.title);
        if !b.summary.is_empty() {
            text.push_str(&format!("{}\n\n", b.summary));
        }
        let mut kids: Vec<(&i64, &Br)> = branches
            .iter()
            .filter(|(_, k)| k.parent == Some(*id))
            .collect();
        kids.sort_by(|a, b| a.1.slug.cmp(&b.1.slug));
        if !kids.is_empty() {
            text.push_str("Branches:\n\n");
            for (kid, k) in kids {
                text.push_str(&format!(
                    "- {}/  {}  ({} notes)\n",
                    k.slug,
                    if k.summary.is_empty() {
                        &k.title
                    } else {
                        &k.summary
                    },
                    below.get(kid).copied().unwrap_or(0)
                ));
            }
            text.push('\n');
        }
        if let Some(ns) = direct.get(id) {
            text.push_str("Notes:\n\n");
            for n in ns {
                text.push_str(&format!(
                    "- {}  {}  ({})\n",
                    note_file(n),
                    n.title,
                    date(n.updated)
                ));
            }
        }
        files.insert(dir.join("INDEX.md"), text);
    }

    let mut top = String::from(
        "# Memory\n\nThis is a copy for reading, made by chatus from the memory database. \
         Editing these files changes nothing: they are written again when the database \
         changes. Use the memory tool or /remember and /forget in chatus to change notes.\n\n\
         Branches:\n\n",
    );
    let mut roots: Vec<(&i64, &Br)> = branches
        .iter()
        .filter(|(_, b)| b.parent.is_none())
        .collect();
    roots.sort_by(|a, b| a.1.slug.cmp(&b.1.slug));
    for (id, b) in roots {
        top.push_str(&format!(
            "- {}/  {}  ({} notes)\n",
            b.slug,
            b.summary,
            below.get(id).copied().unwrap_or(0)
        ));
    }
    files.insert(PathBuf::from("INDEX.md"), top);
    Ok(files)
}

fn ours(name: &str) -> bool {
    name == "INDEX.md"
        || name
            .strip_suffix(".md")
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// What a dump did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Dumped {
    pub written: usize,
    pub removed: usize,
    pub files: usize,
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            dirs.push(p.clone());
            walk(&p, found, dirs);
        } else {
            found.push(p);
        }
    }
}

/// Write the files of `db` under `root`: those that differ, and remove ours
/// that the database no longer calls for.
pub fn dump(db: &Path, root: &Path) -> Result<Dumped, MemoryError> {
    let conn = open_read(db)?;
    let want = render(&conn)?;
    drop(conn);
    let mut out = Dumped {
        files: want.len(),
        ..Default::default()
    };
    for (rel, text) in &want {
        let path = root.join(rel);
        if std::fs::read_to_string(&path).is_ok_and(|old| &old == text) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        out.written += 1;
    }
    let (mut found, mut dirs) = (Vec::new(), Vec::new());
    walk(root, &mut found, &mut dirs);
    for p in found {
        let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if ours(name) && !want.contains_key(&rel) && std::fs::remove_file(&p).is_ok() {
            out.removed += 1;
        }
    }
    // deepest first; a directory with anything left in it stays
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn lower_priority() {
    // SAFETY: setpriority on this thread's own id; no memory is touched.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_priority() {}

/// Start the thread for `(database, directory)` pairs. It ends with the process.
pub fn spawn(pairs: Vec<(PathBuf, PathBuf)>) {
    let _ = std::thread::Builder::new()
        .name("memory-mirror".into())
        .spawn(move || {
            lower_priority();
            let mut seen: Vec<Option<String>> = vec![None; pairs.len()];
            let mut written: Vec<Option<String>> = vec![None; pairs.len()];
            loop {
                std::thread::sleep(TICK);
                for (i, (db, root)) in pairs.iter().enumerate() {
                    let Ok(sig) = open_read(db).and_then(|c| signature(&c)) else {
                        continue;
                    };
                    if written[i].as_ref() == Some(&sig) {
                        continue;
                    }
                    if seen[i].as_ref() != Some(&sig) {
                        seen[i] = Some(sig); // changed: wait for it to settle
                        continue;
                    }
                    let _ = dump(db, root);
                    // after a failure too: it is tried again at the next change
                    written[i] = Some(sig);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::Store;
    use crate::memory::tree;
    use crate::memory::types::Scope;

    fn store(dir: &Path) -> Store {
        Store::open(Scope::Project, dir.join("memory.db")).unwrap()
    }

    #[test]
    fn files_follow_the_tree_and_only_changed_ones_are_written() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        let id = {
            let conn = s.conn();
            let c = conn.lock().unwrap();
            c.execute(
                "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
                 VALUES ('feedback', 'Maker exits cost less. Use them.', 'user_command', 1, 1, 1)",
                [],
            )
            .unwrap();
            let id = c.last_insert_rowid();
            let fb = tree::root_of(&c, crate::memory::Kind::Feedback).unwrap();
            let t = tree::make_branch(&c, fb, "trading", "Trading", "rules for trading").unwrap();
            tree::file_note(&c, id, t.id, None).unwrap();
            id
        };
        let root = dir_for(&d.path().join("memory.db"));
        let first = dump(&d.path().join("memory.db"), &root).unwrap();
        let note = root.join(format!("feedback/trading/{id}-maker-exits-cost-less.md"));
        let text = std::fs::read_to_string(&note).unwrap();
        assert!(
            text.contains("# Maker exits cost less") && text.contains("Use them."),
            "{text}"
        );
        assert!(text.contains("filed under: /feedback/trading"));
        let idx = std::fs::read_to_string(root.join("feedback/trading/INDEX.md")).unwrap();
        assert!(
            idx.contains("rules for trading") && idx.contains("maker-exits-cost-less.md"),
            "{idx}"
        );
        let top = std::fs::read_to_string(root.join("feedback/INDEX.md")).unwrap();
        assert!(
            top.contains("trading/") && top.contains("(1 notes)"),
            "{top}"
        );
        assert!(first.written >= 6 && first.removed == 0);

        // nothing changed: nothing written
        assert_eq!(dump(&d.path().join("memory.db"), &root).unwrap().written, 0);

        // a hand-made file is left alone; a moved note's old file goes
        std::fs::write(root.join("feedback/mine.txt"), "keep").unwrap();
        {
            let conn = s.conn();
            let c = conn.lock().unwrap();
            let r = tree::root_of(&c, crate::memory::Kind::Feedback).unwrap();
            tree::file_note(&c, id, r, None).unwrap();
            c.execute("DELETE FROM branches WHERE slug = 'trading'", [])
                .unwrap();
        }
        let again = dump(&d.path().join("memory.db"), &root).unwrap();
        assert!(again.removed >= 2, "{again:?}");
        assert!(!note.exists() && !root.join("feedback/trading").exists());
        assert!(
            root.join(format!("feedback/{id}-maker-exits-cost-less.md"))
                .exists()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("feedback/mine.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn the_signature_changes_with_notes_titles_and_branches() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        let db = d.path().join("memory.db");
        let a = signature(&open_read(&db).unwrap()).unwrap();
        {
            let conn = s.conn();
            let c = conn.lock().unwrap();
            c.execute(
                "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
                 VALUES ('user', 'x', 'user_command', 1, 1, 1)",
                [],
            )
            .unwrap();
        }
        let b = signature(&open_read(&db).unwrap()).unwrap();
        assert_ne!(a, b);
        {
            let conn = s.conn();
            conn.lock()
                .unwrap()
                .execute("UPDATE memories SET title = 'Named'", [])
                .unwrap();
        }
        assert_ne!(b, signature(&open_read(&db).unwrap()).unwrap());
    }

    #[test]
    fn only_our_file_names_are_ours() {
        assert!(ours("INDEX.md") && ours("24-maker-exits.md"));
        assert!(!ours("notes.md") && !ours("mine.txt") && !ours("-x.md"));
    }
}
