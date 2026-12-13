//! Scheduled messages (SCHEDULE.md) in the app: when they are sent, and
//! the /schedule command. Parsing and timing live in `crate::schedule`.

use chrono::Local;

use crate::api::types::Message;
use crate::app::{App, ChatEntry};
use crate::schedule::{Entry, Mode, Scheduler};

impl App {
    /// The model is not working and nothing is waiting on the user.
    fn schedule_idle(&self) -> bool {
        self.idle() && self.queued_input.is_empty()
    }

    fn scheduled_text(e: &Entry) -> String {
        format!(
            "[Scheduled message \"{}\" ({})]\n{}",
            e.name, e.when_text, e.body
        )
    }

    fn scheduled_shown(e: &Entry) -> ChatEntry {
        ChatEntry::User(format!("◷ {}\n{}", e.name, e.body))
    }

    /// Re-read edited files. Messages already waiting follow the edit: new
    /// text and mode, or not sent if removed or disabled.
    fn schedule_refresh(&mut self) {
        let Some(s) = self.scheduler.as_mut() else {
            return;
        };
        if !s.reload_if_changed(Local::now()) {
            return;
        }
        let waiting = std::mem::take(&mut self.schedule_inject)
            .into_iter()
            .chain(std::mem::take(&mut self.schedule_queue));
        for old in waiting {
            let now = s.entries.iter().find(|e| e.key() == old.key());
            match now.filter(|e| e.enabled).cloned() {
                Some(e) if e.mode == Mode::Interrupt => self.schedule_inject.push(e),
                Some(e) => self.schedule_queue.push(e),
                None => {}
            }
        }
        let n = s.entries.len();
        let mut note = format!(
            "Schedule reloaded: {n} entr{}.",
            if n == 1 { "y" } else { "ies" }
        );
        for e in &s.errors {
            note.push_str(&format!("\n! {e}"));
        }
        self.messages.push(ChatEntry::System(note));
    }

    /// Called every few seconds and after each reply: reload changed files,
    /// collect due entries, send what can be sent now.
    pub fn schedule_tick(&mut self) {
        self.schedule_refresh();
        let now = Local::now();
        let Some(s) = self.scheduler.as_mut() else {
            return;
        };
        for e in s.take_due(now) {
            let queued = |list: &[Entry]| list.iter().any(|q| q.key() == e.key());
            match e.mode {
                Mode::Interrupt if !queued(&self.schedule_inject) => self.schedule_inject.push(e),
                Mode::Queue if !queued(&self.schedule_queue) => self.schedule_queue.push(e),
                _ => {} // still waiting from last time: no duplicates
            }
        }
        if !self.schedule_idle() {
            return; // interrupts go in at the next request (request_next)
        }
        if !self.schedule_inject.is_empty() {
            let mut entries = std::mem::take(&mut self.schedule_inject);
            let first = entries.remove(0);
            self.schedule_inject = entries; // the rest join the same request
            self.send_user_text(Self::scheduled_text(&first), Self::scheduled_shown(&first));
            return;
        }
        if self.input_buffer.trim().is_empty() && !self.schedule_queue.is_empty() {
            let e = self.schedule_queue.remove(0);
            self.send_user_text(Self::scheduled_text(&e), Self::scheduled_shown(&e));
        }
    }

    /// Before a request goes out: add due `interrupt` messages as user
    /// turns. Called only when all tool results are in, so the conversation
    /// stays valid (tool calls are always followed by their results).
    pub fn inject_scheduled(&mut self) {
        self.schedule_refresh();
        for e in std::mem::take(&mut self.schedule_inject) {
            self.messages.push(Self::scheduled_shown(&e));
            self.conversation.push(Message {
                role: "user".into(),
                content: Some(self.stamp(Self::scheduled_text(&e))),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
    }

    pub fn handle_schedule_command(&mut self, arg: Option<&str>) -> String {
        let arg = arg.map(str::trim).unwrap_or("");
        let (sub, rest) = arg.split_once(' ').unwrap_or((arg, ""));
        let rest = rest.trim();
        self.schedule_refresh();
        let Some(s) = self.scheduler.as_mut() else {
            return "Scheduling is not set up.".into();
        };
        match sub {
            "" | "list" | "reload" => {} // refreshed above
            "pause" => {
                s.paused = true;
                return "Schedule paused (nothing is sent until /schedule resume).".into();
            }
            "resume" => {
                s.paused = false;
                return "Schedule resumed.".into();
            }
            "run" => {
                let Some(e) = s.find(rest).cloned() else {
                    return format!("/schedule run: no entry named '{rest}'");
                };
                s.mark_run(&e, Local::now());
                match e.mode {
                    Mode::Interrupt => self.schedule_inject.push(e),
                    Mode::Queue => self.schedule_queue.push(e),
                }
                self.schedule_tick();
                return format!("Scheduled message '{rest}' sent or queued.");
            }
            other => {
                return format!(
                    "/schedule: unknown subcommand '{other}' (list, run NAME, pause, resume, reload)"
                );
            }
        }
        let s = self.scheduler.as_ref().expect("checked above");
        self.schedule_report(s)
    }

    fn schedule_report(&self, s: &Scheduler) -> String {
        let now = Local::now();
        let fmt_rel = |t: chrono::DateTime<Local>| {
            let secs = (t - now).num_seconds();
            let rel = match secs {
                s if s <= 0 => "due".to_string(),
                s if s < 3600 => format!("in {}m", (s + 59) / 60),
                s if s < 86_400 => format!("in {}h{:02}m", s / 3600, s % 3600 / 60),
                s => format!("in {}d", s / 86_400),
            };
            format!("{} ({rel})", t.format("%a %d %b %H:%M"))
        };
        let mut out = format!(
            "Scheduled messages{}:\n",
            if s.paused { " (PAUSED)" } else { "" }
        );
        if s.entries.is_empty() {
            out.push_str("  none\n");
        }
        for e in &s.entries {
            let next = match (e.enabled, s.next_run(e)) {
                (false, _) => "disabled".to_string(),
                (true, Some(t)) => fmt_rel(t),
                (true, None) => "no further runs".to_string(),
            };
            let last = s
                .last_run(e)
                .map(|t| t.format("%d %b %H:%M").to_string())
                .unwrap_or_else(|| "never".into());
            let mode = match e.mode {
                Mode::Queue => "queue",
                Mode::Interrupt => "interrupt",
            };
            out.push_str(&format!(
                "  {} — {} · {mode} · next {next} · last {last}\n",
                e.name, e.when_text
            ));
        }
        if !self.schedule_queue.is_empty() || !self.schedule_inject.is_empty() {
            out.push_str(&format!(
                "  waiting to be sent: {}\n",
                self.schedule_queue
                    .iter()
                    .chain(self.schedule_inject.iter())
                    .map(|e| e.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for err in &s.errors {
            out.push_str(&format!("  ! {err}\n"));
        }
        out.push_str(&format!(
            "\nFiles (edits are picked up automatically): {}\n\
             /schedule run NAME · pause · resume · reload",
            s.files_display()
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    fn app_with_file(text: &str) -> (App, tempfile::TempDir) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("SCHEDULE.md");
        std::fs::write(&f, text).unwrap();
        app.scheduler = Some(Scheduler::load(vec![f], None, Local::now()));
        (app, dir)
    }

    fn entry(app: &App, name: &str) -> Entry {
        app.scheduler.as_ref().unwrap().find(name).unwrap().clone()
    }

    fn user_turns(app: &App) -> Vec<String> {
        app.conversation
            .iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content.clone())
            .collect()
    }

    const FILE: &str = "## Q\n- when: every 1d\n\nqueued text\n\n## I\n- when: every 1d\n- mode: interrupt\n\nurgent text\n";

    #[tokio::test]
    async fn queue_waits_for_idle_and_empty_input() {
        let (mut app, _d) = app_with_file(FILE);
        let q = entry(&app, "Q");
        app.schedule_queue.push(q);
        app.input_buffer = "half-typed".into();
        app.schedule_tick();
        assert!(user_turns(&app).is_empty(), "user is typing");
        app.input_buffer.clear();
        app.waiting_for_response = true;
        app.schedule_tick();
        assert!(user_turns(&app).is_empty(), "model busy");
        app.waiting_for_response = false;
        app.schedule_tick();
        let turns = user_turns(&app);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].starts_with("[Scheduled message \"Q\" (every 1d)]\nqueued text"));
        assert_eq!(app.input_buffer, "", "input line untouched");
    }

    #[tokio::test]
    async fn interrupt_goes_into_the_next_request_while_busy() {
        let (mut app, _d) = app_with_file(FILE);
        app.waiting_for_response = true;
        app.schedule_inject.push(entry(&app, "I"));
        app.schedule_tick();
        assert!(user_turns(&app).is_empty());
        // The tool loop's next request picks it up.
        app.inject_scheduled();
        assert!(user_turns(&app)[0].contains("urgent text"));
        assert!(app.schedule_inject.is_empty());
    }

    #[tokio::test]
    async fn run_command_and_report() {
        let (mut app, _d) = app_with_file(FILE);
        let out = app.handle_schedule_command(None);
        assert!(out.contains("Q — every 1d · queue · next"), "{out}");
        assert!(out.contains("I — every 1d · interrupt"));
        let out = app.handle_schedule_command(Some("run q"));
        assert!(out.contains("sent or queued"));
        assert_eq!(user_turns(&app).len(), 1);
        assert!(
            app.handle_schedule_command(Some("run nope"))
                .contains("no entry")
        );
        assert!(
            app.handle_schedule_command(Some("pause"))
                .contains("paused")
        );
        assert!(app.handle_schedule_command(None).contains("(PAUSED)"));
    }

    #[tokio::test]
    async fn no_duplicates_while_waiting() {
        let (mut app, _d) = app_with_file(FILE);
        app.waiting_for_response = true;
        let q = entry(&app, "Q");
        app.schedule_queue.push(q.clone());
        // A due run of the same entry while it still waits is dropped.
        app.scheduler.as_mut().unwrap().paused = false;
        let s = app.scheduler.as_mut().unwrap();
        s.mark_run(&q, Local::now() - chrono::Duration::days(2));
        app.schedule_tick();
        assert_eq!(app.schedule_queue.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_messages_follow_edits() {
        let (mut app, d) = app_with_file("## a\n- when: every 1h\n\nold text\n");
        let file = d.path().join("SCHEDULE.md");
        app.waiting_for_response = true;
        app.handle_schedule_command(Some("run a"));
        assert_eq!(app.schedule_queue[0].body, "old text");

        std::fs::write(&file, "## a\n- when: every 1h\n\nnew longer text\n").unwrap();
        app.schedule_tick();
        assert_eq!(app.schedule_queue[0].body, "new longer text");

        let interrupt = "## a\n- when: every 1h\n- mode: interrupt\n\nnow\n";
        std::fs::write(&file, interrupt).unwrap();
        app.inject_scheduled();
        assert!(app.schedule_queue.is_empty() && app.schedule_inject.is_empty());
        assert!(user_turns(&app).last().unwrap().ends_with("now"));

        app.handle_schedule_command(Some("run a"));
        std::fs::write(&file, "## b\n- when: every 2h\n\nother\n").unwrap();
        let report = app.handle_schedule_command(None);
        assert!(
            report.contains("b") && report.contains("every 2h"),
            "{report}"
        );
        assert!(app.schedule_inject.is_empty() && app.schedule_queue.is_empty());

        std::fs::remove_file(&file).unwrap();
        app.schedule_tick();
        assert!(app.scheduler.as_ref().unwrap().entries.is_empty());
    }
}
