//! The `memory` tool: the model saves and searches long-term notes itself.
//! Without it, the notes in a `<memory>` block came from nowhere the model
//! could reach, and it went looking for memory.db to write into by hand.

use serde::Deserialize;
use serde_json::json;

use crate::api::types::{FunctionDefinition, ToolDefinition};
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
            description: "Long-term memory that lasts across sessions, restarts and \
                compaction; the notes in <memory> blocks come from here. \
                action \"save\": keep one durable fact for later: a decision and its \
                reason, a lesson learned, where something is, a preference of the user. \
                Write it as one short self-contained statement with dates and names; \
                not task progress, which belongs in files or the todo list. A note that \
                says the same as an earlier one is merged with it. \
                action \"search\": saved notes and excerpts of earlier conversations \
                that match a query, best first. Notes written to files are not \
                recalled; notes saved here are, when a later message bears on them."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["save", "search"]},
                    "content": {
                        "type": "string",
                        "description": format!("save: the note, at most {MAX_NOTE_CHARS} characters")
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["project", "reference", "feedback", "user"],
                        "description": "save: project (facts, decisions, state of the work; the \
                            default), reference (where things are: paths, commands, URLs), \
                            feedback (how the user wants things done), user (about the user)"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["project", "global"],
                        "description": "save: project (this folder only) or global (every \
                            project). Default: global for feedback and user, else project"
                    },
                    "query": {"type": "string", "description": "search: what to look for"},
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
        other => (
            format!("memory: unknown action '{other}' (use save or search)"),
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
        Ok((id, true)) => (
            format!(
                "Saved as note #{id} ({}/{}).",
                scope_name(scope),
                kind.as_str()
            ),
            true,
        ),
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
    match svc.find(&query, "", limit).await {
        Ok(items) if items.is_empty() => {
            ("No saved notes or past conversations match.".into(), true)
        }
        Ok(items) => (format_results(&items), true),
        Err(e) => (format!("memory search failed: {e}"), false),
    }
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "global",
        Scope::Project => "project",
    }
}

/// One entry per result, dated as in a `<memory>` block, so that of two
/// that disagree the newer can win.
pub fn format_results(items: &[RetrievedItem]) -> String {
    let mut out = String::new();
    for it in items {
        let date = chrono::DateTime::from_timestamp(it.date, 0).unwrap_or_default();
        let date = date.with_timezone(&chrono::Local).format("%Y-%m-%d");
        let what = match it.kind {
            Some(k) => format!("note #{} {}/{}", it.id, scope_name(it.scope), k.as_str()),
            None => format!("{} conversation excerpt", scope_name(it.scope)),
        };
        out.push_str(&format!("- [{what} {date}] {}\n", it.content.trim()));
    }
    out
}
