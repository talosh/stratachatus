//! Skills in the app: the list the model sees, announcing skills that change
//! mid-session, and /skills. Loading and parsing live in `crate::skills`.
//!
//! The list is a system message at the start of the conversation, so it is
//! part of the cached prompt start. It is made once per conversation (at
//! startup and /clear). A skill added or changed later is announced in the
//! next tool result or user message instead, which leaves the cached start
//! alone; the list itself catches up at the next /clear or session.

use std::path::PathBuf;

use crate::api::types::Message;
use crate::app::{App, ChatEntry};
use crate::skills::{self, SECTION_HEADER};

/// Where skills for all projects go: ~/.config/chatus/skills.
pub fn skills_user_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("chatus/skills")
}

fn is_section(m: &Message) -> bool {
    m.role == "system"
        && m.content
            .as_deref()
            .is_some_and(|c| c.starts_with(SECTION_HEADER))
}

impl App {
    /// Make the skills message match the loaded skills (or remove it when
    /// `[skills] list_in_prompt = false`).
    pub fn refresh_skills_section(&mut self) {
        self.skills_notice = None;
        let head = crate::compact::head_len(&self.conversation);
        let at = self.conversation[..head].iter().position(is_section);
        if !self.config.skills.list_in_prompt {
            if let Some(i) = at {
                self.conversation.remove(i);
            }
            return;
        }
        let text = skills::prompt_section(&self.skills, &self.project_dir, &skills_user_dir());
        match at {
            Some(i) => {
                self.conversation.set_content(i, text);
            }
            None => self.conversation.insert(
                head,
                Message {
                    role: "system".into(),
                    content: Some(text),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                },
            ),
        }
    }

    /// Reload skills if a file changed. Before the first message the list
    /// is simply rebuilt (and re-warmed when `warm`); later, a note for the
    /// model is kept in `skills_notice`.
    pub fn skills_poll_with(&mut self, warm: bool) {
        let c = self.skills.reload_if_changed();
        if c.is_empty() {
            return;
        }
        let names = |v: &[skills::Skill]| {
            v.iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut said = Vec::new();
        if !c.added.is_empty() {
            said.push(format!("added {}", names(&c.added)));
        }
        if !c.changed.is_empty() {
            said.push(format!("changed {}", names(&c.changed)));
        }
        if !c.removed.is_empty() {
            said.push(format!("removed {}", c.removed.join(", ")));
        }
        self.messages
            .push(ChatEntry::System(format!("Skills: {}.", said.join("; "))));
        if !self.config.skills.list_in_prompt {
            return;
        }
        if crate::compact::head_len(&self.conversation) == self.conversation.len() {
            self.refresh_skills_section();
            if warm {
                self.warm_prefix();
            }
            return;
        }
        if let Some(note) = skills::change_note(&c, &self.project_dir) {
            self.skills_notice = Some(match self.skills_notice.take() {
                // Two changes before the model heard of the first: keep both.
                Some(old) => format!("{old}\n{}", note.trim_start_matches("[Skills updated]\n")),
                None => note,
            });
        }
    }

    /// From the idle timer.
    pub fn skills_poll(&mut self) {
        // Inside a request the warm-up would only compete with it.
        let warm = self.idle();
        self.skills_poll_with(warm);
    }

    pub fn skills_report(&self) -> String {
        let mut list: Vec<&skills::Skill> = self.skills.skills.values().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let mut out = String::from("Skills:\n");
        if list.is_empty() {
            out.push_str("  none\n");
        }
        for s in list {
            let mut flags = Vec::new();
            if !s.model_invocable {
                flags.push("model: off");
            }
            if !s.user_invocable {
                flags.push("no /command");
            }
            out.push_str(&format!(
                "  /{} — {}{}\n      {}\n",
                s.name,
                if s.description.is_empty() {
                    "(no description)"
                } else {
                    &s.description
                },
                if flags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", flags.join(", "))
                },
                skills::shown_path(&s.path, &self.project_dir)
            ));
        }
        out.push_str(&format!(
            "\nThe model {}.\nFolders (later ones win; edits are picked up automatically):\n",
            if self.config.skills.list_in_prompt {
                "sees the list and reads a SKILL.md when a task matches"
            } else {
                "does not see the list ([skills] list_in_prompt = false)"
            }
        ));
        for d in &self.skills.dirs {
            out.push_str(&format!(
                "  {}{}\n",
                skills::shown_path(d, &self.project_dir),
                if d.is_dir() { "" } else { "  (none)" }
            ));
        }
        out.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;
    use crate::skills::SkillSet;

    fn app_with_dir() -> (App, tempfile::TempDir) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let d = tempfile::tempdir().unwrap();
        app.skills = SkillSet::load(vec![d.path().to_path_buf()]);
        app.refresh_skills_section();
        (app, d)
    }

    fn write(d: &tempfile::TempDir, rel: &str, text: &str) {
        let p = d.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn section(app: &App) -> String {
        app.conversation
            .iter()
            .find(|m| is_section(m))
            .and_then(|m| m.content.clone())
            .unwrap_or_default()
    }

    #[test]
    fn section_is_part_of_the_head_and_rebuilt_before_the_first_message() {
        let (mut app, d) = app_with_dir();
        let head = crate::compact::head_len(&app.conversation);
        assert!(is_section(&app.conversation[head - 1]));
        assert!(section(&app).contains("No skills yet."));
        write(
            &d,
            "deploy/SKILL.md",
            "---\ndescription: Ship it\n---\nsteps",
        );
        app.skills_poll_with(false);
        assert!(
            section(&app).contains("- deploy: Ship it"),
            "{}",
            section(&app)
        );
        assert!(app.skills_notice.is_none(), "nothing to announce yet");
        assert_eq!(crate::compact::head_len(&app.conversation), head);
    }

    #[test]
    fn mid_conversation_changes_are_announced_not_rewritten() {
        let (mut app, d) = app_with_dir();
        app.conversation.push(Message {
            role: "user".into(),
            content: Some("hi".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        let before = section(&app);
        write(&d, "a/SKILL.md", "---\ndescription: A\n---\na");
        app.skills_poll_with(false);
        write(&d, "b/SKILL.md", "---\ndescription: B\n---\nb");
        app.skills_poll_with(false);
        assert_eq!(section(&app), before, "cached start unchanged");
        let note = app.skills_notice.clone().unwrap();
        assert!(note.starts_with("[Skills updated]\nNew:\n- a: A"), "{note}");
        assert!(note.contains("- b: B"), "{note}");
        // /clear brings the list up to date.
        app.conversation
            .truncate(crate::compact::head_len(&app.conversation));
        app.refresh_skills_section();
        assert!(section(&app).contains("- a: A") && section(&app).contains("- b: B"));
        assert!(app.skills_notice.is_none());
    }

    #[test]
    fn list_can_be_switched_off() {
        let (mut app, _d) = app_with_dir();
        app.config.skills.list_in_prompt = false;
        app.refresh_skills_section();
        assert!(section(&app).is_empty());
        assert!(app.skills_report().contains("list_in_prompt = false"));
    }
}
