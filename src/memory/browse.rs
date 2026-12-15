//! Browsing and filing notes in the table of contents (see `tree`). The
//! answers are text for the model: paths it can copy back, counts, and when
//! something is missing, what is there.

use std::sync::Arc;

use rusqlite::Connection;

use crate::memory::MemoryService;
use crate::memory::store::Store;
use crate::memory::tree::{self, Branch, NoteRow, Ref, scope_name};
use crate::memory::types::{MemoryError, RetrievedItem, Scope};
use crate::memory::vectors::{self, Table};

/// Most notes listed for one branch; the rest are counted.
const MAX_LISTED: usize = 60;

fn date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
}

fn err(e: MemoryError) -> String {
    e.to_string()
}

fn plural(n: i64) -> String {
    format!("{n} note{}", if n == 1 { "" } else { "s" })
}

fn branch_line(
    conn: &Connection,
    scope: Scope,
    b: &Branch,
    indent: usize,
    out: &mut String,
) -> Result<(), String> {
    let n = tree::count_below(conn, b.id).map_err(err)?;
    let path = tree::path_of(conn, scope, b.id).map_err(err)?;
    let summary = if b.summary.is_empty() {
        b.title.clone()
    } else {
        b.summary.clone()
    };
    out.push_str(&format!(
        "{}{path}  {summary}  [{}]\n",
        "  ".repeat(indent),
        plural(n)
    ));
    Ok(())
}

/// A branch's children, to `depth` levels.
fn branches_below(
    conn: &Connection,
    scope: Scope,
    parent: Option<i64>,
    indent: usize,
    depth: usize,
    out: &mut String,
) -> Result<(), String> {
    for b in tree::children(conn, parent).map_err(err)? {
        branch_line(conn, scope, &b, indent, out)?;
        if depth > 1 {
            branches_below(conn, scope, Some(b.id), indent + 1, depth - 1, out)?;
        }
    }
    Ok(())
}

fn note_lines(notes: &[NoteRow], scope: Scope, indent: usize, out: &mut String) {
    for n in notes.iter().take(MAX_LISTED) {
        out.push_str(&format!(
            "{}{}#{}  {}  ({})\n",
            "  ".repeat(indent),
            scope_name(scope),
            n.id,
            n.title,
            date(n.updated_at)
        ));
    }
    if notes.len() > MAX_LISTED {
        out.push_str(&format!(
            "{}{} more notes here; search, or file some of these under new branches\n",
            "  ".repeat(indent),
            notes.len() - MAX_LISTED
        ));
    }
}

impl MemoryService {
    fn store_for(&self, scope: Scope) -> Arc<Store> {
        match scope {
            Scope::Global => Arc::clone(&self.global),
            Scope::Project => Arc::clone(&self.project),
        }
    }

    async fn on_db<T: Send + 'static>(
        &self,
        scope: Scope,
        f: impl FnOnce(&Connection) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let store = self.store_for(scope);
        tokio::task::spawn_blocking(move || {
            let conn = store.conn();
            let guard = conn
                .lock()
                .map_err(|_| "memory lock poisoned".to_string())?;
            f(&guard)
        })
        .await
        .map_err(|e| format!("join error: {e}"))?
    }

    fn scopes(r: &Ref) -> Vec<Scope> {
        match r.scope {
            Some(s) => vec![s],
            None => vec![Scope::Project, Scope::Global],
        }
    }

    /// The table of contents under a path, `depth` levels of branches deep.
    pub async fn toc(&self, r: &Ref, depth: usize) -> Result<String, String> {
        let depth = depth.clamp(1, tree::MAX_DEPTH);
        let mut out = String::new();
        for scope in Self::scopes(r) {
            let segs = r.segments.clone();
            let text = self
                .on_db(scope, move |conn| {
                    let mut out = String::new();
                    if segs.is_empty() {
                        let total: i64 = tree::children(conn, None)
                            .map_err(err)?
                            .iter()
                            .map(|b| tree::count_below(conn, b.id).unwrap_or(0))
                            .sum();
                        out.push_str(&format!("/{}  [{}]\n", scope_name(scope), plural(total)));
                        branches_below(conn, scope, None, 1, depth, &mut out)?;
                        return Ok(out);
                    }
                    match tree::resolve(conn, &segs).map_err(err)? {
                        Ok(Some(b)) => {
                            branch_line(conn, scope, &b, 0, &mut out)?;
                            branches_below(conn, scope, Some(b.id), 1, depth, &mut out)?;
                            note_lines(
                                &tree::notes_in(conn, b.id).map_err(err)?,
                                scope,
                                1,
                                &mut out,
                            );
                            Ok(out)
                        }
                        Ok(None) => Ok(out),
                        Err((at, missing)) => Err(missing_branch(conn, scope, at, &missing)),
                    }
                })
                .await;
            match text {
                Ok(t) => out.push_str(&t),
                // asked of both scopes: a path that exists in one is enough
                Err(e) if r.scope.is_none() => {
                    if Self::scopes(r).len() == 1 {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if out.is_empty() {
            return Err(format!(
                "no branch /{}: start from toc with no path",
                r.segments.join("/")
            ));
        }
        Ok(out)
    }

    /// Where a note lives, as `(scope, row, path of its branch)`.
    async fn find_note(&self, r: &Ref) -> Result<(Scope, NoteRow, String), String> {
        let id = r.note.ok_or("name a note like project#24")?;
        let mut found = Vec::new();
        for scope in Self::scopes(r) {
            let hit = self
                .on_db(scope, move |conn| {
                    let Some(n) = tree::note(conn, id).map_err(err)? else {
                        return Ok(None);
                    };
                    let path = tree::path_of(conn, scope, n.branch_id).map_err(err)?;
                    Ok(Some((n, path)))
                })
                .await?;
            if let Some((n, p)) = hit {
                found.push((scope, n, p));
            }
        }
        match found.len() {
            0 => Err(format!("no note #{id}: search for it")),
            1 => Ok(found.remove(0)),
            _ => Err(format!(
                "note #{id} exists in both memories: say global#{id} or project#{id}"
            )),
        }
    }

    /// A note in full, or a branch as `toc` shows it.
    pub async fn open_ref(&self, r: &Ref) -> Result<String, String> {
        if r.note.is_none() {
            return self.toc(r, 1).await;
        }
        let (scope, n, path) = self.find_note(r).await?;
        Ok(format!(
            "{}#{}  {}\nin {path}  ({}; saved {}, last changed {})\n\n{}\n",
            scope_name(scope),
            n.id,
            n.title,
            n.kind.as_str(),
            date(n.created_at),
            date(n.updated_at),
            n.content.trim()
        ))
    }

    /// Make a branch under an existing one.
    pub async fn make_branch(
        &self,
        parent: &Ref,
        name: &str,
        title: &str,
        summary: &str,
    ) -> Result<String, String> {
        let scope = parent
            .scope
            .ok_or("start the path with /project or /global")?;
        if parent.segments.is_empty() {
            return Err(
                "the top level is fixed (user, feedback, project, reference); \
                        make the branch under one of those"
                    .into(),
            );
        }
        let segs = parent.segments.clone();
        let (name, title, summary) = (name.to_string(), title.to_string(), summary.to_string());
        self.on_db(scope, move |conn| {
            let at = match tree::resolve(conn, &segs).map_err(err)? {
                Ok(Some(b)) => b,
                Ok(None) => return Err("no parent".into()),
                Err((at, missing)) => return Err(missing_branch(conn, scope, at, &missing)),
            };
            let b = tree::make_branch(conn, at.id, &name, &title, &summary)?;
            let mut out = format!("Made {}.", tree::path_of(conn, scope, b.id).map_err(err)?);
            let n = tree::children(conn, Some(at.id)).map_err(err)?.len();
            if n > tree::MAX_CHILDREN {
                out.push_str(&format!(
                    " {} now has {n} branches; consider grouping some under one.",
                    tree::path_of(conn, scope, at.id).map_err(err)?
                ));
            }
            Ok(out)
        })
        .await
    }

    /// Keep a note under a branch. Returns (id, new, path of its branch).
    pub async fn save_under(
        &self,
        content: String,
        parent: &Ref,
        title: Option<String>,
    ) -> Result<(Scope, i64, bool, String), String> {
        let scope = parent
            .scope
            .ok_or("start the path with /project or /global")?;
        let segs = parent.segments.clone();
        if segs.is_empty() {
            return Err("name a branch to keep it under, like /project/feedback; \
                        toc shows the branches"
                .into());
        }
        let (branch_id, kind) = self
            .on_db(scope, move |conn| {
                match tree::resolve(conn, &segs).map_err(err)? {
                    Ok(Some(b)) => Ok((b.id, tree::kind_of(conn, b.id).map_err(err)?)),
                    Ok(None) => Err("no parent".into()),
                    Err((at, missing)) => Err(missing_branch(conn, scope, at, &missing)),
                }
            })
            .await?;
        let (id, new) = self.note(content, kind, scope).await.map_err(err)?;
        let path = self
            .on_db(scope, move |conn| {
                if new {
                    tree::file_note(conn, id, branch_id, title.as_deref()).map_err(err)?;
                }
                let at = tree::note(conn, id).map_err(err)?.map(|n| n.branch_id);
                tree::path_of(conn, scope, at.unwrap_or(branch_id)).map_err(err)
            })
            .await?;
        Ok((scope, id, new, path))
    }

    /// Delete notes, or empty branches, the model names. One line for each,
    /// saying what went (the title and where it was filed) or why it stayed.
    /// Returns (text, how many went).
    pub async fn forget_refs(&self, refs: &[Ref]) -> (String, usize) {
        let mut lines = Vec::new();
        let mut gone = 0;
        for r in refs {
            let one = if r.note.is_some() {
                self.forget_note(r).await
            } else {
                self.forget_branch(r).await
            };
            match one {
                Ok(t) => {
                    gone += 1;
                    lines.push(t);
                }
                Err(e) => lines.push(e),
            }
        }
        (lines.join("\n"), gone)
    }

    async fn embed_one(&self, text: &str) -> Result<Option<Vec<f32>>, MemoryError> {
        Ok(self
            .embed
            .embed(vec![text.to_string()])
            .await?
            .and_then(|mut v| v.pop()))
    }

    fn embed_model(&self) -> String {
        self.embed.model().to_string()
    }

    async fn forget_note(&self, r: &Ref) -> Result<String, String> {
        let (scope, n, path) = self.find_note(r).await?;
        let id = n.id;
        self.on_db(scope, move |conn| {
            // The vector goes with it (ON DELETE CASCADE), the FTS entry too (triggers).
            conn.execute("DELETE FROM memories WHERE id = ?", [id])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await?;
        Ok(format!(
            "Forgot {}#{id} \"{}\" (was under {path}).",
            scope_name(scope),
            n.title
        ))
    }

    /// A branch with nothing in it and nothing below it, and not one of the
    /// four at the top.
    async fn forget_branch(&self, r: &Ref) -> Result<String, String> {
        let scope = r.scope.ok_or("start the path with /project or /global")?;
        let segs = r.segments.clone();
        let shown = format!("/{}/{}", scope_name(scope), segs.join("/"));
        if segs.len() < 2 {
            return Err(format!(
                "{shown} stays: the top branches (user, feedback, project, reference) cannot be removed"
            ));
        }
        self.on_db(scope, move |conn| {
            let b = match tree::resolve(conn, &segs).map_err(err)? {
                Ok(Some(b)) => b,
                Ok(None) => return Err(format!("{shown}: nothing to remove")),
                Err((at, missing)) => return Err(missing_branch(conn, scope, at, &missing)),
            };
            let kids = tree::children(conn, Some(b.id)).map_err(err)?.len();
            let notes = tree::count_below(conn, b.id).map_err(err)?;
            if kids > 0 || notes > 0 {
                return Err(format!(
                    "{shown} stays: it still holds {} and {kids} branch{}. Forget or move \
                     them first (a branch is removed only when it is empty)",
                    plural(notes),
                    if kids == 1 { "" } else { "es" }
                ));
            }
            conn.execute("DELETE FROM branches WHERE id = ?", [b.id])
                .map_err(|e| e.to_string())?;
            Ok(format!("Removed the empty branch {shown}."))
        })
        .await
    }

    /// Rewrite a note in place (same number, same branch): new text, and
    /// optionally a new title. Its search vector is made again.
    pub async fn edit_note(
        &self,
        note: &Ref,
        content: String,
        title: Option<String>,
    ) -> Result<String, String> {
        let (scope, n, path) = self.find_note(note).await?;
        let emb = self
            .embed_one(&content)
            .await
            .map_err(|e| format!("could not make the search vector: {e}"))?;
        let model = self.embed_model();
        let id = n.id;
        let new_title = match title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            Some(t) => Some(t),
            // a title that was only the start of the old text follows the new text
            None if n.title == tree::derive_title(&n.content) => None,
            None => Some(n.title.clone()),
        };
        self.on_db(scope, move |conn| {
            let ts = chrono::Utc::now().timestamp();
            conn.execute(
                "UPDATE memories SET content = ?, title = ?, updated_at = ? WHERE id = ?",
                rusqlite::params![content, new_title, ts, id],
            )
            .map_err(|e| e.to_string())?;
            conn.execute("DELETE FROM memory_vectors WHERE id = ?", [id])
                .map_err(|e| e.to_string())?;
            if let Some(v) = emb {
                vectors::put(conn, Table::Memories, id, &model, &v).map_err(err)?;
            }
            Ok(())
        })
        .await?;
        Ok(format!(
            "Rewrote {}#{id} (under {path}).",
            scope_name(scope)
        ))
    }

    /// Re-file a note under another branch of the same memory.
    pub async fn move_note(&self, note: &Ref, to: &Ref) -> Result<String, String> {
        let (scope, n, _) = self.find_note(note).await?;
        if to.scope.is_some_and(|s| s != scope) {
            return Err("a note stays in its own memory (global or project)".into());
        }
        let segs = to.segments.clone();
        if segs.is_empty() {
            return Err("name the branch to move it to, like /project/reference".into());
        }
        let id = n.id;
        self.on_db(scope, move |conn| {
            match tree::resolve(conn, &segs).map_err(err)? {
                Ok(Some(b)) => {
                    tree::file_note(conn, id, b.id, None).map_err(err)?;
                    Ok(format!(
                        "Moved {}#{id} to {}.",
                        scope_name(scope),
                        tree::path_of(conn, scope, b.id).map_err(err)?
                    ))
                }
                Ok(None) => Err("no parent".into()),
                Err((at, missing)) => Err(missing_branch(conn, scope, at, &missing)),
            }
        })
        .await
    }

    /// The branch path of each result that is a note, so that a result says
    /// where it is filed.
    pub async fn paths_of(&self, items: &[RetrievedItem]) -> Vec<Option<String>> {
        let mut out = vec![None; items.len()];
        for scope in [Scope::Global, Scope::Project] {
            let ids: Vec<(usize, i64)> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.scope == scope && it.kind.is_some())
                .map(|(i, it)| (i, it.id))
                .collect();
            if ids.is_empty() {
                continue;
            }
            let got = self
                .on_db(scope, move |conn| {
                    let mut v = Vec::new();
                    for (i, id) in ids {
                        if let Some(n) = tree::note(conn, id).map_err(err)? {
                            v.push((i, tree::path_of(conn, scope, n.branch_id).map_err(err)?));
                        }
                    }
                    Ok(v)
                })
                .await
                .unwrap_or_default();
            for (i, p) in got {
                out[i] = Some(p);
            }
        }
        out
    }

    /// Give a new note its title (and keep its branch).
    pub async fn save_title(
        &self,
        scope: Scope,
        id: i64,
        title: &str,
        _under: &Ref,
    ) -> Result<(), String> {
        let title = title
            .trim()
            .chars()
            .take(tree::MAX_TITLE)
            .collect::<String>();
        self.on_db(scope, move |conn| {
            conn.execute(
                "UPDATE memories SET title = ? WHERE id = ?",
                rusqlite::params![title, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .await
    }

    /// One line for the recall block: the branches there are to browse.
    pub async fn branch_hint(&self) -> String {
        let mut parts = Vec::new();
        for scope in [Scope::Project, Scope::Global] {
            let got = self
                .on_db(scope, move |conn| {
                    let mut v = Vec::new();
                    for b in tree::children(conn, None).map_err(err)? {
                        let n = tree::count_below(conn, b.id).map_err(err)?;
                        if n > 0 {
                            v.push(format!("/{}/{} ({n})", scope_name(scope), b.slug));
                        }
                    }
                    Ok(v)
                })
                .await
                .unwrap_or_default();
            parts.extend(got);
        }
        parts.join(", ")
    }
}

/// What to say when a path stops: the branches that are there.
fn missing_branch(conn: &Connection, scope: Scope, at: Option<Branch>, missing: &str) -> String {
    let (here, parent) = match &at {
        Some(b) => (
            tree::path_of(conn, scope, b.id).unwrap_or_default(),
            Some(b.id),
        ),
        None => (format!("/{}", scope_name(scope)), None),
    };
    let names: Vec<String> = tree::children(conn, parent)
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.slug)
        .collect();
    let near = names
        .iter()
        .find(|n| {
            n.starts_with(&missing[..missing.len().min(3)]) || missing.starts_with(n.as_str())
        })
        .map(|n| format!(" Did you mean {here}/{n}?"))
        .unwrap_or_default();
    let list = if names.is_empty() {
        "it has no branches yet".to_string()
    } else {
        format!("it has: {}", names.join(", "))
    };
    format!("No branch '{missing}' under {here}; {list}.{near} Make one with action branch.")
}
