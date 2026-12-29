//! Handover for background tasks: what the model gets back when one ends,
//! and a record of it on disk.
//!
//! When the model starts a task it may leave itself a note (`handover`): why
//! it started it and what to do with the result. A task can take long enough
//! for the chat to be compacted in between, so the note comes back with the
//! result. Each task also has a record, `<project>/.chatus/handover/
//! <date>_<time>_<label>.md`: tool, arguments, note, times, status and the
//! whole result. It is written when the task starts (status running) and
//! again when it ends, so it survives compaction and restarts; a record left
//! at "running" is a task that chatus quit before it finished.
//!
//! Claude Code and Codex (agents-mcp) are asked to end with a `## Handover`
//! section; when the result has to be shortened, that section is given
//! separately so it is never what gets cut.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local};

/// Where the records go, under the project folder.
pub const DIR: &str = ".chatus/handover";

/// Metadata kept with a background task.
#[derive(Debug, Clone, Default)]
pub struct TaskMeta {
    /// The model's note to itself, from bg_run's `handover`.
    pub handover: Option<String>,
    /// The record file, once written.
    pub record: Option<PathBuf>,
    pub started: Option<DateTime<Local>>,
    /// When the record was last written while the task ran.
    pub recorded: Option<std::time::Instant>,
    /// bg_run's `tags`, for finding it again with bg_status.
    pub tags: Vec<String>,
    /// Its output as it came, next to the record.
    pub log: Option<PathBuf>,
    /// The continuous-operation cycle that started it.
    pub cycle: Option<u64>,
}

/// Progress lines a record keeps (the newest).
pub const RECORD_PROGRESS: usize = 40;

/// The record file for a task started at `started` in `project`.
pub fn record_path(project: &Path, label: &str, started: DateTime<Local>) -> PathBuf {
    let safe: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    project
        .join(DIR)
        .join(format!("{}_{safe}.md", started.format("%Y-%m-%d_%H%M%S")))
}

/// What a record says about one task.
pub struct Record<'a> {
    pub label: &'a str,
    pub tool: &'a str,
    pub arguments: &'a str,
    pub meta: &'a TaskMeta,
    /// running, completed, failed, cancelled
    pub status: &'a str,
    pub elapsed: Option<Duration>,
    pub result: Option<&'a str>,
    /// What the task reported as it went (agents' steps, shell output).
    pub progress: &'a [String],
}

impl Record<'_> {
    pub fn render(&self) -> String {
        let mut out = format!("# Background task {}\n\n", self.label);
        let _ = writeln!(out, "- tool: {}", self.tool);
        let _ = writeln!(out, "- status: {}", self.status);
        if !self.meta.tags.is_empty() {
            let _ = writeln!(out, "- tags: {}", self.meta.tags.join(", "));
        }
        if let Some(c) = self.meta.cycle {
            let _ = writeln!(out, "- cycle: {c}");
        }
        if let Some(s) = self.meta.started {
            let _ = writeln!(out, "- started: {}", s.format("%Y-%m-%d %H:%M:%S"));
        }
        if let (Some(s), Some(e)) = (self.meta.started, self.elapsed) {
            let end = s + chrono::Duration::from_std(e).unwrap_or_default();
            let _ = writeln!(
                out,
                "- finished: {} (after {})",
                end.format("%Y-%m-%d %H:%M:%S"),
                took(e)
            );
        }
        if let Some(h) = &self.meta.handover {
            let _ = write!(
                out,
                "\n## Note from the model when it started the task\n\n{}\n",
                h.trim()
            );
        }
        if let Some(l) = &self.meta.log {
            let _ = writeln!(out, "- output: {}", l.display());
        }
        let args = serde_json::from_str::<serde_json::Value>(self.arguments)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or_else(|| self.arguments.to_string());
        let _ = write!(out, "\n## Arguments\n\n```json\n{args}\n```\n");
        if !self.progress.is_empty() {
            let from = self.progress.len().saturating_sub(RECORD_PROGRESS);
            let _ = write!(
                out,
                "\n## Progress ({}last {} reports)\n\n```\n",
                if self.status == "running" {
                    "so far, "
                } else {
                    ""
                },
                self.progress.len() - from
            );
            for line in &self.progress[from..] {
                let _ = writeln!(out, "{}", line.trim_end());
            }
            out.push_str("```\n");
        }
        if let Some(r) = self.result {
            let _ = write!(out, "\n## Result\n\n{}\n", r.trim_end());
        }
        out
    }

    /// Write it to `path`, creating the folder. Failures are returned for
    /// the caller to mention; a missing record must not stop the task.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, self.render())
    }
}

/// "45s", "5m 12s", "2h 03m".
pub fn took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

/// The `## Handover` section an agent ended its reply with, without the
/// heading: up to the next heading of the same or a higher level, or the
/// agents-mcp metadata line (`[claude_task] {...}`).
pub fn agent_handover(result: &str) -> Option<&str> {
    agent_section(result, "## Handover")
}

/// The `## Questions` section: what the agent could not decide alone.
pub fn agent_questions(result: &str) -> Option<&str> {
    agent_section(result, "## Questions")
}

fn agent_section<'a>(result: &'a str, heading: &str) -> Option<&'a str> {
    let start = result
        .match_indices(heading)
        .filter(|(i, _)| *i == 0 || result[..*i].ends_with('\n'))
        .map(|(i, _)| i)
        .last()?;
    let body_start = result[start..].find('\n').map(|n| start + n + 1)?;
    let rest = &result[body_start..];
    let mut end = rest.len();
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        let t = line.trim_start();
        let heading = t.starts_with("# ") || t.starts_with("## ");
        let meta = t.starts_with("[claude_task] ") || t.starts_with("[codex_task] ");
        if heading || meta {
            end = at;
            break;
        }
        at += line.len();
    }
    let body = rest[..end].trim();
    (!body.is_empty()).then_some(body)
}

/// What the model is told when a task ends. `fitted` is the result as it
/// fits in the conversation; `shortened` says it lost something on the way.
pub struct Done<'a> {
    pub label: &'a str,
    pub tool: &'a str,
    pub status: &'a str,
    pub elapsed: Duration,
    pub meta: &'a TaskMeta,
    pub full: &'a str,
    pub fitted: &'a str,
    /// When the result reached the model: "Thu 2026-12-24 13:18:05 UTC".
    pub at: Option<String>,
}

impl Done<'_> {
    pub fn message(&self) -> String {
        let mut out = format!(
            "[Background task '{}' ({}) {} after {}{}]\n",
            self.label,
            self.tool,
            self.status,
            took(self.elapsed),
            self.at
                .as_ref()
                .map(|t| format!(" · {t}"))
                .unwrap_or_default()
        );
        if let Some(q) = agent_questions(self.full) {
            let how = if self.tool.contains("codex") {
                "codex_reply with its thread_id"
            } else {
                "claude_reply with its session_id"
            };
            let _ = writeln!(
                out,
                "The agent stopped with questions. Answer them with {how} (below), or ask \
                 the user if only they can:\n{q}"
            );
        }
        if let Some(h) = &self.meta.handover {
            let _ = writeln!(out, "Your note when you started it: {}", h.trim());
        }
        if self.fitted != self.full
            && let Some(h) = agent_handover(self.full)
        {
            let _ = writeln!(out, "The agent's handover:\n{h}");
        }
        if let Some(p) = &self.meta.record {
            let _ = writeln!(
                out,
                "Record (arguments, note, whole result): {}",
                p.display()
            );
        }
        if let Some(p) = &self.meta.log
            && p.exists()
        {
            let _ = writeln!(
                out,
                "Its output as it came: {} (bg_status with label and grep, tail or offset)",
                p.display()
            );
        }
        let _ = write!(out, "Result:\n{}", self.fitted);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = "Done.\n\n## Changes\nedited a.rs\n\n## Handover\n- changed: src/a.rs\n- left: tests\n\n[claude_task] {\"session_id\": \"s1\"}";

    #[test]
    fn finds_the_agents_handover() {
        assert_eq!(
            agent_handover(REPLY),
            Some("- changed: src/a.rs\n- left: tests")
        );
        assert_eq!(
            agent_handover("## Handover\nall done\n## Next\nx"),
            Some("all done")
        );
        assert_eq!(agent_handover("no section here"), None);
        assert_eq!(agent_handover("see ## Handover inline"), None);
        assert_eq!(agent_handover("## Handover\n\n"), None);
    }

    #[test]
    fn the_message_carries_the_note_record_and_handover_when_cut() {
        let meta = TaskMeta {
            handover: Some("review the diff, then commit".into()),
            record: Some("/p/.chatus/handover/x.md".into()),
            started: None,
            recorded: None,
            ..Default::default()
        };
        let done = Done {
            label: "claude-1",
            tool: "mcp_agents_claude_task",
            status: "completed",
            elapsed: Duration::from_secs(312),
            meta: &meta,
            full: REPLY,
            fitted: REPLY,
            at: None,
        };
        let m = done.message();
        assert!(m.starts_with(
            "[Background task 'claude-1' (mcp_agents_claude_task) completed after 5m 12s]\n"
        ));
        assert!(m.contains("Your note when you started it: review the diff, then commit"));
        let at = Done {
            at: Some("Thu 2026-12-24 13:18:05 UTC".into()),
            ..done
        };
        assert!(at.message().starts_with(
            "[Background task 'claude-1' (mcp_agents_claude_task) completed after 5m 12s · Thu 2026-12-24 13:18:05 UTC]\n"
        ));
        assert!(m.contains("Record (arguments, note, whole result): /p/.chatus/handover/x.md"));
        assert!(
            !m.contains("The agent's handover"),
            "the whole result is there"
        );
        let cut = Done {
            fitted: "Done. [... cut ...]",
            at: None,
            ..done
        };
        assert!(
            cut.message()
                .contains("The agent's handover:\n- changed: src/a.rs")
        );
    }

    #[test]
    fn questions_come_first_with_how_to_answer() {
        let meta = TaskMeta::default();
        let full = "I need a decision.\n\n## Questions\n1. Widen the stop to 150bp?\n\n## Handover\n- nothing changed\n\n[claude_task] {\"session_id\": \"s9\"}";
        let m = Done {
            label: "claude-8",
            tool: "mcp_agents_claude_task",
            status: "completed",
            elapsed: Duration::from_secs(40),
            meta: &meta,
            full,
            fitted: full,
            at: None,
        }
        .message();
        let q = m.find("The agent stopped with questions").unwrap();
        assert!(q < m.find("Result:").unwrap());
        assert!(m.contains("claude_reply with its session_id"), "{m}");
        assert!(m.contains("1. Widen the stop to 150bp?"), "{m}");
        assert_eq!(agent_questions("no questions"), None);
    }

    #[test]
    fn records_are_written_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let started = Local::now();
        let path = record_path(dir.path(), "claude/1", started);
        assert!(path.starts_with(dir.path().join(DIR)));
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("_claude_1.md")
        );
        let meta = TaskMeta {
            handover: Some("why".into()),
            record: Some(path.clone()),
            started: Some(started),
            recorded: None,
            ..Default::default()
        };
        let steps: Vec<String> = (0..50).map(|i| format!("Bash: step {i}")).collect();
        let mut rec = Record {
            label: "claude/1",
            tool: "mcp_agents_claude_task",
            arguments: r#"{"prompt":"fix it"}"#,
            meta: &meta,
            status: "running",
            elapsed: None,
            result: None,
            progress: &steps,
        };
        rec.write(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("- status: running") && text.contains("\"prompt\": \"fix it\""));
        // the newest reports, so far
        assert!(
            text.contains("## Progress (so far, last 40 reports)"),
            "{text}"
        );
        assert!(text.contains("Bash: step 49") && !text.contains("Bash: step 9\n"));
        assert!(text.contains("## Note from the model when it started the task\n\nwhy"));
        rec.status = "completed";
        rec.elapsed = Some(Duration::from_secs(75));
        rec.result = Some(REPLY);
        rec.write(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("- status: completed") && text.contains("(after 1m 15s)"));
        assert!(text.contains("## Result\n\nDone."));
    }
}
