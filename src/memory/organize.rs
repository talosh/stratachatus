//! The librarian: asks the model to file notes that still hang directly under
//! a top branch (as every note did after the upgrade, and as extracted notes
//! do) under topic branches, making branches where several notes share a
//! topic. It changes where notes are filed and what they are titled, never
//! what they say. A batch is applied only when the reply is whole, so a
//! stopped request changes nothing.

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::{Connection, params};
use serde::Deserialize;

use crate::api::client::ApiClient;
use crate::api::types::{ChatRequest, Message};
use crate::memory::MemoryService;
use crate::memory::tree::{self, scope_name};
use crate::memory::types::{MemoryError, Scope};

/// Notes offered in one request.
pub const BATCH: usize = 40;
/// Longest text of a note shown to the model.
const SHOWN_CHARS: usize = 300;
const MAX_TOKENS: u32 = 4096;

const PROMPT: &str = "\
You keep a table of contents for an assistant's long-term notes. Notes hang under \
branches written as paths such as /feedback/trading. The top branches are fixed: \
/user, /feedback, /project, /reference; a note must stay under the top branch of \
its own kind (shown with it). Below them you make topic branches.\n\
File each note you are given under the branch where its author would look for it \
later. Use an existing branch when one fits. Make a new branch when at least three \
notes share a topic (name: lower case words joined by hyphens; summary: one line, \
what belongs in it). Branches go at most three levels below the top one and should \
hold about a dozen entries, so split a crowded one. Leave a note out when unsure; \
it will be offered again. Give each note a title of at most 80 characters that says \
what it is without opening it; do not change its meaning.\n\
Reply with ONLY this JSON, no prose:\n\
{\"branches\": [{\"parent\": \"/feedback\", \"name\": \"trading\", \"summary\": \"...\"}], \
\"notes\": [{\"id\": 12, \"parent\": \"/feedback/trading\", \"title\": \"...\"}]}\n\
List a branch before the notes or branches that use it.";

#[derive(Debug, Default, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub branches: Vec<PlanBranch>,
    #[serde(default)]
    pub notes: Vec<PlanNote>,
}

#[derive(Debug, Deserialize)]
pub struct PlanBranch {
    pub parent: String,
    pub name: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Deserialize)]
pub struct PlanNote {
    pub id: i64,
    pub parent: String,
    #[serde(default)]
    pub title: Option<String>,
}

pub fn parse_plan(raw: &str) -> Option<Plan> {
    let t = raw.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    let t = t.trim().trim_end_matches("```").trim();
    // a reply with prose around the object
    let t = match (t.find('{'), t.rfind('}')) {
        (Some(a), Some(b)) if b > a => &t[a..=b],
        _ => t,
    };
    serde_json::from_str(t).ok()
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Filed {
    pub notes: usize,
    pub branches: usize,
    /// Notes still directly under a top branch, in both memories.
    pub unsorted: i64,
    /// Notes offered to the model (0: nothing left to offer).
    pub offered: usize,
}

fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Apply a plan to one database. Only notes in `offered` are touched, only
/// under a branch of their own kind; anything else in the plan is skipped.
pub fn apply(conn: &Connection, offered: &HashSet<i64>, plan: &Plan) -> (usize, usize) {
    let (mut notes, mut branches) = (0, 0);
    for b in &plan.branches {
        let Ok(Ok(Some(parent))) = tree::resolve(conn, &segments(&b.parent)) else {
            continue;
        };
        if tree::make_branch(conn, parent.id, &b.name, &b.name, &b.summary).is_ok() {
            branches += 1;
        }
    }
    for n in &plan.notes {
        if !offered.contains(&n.id) {
            continue;
        }
        let Ok(Ok(Some(to))) = tree::resolve(conn, &segments(&n.parent)) else {
            continue;
        };
        let Ok(Some(row)) = tree::note(conn, n.id) else {
            continue;
        };
        if tree::kind_of(conn, to.id).ok() != Some(row.kind) || to.id == row.branch_id {
            continue;
        }
        if tree::file_note(conn, n.id, to.id, n.title.as_deref()).is_ok() {
            notes += 1;
        }
    }
    (notes, branches)
}

/// Branches of a memory as lines for the prompt (the fixed top ones included).
fn branch_lines(conn: &Connection, scope: Scope) -> Result<String, MemoryError> {
    let mut out = String::new();
    fn walk(
        conn: &Connection,
        scope: Scope,
        parent: Option<i64>,
        out: &mut String,
    ) -> Result<(), MemoryError> {
        for b in tree::children(conn, parent)? {
            let path = tree::path_of(conn, scope, b.id)?;
            let path = path
                .strip_prefix(&format!("/{}", scope_name(scope)))
                .unwrap_or(&path);
            let n = tree::count_below(conn, b.id)?;
            out.push_str(&format!("{path}  {}  [{n}]\n", b.summary));
            walk(conn, scope, Some(b.id), out)?;
        }
        Ok(())
    }
    walk(conn, scope, None, &mut out)?;
    Ok(out)
}

/// Notes directly under a top branch, from after `cursor`, wrapping round.
fn unsorted(
    conn: &Connection,
    cursor: i64,
    limit: usize,
) -> Result<Vec<(i64, String, String)>, MemoryError> {
    let q = |after: i64, limit: usize| -> Result<Vec<(i64, String, String)>, MemoryError> {
        let mut stmt = conn.prepare(
            "SELECT m.id, m.kind, m.content FROM memories m JOIN branches b ON b.id = m.branch_id
             WHERE b.parent_id IS NULL AND m.id > ? ORDER BY m.id LIMIT ?",
        )?;
        let rows = stmt.query_map(params![after, limit as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let mut got = q(cursor, limit)?;
    if got.is_empty() && cursor > 0 {
        got = q(0, limit)?;
    }
    Ok(got)
}

fn count_unsorted(conn: &Connection) -> Result<i64, MemoryError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM memories m JOIN branches b ON b.id = m.branch_id
         WHERE b.parent_id IS NULL",
        [],
        |r| r.get(0),
    )?)
}

fn cursor_key(scope: Scope) -> String {
    format!("organize_cursor:{}", scope_name(scope))
}

async fn ask(api: &ApiClient, model: String, user: String) -> Result<String, MemoryError> {
    let msg = |role: &str, text: String| Message {
        role: role.into(),
        content: Some(text),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    };
    let req = ChatRequest {
        model,
        messages: vec![msg("system", PROMPT.into()), msg("user", user)],
        stream: true,
        tools: None,
        think: false,
        max_tokens: Some(MAX_TOKENS),
        chat_template_kwargs: None,
        reasoning_effort: crate::thinking::quiet_word(),
        reasoning_budget_tokens: None,
        wire: None,
    };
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
    // One-off: strata keeps no conversation checkpoint for it.
    let extra = serde_json::json!({"strata_checkpoint": false});
    let (sent, buf) = tokio::join!(api.chat_stream_with(req, extra, tx), collect);
    sent.map_err(|e| MemoryError::Http(format!("{e:#}")))?;
    Ok(buf)
}

impl MemoryService {
    /// One pass: a batch of unsorted notes from each memory. Errors when the
    /// server fails or answers something that is not the JSON asked for.
    pub async fn organize(&self, api: &ApiClient, model: String) -> Result<Filed, MemoryError> {
        let mut done = Filed::default();
        for (scope, store) in [
            (Scope::Project, Arc::clone(&self.project)),
            (Scope::Global, Arc::clone(&self.global)),
        ] {
            let s = Arc::clone(&store);
            let (batch, lines) = tokio::task::spawn_blocking(move || -> Result<_, MemoryError> {
                let conn = s.conn();
                let g = conn.lock().expect("poisoned");
                let cursor: i64 = g
                    .query_row("SELECT v FROM meta WHERE k = ?", [cursor_key(scope)], |r| {
                        r.get::<_, String>(0)
                    })
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let batch = unsorted(&g, cursor, BATCH)?;
                Ok((batch, branch_lines(&g, scope)?))
            })
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??;
            if batch.is_empty() {
                continue;
            }
            done.offered += batch.len();
            let mut user = format!("Branches now:\n{lines}\nNotes to file (id, kind, text):\n");
            for (id, kind, content) in &batch {
                let one: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
                let shown: String = one.chars().take(SHOWN_CHARS).collect();
                user.push_str(&format!("{id} | {kind} | {shown}\n"));
            }
            let reply = ask(api, model.clone(), user).await?;
            let plan = parse_plan(&reply).ok_or(MemoryError::BadExtraction)?;
            let offered: HashSet<i64> = batch.iter().map(|b| b.0).collect();
            let last = batch.last().map(|b| b.0).unwrap_or(0);
            let s = Arc::clone(&store);
            let (n, b) = tokio::task::spawn_blocking(move || -> Result<_, MemoryError> {
                let conn = s.conn();
                let g = conn.lock().expect("poisoned");
                let r = apply(&g, &offered, &plan);
                g.execute(
                    "INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)",
                    params![cursor_key(scope), last.to_string()],
                )?;
                Ok(r)
            })
            .await
            .map_err(|e| MemoryError::Http(format!("join: {e}")))??;
            done.notes += n;
            done.branches += b;
        }
        for store in [Arc::clone(&self.project), Arc::clone(&self.global)] {
            done.unsorted += tokio::task::spawn_blocking(move || {
                let conn = store.conn();
                let g = conn.lock().expect("poisoned");
                count_unsorted(&g).unwrap_or(0)
            })
            .await
            .unwrap_or(0);
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Kind;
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
    fn the_plan_is_read_from_fences_and_prose() {
        let p = parse_plan(
            "```json\n{\"branches\":[],\"notes\":[{\"id\":3,\"parent\":\"/user\"}]}\n```",
        )
        .unwrap();
        assert_eq!(p.notes[0].id, 3);
        assert!(parse_plan("Here you go: {\"notes\": []} done").is_some());
        assert!(parse_plan("no json").is_none());
    }

    #[test]
    fn a_plan_files_offered_notes_under_their_own_kind_only() {
        let c = db();
        let a = add(&c, "feedback", "Maker exits cost less.");
        let b = add(&c, "feedback", "Stops at 2 percent.");
        let other = add(&c, "reference", "Logs are in /var/log.");
        let unoffered = add(&c, "feedback", "Not offered.");
        let plan = parse_plan(&format!(
            r#"{{"branches":[{{"parent":"/feedback","name":"Trading","summary":"trade rules"}},
                           {{"parent":"/nowhere","name":"x","summary":""}}],
                "notes":[{{"id":{a},"parent":"/feedback/trading","title":"Maker exits"}},
                         {{"id":{b},"parent":"/feedback/trading"}},
                         {{"id":{other},"parent":"/feedback/trading"}},
                         {{"id":{unoffered},"parent":"/feedback/trading"}},
                         {{"id":{a},"parent":"/feedback/missing"}}]}}"#
        ))
        .unwrap();
        let offered: HashSet<i64> = [a, b, other].into();
        assert_eq!(apply(&c, &offered, &plan), (2, 1));
        let t = tree::resolve(&c, &["feedback".into(), "trading".into()])
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(tree::note(&c, a).unwrap().unwrap().branch_id, t.id);
        assert_eq!(tree::note(&c, a).unwrap().unwrap().title, "Maker exits");
        // a note of another kind, and one not offered, stay where they were
        let root = |k| tree::root_of(&c, k).unwrap();
        assert_eq!(
            tree::note(&c, other).unwrap().unwrap().branch_id,
            root(Kind::Reference)
        );
        assert_eq!(
            tree::note(&c, unoffered).unwrap().unwrap().branch_id,
            root(Kind::Feedback)
        );
        assert_eq!(count_unsorted(&c).unwrap(), 2);
    }

    #[test]
    fn unsorted_notes_come_in_order_and_wrap_round() {
        let c = db();
        let ids: Vec<i64> = (0..5)
            .map(|i| add(&c, "project", &format!("note {i}")))
            .collect();
        assert_eq!(unsorted(&c, 0, 2).unwrap().len(), 2);
        assert_eq!(unsorted(&c, ids[2], 10).unwrap().len(), 2);
        // past the last: starts again
        assert_eq!(unsorted(&c, ids[4], 10).unwrap().len(), 5);
        let lines = branch_lines(&c, Scope::Project).unwrap();
        assert!(
            lines.contains("/feedback  ") && lines.contains("[5]"),
            "{lines}"
        );
    }
}
