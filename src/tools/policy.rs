//! One permission decision for every caller: main conversation, foreground
//! subagents, bg_run, and background subagents.
//!
//!   Allow  read-only tools, todo, subagent (its own calls are checked),
//!          write_file/edit_file inside the project directory, trusted MCP
//!          servers, saved rules, --yolo
//!   Ask    shell, research, write/edit outside the project, other MCP tools
//!   Deny   whatever would Ask, when nobody can answer (background subagents)

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::tools::permissions::PermissionManager;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// `key` is what a saved rule must match; `display` is shown in the prompt.
    Ask {
        key: String,
        display: String,
    },
    Deny(String),
}

/// Tools that never need approval.
pub const ALWAYS_ALLOWED: [&str; 14] = [
    "read_file",
    "list_files",
    "grep",
    "web_search",
    "web_fetch",
    "todo",
    "todo_complete",
    "wipe_todo",
    "tool_info",
    "bg_status",
    "bg_cancel",
    "subagent",
    "next_cycle",
    "memory",
];

pub struct Policy<'a> {
    pub yolo: bool,
    pub rules: &'a PermissionManager,
    pub project_dir: &'a Path,
    /// MCP servers configured with `trust: true`.
    pub trusted_mcp: &'a HashSet<String>,
    /// Tool name prefix -> MCP server (`mcp_<server>_`), for trust lookups.
    pub mcp_server_of: &'a dyn Fn(&str) -> Option<String>,
}

/// The string saved rules are matched against: the command for shell,
/// "<tool> <arguments>" otherwise.
pub fn rule_key(tool: &str, arguments: &str) -> String {
    if tool == "shell" {
        crate::tools::shell::extract_command(arguments).unwrap_or_else(|| arguments.into())
    } else {
        format!("{tool} {}", compact_json(arguments))
    }
}

/// What the prompt shows: the command, path or question instead of raw JSON.
pub fn display(tool: &str, arguments: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    match tool {
        "shell" => field("command"),
        "write_file" | "edit_file" | "read_file" => field("path"),
        "research" => field("question"),
        _ => None,
    }
    .unwrap_or_else(|| compact_json(arguments))
}

fn compact_json(arguments: &str) -> String {
    serde_json::from_str::<serde_json::Value>(arguments)
        .map(|v| v.to_string())
        .unwrap_or_else(|_| arguments.to_string())
}

impl Policy<'_> {
    pub fn decide(&self, tool: &str, arguments: &str) -> Decision {
        if self.yolo || ALWAYS_ALLOWED.contains(&tool) {
            return Decision::Allow;
        }
        let key = rule_key(tool, arguments);
        let ruled = if tool == "shell" {
            self.rules.is_allowed(&key)
        } else {
            self.rules.is_tool_allowed(&key)
        };
        if ruled {
            return Decision::Allow;
        }
        match tool {
            "write_file" | "edit_file" => {
                let path = serde_json::from_str::<serde_json::Value>(arguments)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(String::from));
                match path {
                    Some(p) if inside(self.project_dir, Path::new(&p)) => {
                        if protected(self.project_dir, Path::new(&p)) {
                            Decision::Ask {
                                key,
                                display: format!(
                                    "{} (can change what runs without asking)",
                                    display(tool, arguments)
                                ),
                            }
                        } else {
                            Decision::Allow
                        }
                    }
                    _ => Decision::Ask {
                        key,
                        display: format!("{} (outside the project)", display(tool, arguments)),
                    },
                }
            }
            t if t.starts_with("mcp_")
                && (self.mcp_server_of)(t).is_some_and(|s| self.trusted_mcp.contains(&s)) =>
            {
                Decision::Allow
            }
            _ => Decision::Ask {
                key,
                display: display(tool, arguments),
            },
        }
    }

    /// For background subagents: nobody can answer a prompt.
    pub fn decide_unattended(&self, tool: &str, arguments: &str) -> Decision {
        match self.decide(tool, arguments) {
            Decision::Ask { display, .. } => Decision::Deny(format!(
                "{tool} ({display}) needs the user's approval, which is not possible in a \
                 background subagent. Do it in the foreground, or ask the user to add a \
                 permission rule."
            )),
            d => d,
        }
    }
}

/// The real location of `path` (relative paths are relative to `project`),
/// resolving symlinks and `..` the way the OS does; the last parts need not
/// exist. None: goes through a dangling symlink.
fn resolve(project: &Path, path: &Path) -> Option<PathBuf> {
    let mut cur = PathBuf::new();
    for c in project.join(path).components() {
        match c {
            Component::ParentDir => {
                cur.pop();
            }
            Component::CurDir => {}
            other => {
                cur.push(other.as_os_str());
                if cur.is_symlink() {
                    cur = cur.canonicalize().ok()?;
                }
            }
        }
    }
    Some(cur)
}

/// Whether `path` stays inside `project`.
pub fn inside(project: &Path, path: &Path) -> bool {
    match (resolve(project, Path::new("")), resolve(project, path)) {
        (Some(root), Some(p)) => p.starts_with(root),
        _ => false,
    }
}

/// Files inside the project that decide what runs unasked: git hooks and
/// config, and chatus's own settings (when started from $HOME, say).
fn protected(project: &Path, path: &Path) -> bool {
    let Some(p) = resolve(project, path) else {
        return true;
    };
    let in_config = dirs::config_dir()
        .and_then(|d| resolve(project, &d.join("chatus")))
        .is_some_and(|d| p.starts_with(d));
    let named = |n: &str| p.components().any(|c| c.as_os_str() == n);
    in_config || named(".git") || named(".chatus")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr(rules: &[&str]) -> PermissionManager {
        let dir = tempfile::tempdir().unwrap();
        let mut m = PermissionManager::load(None, dir.path());
        for r in rules {
            m.add_pattern(r).unwrap();
        }
        m
    }

    fn with_policy<R>(rules: &[&str], yolo: bool, f: impl FnOnce(&Policy, &Path) -> R) -> R {
        let proj = tempfile::tempdir().unwrap();
        let m = mgr(rules);
        let trusted: HashSet<String> = ["web".to_string()].into_iter().collect();
        let server_of = |t: &str| {
            t.strip_prefix("mcp_")
                .and_then(|r| r.split('_').next())
                .map(String::from)
        };
        let p = Policy {
            yolo,
            rules: &m,
            project_dir: proj.path(),
            trusted_mcp: &trusted,
            mcp_server_of: &server_of,
        };
        f(&p, proj.path())
    }

    #[test]
    fn read_only_tools_are_allowed() {
        with_policy(&[], false, |p, _| {
            for t in [
                "read_file",
                "grep",
                "web_fetch",
                "todo",
                "subagent",
                "bg_status",
            ] {
                assert_eq!(p.decide(t, "{}"), Decision::Allow, "{t}");
            }
        });
    }

    #[test]
    fn shell_asks_unless_rule_or_yolo() {
        with_policy(&["cargo *"], false, |p, _| {
            assert_eq!(
                p.decide("shell", r#"{"command":"cargo test"}"#),
                Decision::Allow
            );
            assert_eq!(
                p.decide("shell", r#"{"command":"rm -rf x"}"#),
                Decision::Ask {
                    key: "rm -rf x".into(),
                    display: "rm -rf x".into()
                }
            );
        });
        with_policy(&[], true, |p, _| {
            assert_eq!(
                p.decide("shell", r#"{"command":"rm -rf x"}"#),
                Decision::Allow
            );
        });
    }

    #[test]
    fn writes_inside_project_only() {
        with_policy(&[], false, |p, proj| {
            assert_eq!(
                p.decide("write_file", r#"{"path":"src/new.rs","content":""}"#),
                Decision::Allow
            );
            let abs = proj.join("deep/x.rs").display().to_string();
            assert_eq!(
                p.decide("edit_file", &format!(r#"{{"path":"{abs}"}}"#)),
                Decision::Allow
            );
            assert!(matches!(
                p.decide("write_file", r#"{"path":"/etc/passwd"}"#),
                Decision::Ask { .. }
            ));
            assert!(matches!(
                p.decide("write_file", r#"{"path":"../escape.txt"}"#),
                Decision::Ask { .. }
            ));
            assert!(matches!(
                p.decide("write_file", r#"{"path":"a/../../escape"}"#),
                Decision::Ask { .. }
            ));
            assert!(matches!(p.decide("write_file", "{}"), Decision::Ask { .. }));
        });
    }

    #[test]
    fn symlink_out_of_project_is_outside() {
        with_policy(&[], false, |p, proj| {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), proj.join("link")).unwrap();
            assert!(matches!(
                p.decide("write_file", r#"{"path":"link/x"}"#),
                Decision::Ask { .. }
            ));
        });
    }

    #[test]
    fn symlink_tricks_are_outside() {
        with_policy(&[], false, |p, proj| {
            let outside = tempfile::tempdir().unwrap();
            let deep = outside.path().join("deep");
            std::fs::create_dir(&deep).unwrap();
            std::os::unix::fs::symlink(&deep, proj.join("link")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("new"), proj.join("dangling")).unwrap();
            for path in ["link/../x", "dangling", "dangling/x"] {
                let d = p.decide("write_file", &format!(r#"{{"path":"{path}"}}"#));
                assert!(matches!(d, Decision::Ask { .. }), "{path}: {d:?}");
            }
        });
    }

    #[test]
    fn files_that_grant_permissions_ask() {
        with_policy(&[], false, |p, _| {
            for path in [".git/hooks/pre-commit", ".chatus/permissions.json"] {
                let d = p.decide("write_file", &format!(r#"{{"path":"{path}"}}"#));
                assert!(matches!(d, Decision::Ask { .. }), "{path}: {d:?}");
            }
            assert_eq!(
                p.decide("write_file", r#"{"path":".gitignore"}"#),
                Decision::Allow
            );
        });
    }

    #[test]
    fn saved_rules_match_non_shell_tools() {
        // The old code saved only the arguments, so these never matched.
        let args = r#"{"question": "q"}"#;
        let key = rule_key("research", args);
        assert_eq!(key, r#"research {"question":"q"}"#);
        with_policy(&[&key], false, |p, _| {
            assert_eq!(p.decide("research", args), Decision::Allow);
        });
    }

    #[test]
    fn mcp_trust_and_unattended_denial() {
        with_policy(&[], false, |p, _| {
            assert_eq!(p.decide("mcp_web_search", "{}"), Decision::Allow);
            assert!(matches!(
                p.decide("mcp_other_x", "{}"),
                Decision::Ask { .. }
            ));
            match p.decide_unattended("shell", r#"{"command":"ls"}"#) {
                Decision::Deny(m) => assert!(m.contains("background subagent") && m.contains("ls")),
                d => panic!("{d:?}"),
            }
            assert_eq!(p.decide_unattended("read_file", "{}"), Decision::Allow);
        });
    }

    #[test]
    fn displays() {
        assert_eq!(display("shell", r#"{"command":"ls -la"}"#), "ls -la");
        assert_eq!(
            display("edit_file", r#"{"path":"a.rs","old_string":"x"}"#),
            "a.rs"
        );
        assert_eq!(
            display("bg_status", r#"{ "label" : "x" }"#),
            r#"{"label":"x"}"#
        );
    }
}
