//! The `memory` tool: the model saves and searches long-term notes itself.
//! Without it, the notes in a `<memory>` block came from nowhere the model
//! could reach, and it went looking for memory.db to write into by hand.

use serde::Deserialize;
use serde_json::json;

use crate::api::types::{FunctionDefinition, ToolDefinition};
use crate::memory::tree::{Ref, parse_ref};
use crate::memory::{Kind, MemoryService, RetrievedItem, Scope};

pub const NAME: &str = "memory";

/// Longest note: one fact, not a report (a file is the place for those).
pub const MAX_NOTE_CHARS: usize = 2000;
const DEFAULT_RESULTS: usize = 8;
const MAX_RESULTS: usize = 20;

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".into(),
        function: FunctionDefinition {
            name: NAME.into(),
            description: "Your long-term notes, kept across sessions, restarts and compaction, \
                as a table of contents: branches (paths like /project/feedback/trading) hold \
                notes and further branches. Two memories: /project (this folder) and /global \
                (every project). Top level in each: user, feedback, project, reference. The <memory> \
                blocks in your messages come from here and say where each note is filed. \
                To find something: action \"search\" when you know what you want (words or meaning; \
                `under` limits it to a branch; it also finds excerpts of earlier conversations); \
                otherwise \"toc\" (no path: the top; with a path: that branch, `depth` levels), then \
                \"open\" a note (project#24) to read it in full. Each line of a toc has a summary: \
                judge from it before opening. \
                To keep something: \"save\" it under the branch where you would look for it later \
                (`parent`; toc shows them). Without `parent` it goes under the kind. One note, one \
                idea, written as a short self-contained statement with dates, names and the reason: \
                a decision, a lesson, where something is, what the user prefers; not task progress \
                (files and the todo list are for that). `title`: a short name for the note. A note \
                that says the same as an earlier one is merged with it. \"branch\" makes a new \
                branch (`parent`, `name`, `summary`) when none fits; branches go at most 4 deep and \
                should hold about 12 entries: split a crowded one. \"move\" re-files a note \
                (`path` = the note, `parent` = the branch). Notes may be old or wrong: look at the \
                date. To correct one, \"edit\" it (`path`, new `content`, optionally a new \
                `title`): same number, same place. To remove what is obsolete, wrong or \
                duplicated, \"forget\" it (`path`: one or several notes, like \
                `project#309 project#323`, or an empty branch); a forgotten note is gone for \
                good, so first \"open\" it and be sure, and when two notes say the same, keep \
                the better one and forget the other. Do not keep changing state (open orders, \
                prices, positions) as notes: files are for that; forget such notes as you find them."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["toc", "open", "search", "save", "branch", "move", "edit", "forget"]},
                    "path": {
                        "type": "string",
                        "description": "toc, open, move, edit: a branch (/project/feedback) or a note \
                            (project#24, global#3); forget: one or more notes separated by spaces \
                            (project#309 project#323), or an empty branch. toc without it: the top \
                            level of both memories"
                    },
                    "depth": {"type": "integer", "description": "toc: levels of branches to show, default 2"},
                    "parent": {
                        "type": "string",
                        "description": "save, branch, move: the branch to file under, like /project/feedback/trading"
                    },
                    "name": {"type": "string", "description": "branch: short name of the new branch, lower case words (maker-exits)"},
                    "title": {"type": "string", "description": "save, edit: short name of the note (at most 80 characters); branch: title of the branch"},
                    "summary": {"type": "string", "description": "branch: one line saying what belongs in it (at most 200 characters)"},
                    "content": {
                        "type": "string",
                        "description": format!("save, edit: the note, at most {MAX_NOTE_CHARS} characters")
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["project", "reference", "feedback", "user"],
                        "description": "save without parent: project (facts, decisions, state of the \
                            work; the default), reference (where things are), feedback (how the user \
                            wants things done), user (about the user)"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["project", "global"],
                        "description": "save without parent: project (this folder only) or global \
                            (every project). Default: global for feedback and user, else project"
                    },
                    "query": {"type": "string", "description": "search: what to look for"},
                    "under": {"type": "string", "description": "search: only notes under this branch"},
                    "limit": {
                        "type": "integer",
                        "description": format!("search: most results, default {DEFAULT_RESULTS}, at most {MAX_RESULTS}")
                    }
                },
                "required": ["action"]
            }),
        },
    }
}

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    depth: Option<usize>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    under: Option<String>,
}

/// Run the tool. Returns (text for the model, success).
pub async fn execute(svc: Option<&MemoryService>, arguments: &str) -> (String, bool) {
    let Some(svc) = svc else {
        return ("Memory is not available in this session.".into(), false);
    };
    let args: Args = match serde_json::from_str(arguments) {
        Ok(a) => a,
        Err(e) => return (format!("memory: invalid arguments: {e}"), false),
    };
    match args.action.as_str() {
        "save" => save(svc, args).await,
        "search" => search(svc, args).await,
        "toc" => toc(svc, args).await,
        "open" => open(svc, args).await,
        "branch" => branch(svc, args).await,
        "move" => mv(svc, args).await,
        "edit" => edit(svc, args).await,
        "forget" => forget(svc, args).await,
        other => (
            format!("memory: unknown action '{other}' (toc, open, search, save, branch, move)"),
            false,
        ),
    }
}

async fn save(svc: &MemoryService, args: Args) -> (String, bool) {
    let content = args.content.unwrap_or_default().trim().to_string();
    if content.is_empty() {
        return ("memory save: content is empty".into(), false);
    }
    let chars = content.chars().count();
    if chars > MAX_NOTE_CHARS {
        return (
            format!(
                "memory save: the note has {chars} characters, at most {MAX_NOTE_CHARS}: \
                 keep one fact per note, and put longer texts in a file (a note can say \
                 where it is)"
            ),
            false,
        );
    }
    if let Some(parent) = args.parent.as_deref() {
        let r = match parse_ref(parent) {
            Ok(r) => r,
            Err(e) => return (format!("memory save: {e}"), false),
        };
        return match svc.save_under(content, &r, args.title).await {
            Ok((scope, id, true, path)) => (
                format!("Saved as {}#{id} under {path}.", scope_name(scope)),
                true,
            ),
            Ok((scope, id, false, path)) => (
                format!(
                    "{}#{id} (under {path}) already says this; it is marked as confirmed today.",
                    scope_name(scope)
                ),
                true,
            ),
            Err(e) => (format!("memory save: {e}"), false),
        };
    }
    let kind = match args.kind.as_deref() {
        None => Kind::Project,
        Some(k) => match Kind::parse(k) {
            Some(k) => k,
            None => {
                return (
                    format!("memory save: unknown kind '{k}' (project, reference, feedback, user)"),
                    false,
                );
            }
        },
    };
    let scope = match args.scope.as_deref() {
        Some("global") => Scope::Global,
        Some("project") => Scope::Project,
        None => match kind {
            Kind::User | Kind::Feedback => Scope::Global,
            Kind::Project | Kind::Reference => Scope::Project,
        },
        Some(s) => {
            return (
                format!("memory save: unknown scope '{s}' (project or global)"),
                false,
            );
        }
    };
    match svc.note(content, kind, scope).await {
        Ok((id, true)) => {
            if let Some(t) = args.title.as_deref().filter(|t| !t.trim().is_empty()) {
                let r = Ref {
                    scope: Some(scope),
                    segments: vec![kind.as_str().to_string()],
                    note: None,
                };
                let _ = svc.save_title(scope, id, t, &r).await;
            }
            (
                format!(
                    "Saved as note #{id} ({}/{}). Under /{}/{}; file it in a topic branch with move.",
                    scope_name(scope),
                    kind.as_str(),
                    scope_name(scope),
                    kind.as_str()
                ),
                true,
            )
        }
        Ok((id, false)) => (
            format!(
                "Note #{id} ({}/{}) already says this; it is marked as confirmed today.",
                scope_name(scope),
                kind.as_str()
            ),
            true,
        ),
        Err(e) => (format!("memory save failed: {e}"), false),
    }
}

async fn search(svc: &MemoryService, args: Args) -> (String, bool) {
    let query = args.query.unwrap_or_default().trim().to_string();
    if query.is_empty() {
        return ("memory search: query is empty".into(), false);
    }
    let limit = args.limit.unwrap_or(DEFAULT_RESULTS).clamp(1, MAX_RESULTS);
    let under = args
        .under
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    // Asked for more than shown when a branch narrows it: the best hits
    // overall may lie elsewhere.
    let ask = if under.is_some() {
        MAX_RESULTS * 3
    } else {
        limit
    };
    match svc.find(&query, "", ask).await {
        Ok(items) => {
            let paths = svc.paths_of(&items).await;
            let mut keep = Vec::new();
            for (it, p) in items.into_iter().zip(paths) {
                if let Some(u) = under {
                    let u = u.trim_end_matches('/');
                    let inside = p
                        .as_deref()
                        .is_some_and(|p| p == u || p.starts_with(&format!("{u}/")));
                    if !inside {
                        continue;
                    }
                }
                keep.push((it, p));
                if keep.len() >= limit {
                    break;
                }
            }
            if keep.is_empty() {
                let what = under.map(|u| format!(" under {u}")).unwrap_or_default();
                return (
                    format!("No saved notes{what} or past conversations match."),
                    true,
                );
            }
            (format_results(&keep), true)
        }
        Err(e) => (format!("memory search failed: {e}"), false),
    }
}

fn parse(s: Option<&str>, what: &str) -> Result<Ref, String> {
    let s = s
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(format!("{what} is empty"))?;
    parse_ref(s)
}

async fn toc(svc: &MemoryService, args: Args) -> (String, bool) {
    let r = match args
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        None => Ref {
            scope: None,
            segments: Vec::new(),
            note: None,
        },
        Some(p) => match parse_ref(p) {
            Ok(r) => r,
            Err(e) => return (format!("memory toc: {e}"), false),
        },
    };
    if r.note.is_some() {
        return ("memory toc: that is a note; use action open".into(), false);
    }
    match svc.toc(&r, args.depth.unwrap_or(2)).await {
        Ok(t) => (t, true),
        Err(e) => (format!("memory toc: {e}"), false),
    }
}

async fn open(svc: &MemoryService, args: Args) -> (String, bool) {
    let r = match parse(args.path.as_deref(), "path") {
        Ok(r) => r,
        Err(e) => return (format!("memory open: {e}"), false),
    };
    match svc.open_ref(&r).await {
        Ok(t) => (t, true),
        Err(e) => (format!("memory open: {e}"), false),
    }
}

async fn branch(svc: &MemoryService, args: Args) -> (String, bool) {
    let parent = match parse(args.parent.as_deref(), "parent") {
        Ok(r) => r,
        Err(e) => return (format!("memory branch: {e}"), false),
    };
    let name = args.name.unwrap_or_default();
    match svc
        .make_branch(
            &parent,
            &name,
            &args.title.unwrap_or_default(),
            &args.summary.unwrap_or_default(),
        )
        .await
    {
        Ok(t) => (t, true),
        Err(e) => (format!("memory branch: {e}"), false),
    }
}

async fn mv(svc: &MemoryService, args: Args) -> (String, bool) {
    let (note, to) = match (
        parse(args.path.as_deref(), "path"),
        parse(args.parent.as_deref(), "parent"),
    ) {
        (Ok(n), Ok(t)) => (n, t),
        (Err(e), _) | (_, Err(e)) => return (format!("memory move: {e}"), false),
    };
    match svc.move_note(&note, &to).await {
        Ok(t) => (t, true),
        Err(e) => (format!("memory move: {e}"), false),
    }
}

async fn edit(svc: &MemoryService, args: Args) -> (String, bool) {
    let note = match parse(args.path.as_deref(), "path") {
        Ok(n) => n,
        Err(e) => return (format!("memory edit: {e}"), false),
    };
    let content = args.content.unwrap_or_default().trim().to_string();
    let chars = content.chars().count();
    if content.is_empty() || chars > MAX_NOTE_CHARS {
        return (
            format!(
                "memory edit: the new text has {chars} characters, between 1 and {MAX_NOTE_CHARS}"
            ),
            false,
        );
    }
    match svc.edit_note(&note, content, args.title).await {
        Ok(t) => (t, true),
        Err(e) => (format!("memory edit: {e}"), false),
    }
}

async fn forget(svc: &MemoryService, args: Args) -> (String, bool) {
    let list = args.path.as_deref().unwrap_or("");
    let mut refs = Vec::new();
    for word in list
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
    {
        match parse_ref(word) {
            Ok(r) => refs.push(r),
            Err(e) => return (format!("memory forget: {word}: {e}"), false),
        }
    }
    if refs.is_empty() {
        return (
            "memory forget: name what to remove in `path`, like project#309 or \"project#309 project#323\"".into(),
            false,
        );
    }
    if refs.len() > 30 {
        return ("memory forget: at most 30 at a time".into(), false);
    }
    let (text, gone) = svc.forget_refs(&refs).await;
    (text, gone > 0)
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "global",
        Scope::Project => "project",
    }
}

/// One entry per result, dated as in a `<memory>` block, so that of two
/// that disagree the newer can win, and with the branch a note is filed in.
pub fn format_results(items: &[(RetrievedItem, Option<String>)]) -> String {
    let mut out = String::new();
    for (it, path) in items {
        let date = chrono::DateTime::from_timestamp(it.date, 0).unwrap_or_default();
        let date = date.with_timezone(&chrono::Local).format("%Y-%m-%d");
        let what = match it.kind {
            Some(_) => format!(
                "{}#{} in {} {date}",
                scope_name(it.scope),
                it.id,
                path.as_deref().unwrap_or("?")
            ),
            None => format!("{} conversation excerpt {date}", scope_name(it.scope)),
        };
        out.push_str(&format!("- [{what}] {}\n", it.content.trim()));
    }
    out
}
