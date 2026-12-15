//! The table of contents. Notes hang under branches, branches under branches,
//! to a depth of `MAX_DEPTH`. A path names a branch (`/project/feedback/trading`);
//! a note is named by its scope and id (`project#24`), and shown with the
//! path of its branch. The first segment of a path below a scope is a kind,
//! and a note's kind is that of the root it hangs under.
//!
//! Search never depends on the tree (a note filed in the wrong place is still
//! found); the tree is for browsing.

use rusqlite::{Connection, OptionalExtension, params};

use crate::memory::types::{Kind, MemoryError, Scope, now};

/// Deepest branch: /scope/kind/topic/subtopic is the scope plus four.
pub const MAX_DEPTH: usize = 4;
/// A branch with more children than this should be split.
pub const MAX_CHILDREN: usize = 12;
pub const MAX_TITLE: usize = 80;
pub const MAX_SUMMARY: usize = 200;

/// (slug, title, summary) of the branches every database starts with.
pub const ROOTS: [(&str, &str, &str); 4] = [
    (
        "user",
        "About the user",
        "who the user is, their role and preferences",
    ),
    (
        "feedback",
        "How to work",
        "how the user wants things done, corrections and confirmed approaches",
    ),
    (
        "project",
        "The work",
        "facts, decisions and the state of the work, with the reasons",
    ),
    (
        "reference",
        "Where things are",
        "paths, commands, URLs and other pointers",
    ),
];

pub fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "global",
        Scope::Project => "project",
    }
}

#[derive(Debug, Clone)]
pub struct Branch {
    pub id: i64,
    pub slug: String,
    pub title: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct NoteRow {
    pub id: i64,
    pub kind: Kind,
    pub title: String,
    pub content: String,
    pub updated_at: i64,
    pub created_at: i64,
    pub branch_id: i64,
}

/// A note's title: the one saved with it, or the start of its text.
pub fn title_of(title: Option<&str>, content: &str) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => t.to_string(),
        None => derive_title(content),
    }
}

/// The first sentence, or the first words, of at most `MAX_TITLE` characters.
pub fn derive_title(content: &str) -> String {
    let one: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = one.find(". ").unwrap_or(one.len());
    let first = &one[..end];
    if first.chars().count() <= MAX_TITLE {
        return first.trim_end_matches('.').to_string();
    }
    let cut: String = first.chars().take(MAX_TITLE).collect();
    match cut.rfind(' ') {
        Some(i) if i > MAX_TITLE / 2 => cut[..i].to_string(),
        _ => cut,
    }
}

/// A slug: lower case words joined by hyphens.
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(40).collect()
}

/// Where a path or note reference points, before the database is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// None: not said in the reference.
    pub scope: Option<Scope>,
    pub segments: Vec<String>,
    pub note: Option<i64>,
}

/// Parse `/project/feedback/trading`, `project#24`, `/global/user#3`, `#24`,
/// `/`.
pub fn parse_ref(s: &str) -> Result<Ref, String> {
    let s = s.trim();
    let (path, note) = match s.split_once('#') {
        Some((p, n)) => {
            let n: i64 = n
                .trim()
                .parse()
                .map_err(|_| format!("'{n}' is not a note number (like #24)"))?;
            (p, Some(n))
        }
        None => (s, None),
    };
    let mut segments: Vec<String> = path
        .split('/')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let scope = match segments.first().map(String::as_str) {
        Some("global") => Some(Scope::Global),
        Some("project") => Some(Scope::Project),
        _ => None,
    };
    if scope.is_some() {
        segments.remove(0);
    }
    Ok(Ref {
        scope,
        segments,
        note,
    })
}

fn branch_row(r: &rusqlite::Row) -> rusqlite::Result<Branch> {
    Ok(Branch {
        id: r.get(0)?,
        slug: r.get(1)?,
        title: r.get(2)?,
        summary: r.get(3)?,
    })
}

pub fn branch(conn: &Connection, id: i64) -> Result<Option<Branch>, MemoryError> {
    Ok(conn
        .query_row(
            "SELECT id, slug, title, summary FROM branches WHERE id = ?",
            [id],
            branch_row,
        )
        .optional()?)
}

/// The child of `parent` (None: a root) called `slug`.
pub fn child(
    conn: &Connection,
    parent: Option<i64>,
    slug: &str,
) -> Result<Option<Branch>, MemoryError> {
    Ok(conn
        .query_row(
            "SELECT id, slug, title, summary FROM branches
             WHERE COALESCE(parent_id, 0) = COALESCE(?, 0) AND slug = ?",
            params![parent, slug],
            branch_row,
        )
        .optional()?)
}

/// The branch a path of slugs names. Err carries the deepest branch that
/// does exist and what is missing, so the answer can say what is there.
pub type Resolved = Result<Option<Branch>, (Option<Branch>, String)>;

pub fn resolve(conn: &Connection, segments: &[String]) -> Result<Resolved, MemoryError> {
    let mut at: Option<Branch> = None;
    for seg in segments {
        match child(conn, at.as_ref().map(|b| b.id), seg)? {
            Some(b) => at = Some(b),
            None => return Ok(Err((at, seg.clone()))),
        }
    }
    Ok(Ok(at))
}

pub fn children(conn: &Connection, parent: Option<i64>) -> Result<Vec<Branch>, MemoryError> {
    let mut stmt = conn.prepare(
        "SELECT id, slug, title, summary FROM branches
         WHERE COALESCE(parent_id, 0) = COALESCE(?, 0) ORDER BY slug",
    )?;
    let rows = stmt.query_map([parent], branch_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Slugs from the root down to the branch.
pub fn slugs_of(conn: &Connection, id: i64) -> Result<Vec<String>, MemoryError> {
    let mut out = Vec::new();
    let mut at = Some(id);
    while let Some(i) = at {
        let (slug, parent): (String, Option<i64>) = conn.query_row(
            "SELECT slug, parent_id FROM branches WHERE id = ?",
            [i],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        out.push(slug);
        at = parent;
        if out.len() > 16 {
            break; // a cycle cannot be made here; this is only a guard
        }
    }
    out.reverse();
    Ok(out)
}

pub fn path_of(conn: &Connection, scope: Scope, id: i64) -> Result<String, MemoryError> {
    Ok(format!(
        "/{}/{}",
        scope_name(scope),
        slugs_of(conn, id)?.join("/")
    ))
}

pub fn depth_of(conn: &Connection, id: i64) -> Result<usize, MemoryError> {
    Ok(slugs_of(conn, id)?.len())
}

/// Notes in a branch and below it.
pub fn count_below(conn: &Connection, id: i64) -> Result<i64, MemoryError> {
    Ok(conn.query_row(
        "WITH RECURSIVE d(id) AS (
             SELECT ?1 UNION ALL SELECT b.id FROM branches b JOIN d ON b.parent_id = d.id)
         SELECT count(*) FROM memories WHERE branch_id IN (SELECT id FROM d)",
        [id],
        |r| r.get(0),
    )?)
}

fn note_row(r: &rusqlite::Row) -> rusqlite::Result<NoteRow> {
    let title: Option<String> = r.get(2)?;
    let content: String = r.get(3)?;
    Ok(NoteRow {
        id: r.get(0)?,
        kind: Kind::parse(&r.get::<_, String>(1)?).unwrap_or(Kind::Project),
        title: title_of(title.as_deref(), &content),
        content,
        updated_at: r.get(4)?,
        created_at: r.get(5)?,
        branch_id: r.get(6)?,
    })
}

const NOTE_COLS: &str = "id, kind, title, content, updated_at, created_at, COALESCE(branch_id, 0)";

pub fn note(conn: &Connection, id: i64) -> Result<Option<NoteRow>, MemoryError> {
    Ok(conn
        .query_row(
            &format!("SELECT {NOTE_COLS} FROM memories WHERE id = ?"),
            [id],
            note_row,
        )
        .optional()?)
}

/// Notes filed directly in a branch, newest first.
pub fn notes_in(conn: &Connection, branch: i64) -> Result<Vec<NoteRow>, MemoryError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {NOTE_COLS} FROM memories WHERE branch_id = ? ORDER BY updated_at DESC, id DESC"
    ))?;
    let rows = stmt.query_map([branch], note_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The root branch of a kind.
#[cfg(test)]
pub fn root_of(conn: &Connection, kind: Kind) -> Result<i64, MemoryError> {
    child(conn, None, kind.as_str())?
        .map(|b| b.id)
        .ok_or_else(|| MemoryError::Http(format!("no root branch for {}", kind.as_str())))
}

/// The kind of a branch: that of the root it hangs under.
pub fn kind_of(conn: &Connection, id: i64) -> Result<Kind, MemoryError> {
    let slugs = slugs_of(conn, id)?;
    Ok(slugs
        .first()
        .and_then(|s| Kind::parse(s))
        .unwrap_or(Kind::Project))
}

/// Make a branch under `parent` (None: not allowed, roots are fixed).
pub fn make_branch(
    conn: &Connection,
    parent: i64,
    slug: &str,
    title: &str,
    summary: &str,
) -> Result<Branch, String> {
    let slug = slugify(slug);
    if slug.is_empty() {
        return Err("the branch name has no letters or digits".into());
    }
    let depth = depth_of(conn, parent).map_err(|e| e.to_string())?;
    if depth >= MAX_DEPTH {
        return Err(format!(
            "branches go at most {MAX_DEPTH} deep; file this under an existing branch"
        ));
    }
    if child(conn, Some(parent), &slug)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err(format!("the branch '{slug}' already exists there"));
    }
    let title: String = title.trim().chars().take(MAX_TITLE).collect();
    let summary: String = summary.trim().chars().take(MAX_SUMMARY).collect();
    conn.execute(
        "INSERT INTO branches(parent_id, slug, title, summary, created_at) VALUES (?,?,?,?,?)",
        params![
            parent,
            slug,
            if title.is_empty() { &slug } else { &title },
            summary,
            now()
        ],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    branch(conn, id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "branch vanished".to_string())
}

/// File a note under a branch; its kind becomes that of the branch's root.
pub fn file_note(
    conn: &Connection,
    id: i64,
    branch: i64,
    title: Option<&str>,
) -> Result<(), MemoryError> {
    let kind = kind_of(conn, branch)?;
    let title = title.map(|t| t.trim().chars().take(MAX_TITLE).collect::<String>());
    conn.execute(
        "UPDATE memories SET branch_id = ?, kind = ?, title = COALESCE(?, title) WHERE id = ?",
        params![branch, kind.as_str(), title.filter(|t| !t.is_empty()), id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::schema;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        schema::init(&mut c).unwrap();
        c
    }

    fn add(c: &Connection, kind: &str, content: &str) -> i64 {
        c.execute(
            "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
             VALUES (?, ?, 'user_command', 1, 1, 1)",
            params![kind, content],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    #[test]
    fn a_new_database_has_a_root_per_kind_and_a_note_goes_under_its_kind() {
        let c = db();
        assert_eq!(children(&c, None).unwrap().len(), 4);
        let id = add(&c, "feedback", "Use maker exits. They cost less.");
        let n = note(&c, id).unwrap().unwrap();
        let root = root_of(&c, Kind::Feedback).unwrap();
        assert_eq!(n.branch_id, root);
        assert_eq!(n.title, "Use maker exits");
        assert_eq!(count_below(&c, root).unwrap(), 1);
    }

    #[test]
    fn upgrading_files_every_old_note_and_keeps_its_id() {
        let mut c = Connection::open_in_memory().unwrap();
        schema::init(&mut c).unwrap();
        let a = add(&c, "user", "Prefers short answers");
        let b = add(&c, "reference", "Logs are in /var/log/x");
        // as a version 2 database was: no tree
        c.execute_batch(
            "DROP TRIGGER memories_branch; DROP TRIGGER memories_au;
             DROP INDEX memories_branch_ix;
             ALTER TABLE memories DROP COLUMN branch_id;
             ALTER TABLE memories DROP COLUMN title;
             DROP TABLE branches;
             CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN
                 INSERT INTO memories_fts(memories_fts, rowid, content)
                     VALUES ('delete', old.id, old.content);
                 INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);
             END;
             UPDATE meta SET v = '2' WHERE k = 'schema_version';",
        )
        .unwrap();
        assert_eq!(schema::init(&mut c).unwrap(), schema::CURRENT_VERSION);
        let root = |k| root_of(&c, k).unwrap();
        assert_eq!(note(&c, a).unwrap().unwrap().branch_id, root(Kind::User));
        assert_eq!(
            note(&c, b).unwrap().unwrap().branch_id,
            root(Kind::Reference)
        );
        assert_eq!(
            note(&c, b).unwrap().unwrap().title,
            "Logs are in /var/log/x"
        );
    }

    #[test]
    fn branches_nest_to_a_limit_and_names_are_unique() {
        let c = db();
        let fb = root_of(&c, Kind::Feedback).unwrap();
        let t = make_branch(&c, fb, "Trading", "Trading rules", "how to trade").unwrap();
        assert_eq!(t.slug, "trading");
        assert!(make_branch(&c, fb, "trading", "", "").is_err());
        let m = make_branch(&c, t.id, "maker exits", "", "").unwrap();
        let d = make_branch(&c, m.id, "fees", "", "").unwrap();
        assert_eq!(
            slugs_of(&c, d.id).unwrap(),
            ["feedback", "trading", "maker-exits", "fees"]
        );
        assert!(make_branch(&c, d.id, "deeper", "", "").is_err());
    }

    #[test]
    fn filing_moves_a_note_and_changes_its_kind_with_the_root() {
        let c = db();
        let id = add(&c, "project", "BTC stop is at 2 percent");
        let fb = root_of(&c, Kind::Feedback).unwrap();
        let t = make_branch(&c, fb, "trading", "", "").unwrap();
        file_note(&c, id, t.id, Some("BTC stop")).unwrap();
        let n = note(&c, id).unwrap().unwrap();
        assert_eq!(n.kind, Kind::Feedback);
        assert_eq!(n.title, "BTC stop");
        assert_eq!(count_below(&c, fb).unwrap(), 1);
        assert_eq!(
            count_below(&c, root_of(&c, Kind::Project).unwrap()).unwrap(),
            0
        );
    }

    #[test]
    fn references_parse() {
        let r = parse_ref("/project/feedback/trading").unwrap();
        assert_eq!(r.scope, Some(Scope::Project));
        assert_eq!(r.segments, ["feedback", "trading"]);
        assert_eq!(r.note, None);
        let r = parse_ref("global#24").unwrap();
        assert_eq!((r.scope, r.note), (Some(Scope::Global), Some(24)));
        assert_eq!(parse_ref("#7").unwrap().scope, None);
        assert_eq!(parse_ref("/").unwrap().segments.len(), 0);
        assert!(parse_ref("#x").is_err());
    }

    #[test]
    fn titles_are_a_first_sentence_or_a_cut_at_a_word() {
        assert_eq!(derive_title("One thing. Another."), "One thing");
        let long = "word ".repeat(40);
        let t = derive_title(&long);
        assert!(t.chars().count() <= MAX_TITLE && t.ends_with("word"));
        assert_eq!(title_of(Some("  "), "Hello there"), "Hello there");
        assert_eq!(slugify("Maker  Exits!"), "maker-exits");
    }

    #[test]
    fn a_missing_branch_reports_where_the_path_stopped() {
        let c = db();
        let segs = vec!["feedback".to_string(), "nope".to_string()];
        let Err((at, missing)) = resolve(&c, &segs).unwrap() else {
            panic!("found");
        };
        assert_eq!(at.unwrap().slug, "feedback");
        assert_eq!(missing, "nope");
    }
}
