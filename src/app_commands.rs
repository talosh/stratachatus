//! Slash commands: the list of them, the menu shown while one is typed,
//! /help, and those that answer a permission prompt.

use std::time::Duration;

use crate::app::{App, ChatEntry};

pub struct Command {
    pub name: &'static str,
    /// `<needed>` or `[optional]`.
    pub args: &'static str,
    pub help: &'static str,
}

const fn c(name: &'static str, args: &'static str, help: &'static str) -> Command {
    Command { name, args, help }
}

/// Answers to a permission prompt, the default first.
const ANSWERS: &[Command] = &[
    c("/always", "[pattern]", "allow, and do not ask again"),
    c("/allow", "", "allow this once"),
    c("/deny", "", "do not allow it"),
];

/// Everything else, most used first. The menu and /help show this order.
const COMMANDS: &[Command] = &[
    c("/help", "[command]", "all commands, or one"),
    c("/stop", "", "stop the model and its tools"),
    c(
        "/live",
        "[on|off]",
        "live voice: open or close the microphone",
    ),
    c(
        "/rules",
        "[remove N]",
        "what is always allowed in this folder",
    ),
    c("/model", "[name]", "list models or switch"),
    c("/server", "[name]", "list servers or switch"),
    c("/context", "[summary|log]", "what fills the context window"),
    c("/compact", "[focus]", "summarise older messages now"),
    c(
        "/history",
        "",
        "what is kept: screen, saved chat, transcript log",
    ),
    c(
        "/btw",
        "<question>",
        "side question; answered below, not kept",
    ),
    c("/clear", "", "start a new conversation"),
    c(
        "/think",
        "[level]",
        "how much to think: off, low, medium, high, max",
    ),
    c("/thinking", "", "show or hide the thinking"),
    c("/system", "[show|reload]", "the system prompt (SYSTEM.md)"),
    c(
        "/schedule",
        "[run NAME|pause|resume]",
        "scheduled messages (SCHEDULE.md)",
    ),
    c(
        "/events",
        "",
        "event sources ([[events]]): state and counts",
    ),
    c("/remember", "<text>", "save a memory"),
    c("/remember-this", "", "save the last reply as a memory"),
    c(
        "/memory",
        "[list|organize|export]",
        "list notes; file them under topics; write them as files",
    ),
    c("/forget", "<id>", "delete a memory"),
    c("/skills", "", "list skills"),
    c("/tools", "", "list tools"),
    c("/tasks", "", "show the full task list"),
    c("/usage", "", "token numbers"),
    c(
        "/prompt",
        "",
        "show or hide what is sent besides your messages",
    ),
    c(
        "/mouse",
        "",
        "mouse-wheel scrolling on or off (off: select text)",
    ),
    c("/init", "", "write an AGENTS.md for this folder"),
    c("/exit", "", "quit"),
    c("/quit", "", "quit (same as /exit)"),
];

/// Not run from a half-typed name, only filled in: the next Enter runs it.
const CONFIRM: &[&str] = &["/clear", "/exit", "/quit"];

/// One line of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub name: String,
    pub args: String,
    pub help: String,
}

impl From<&Command> for MenuItem {
    fn from(c: &Command) -> Self {
        Self {
            name: c.name.into(),
            args: c.args.into(),
            help: c.help.into(),
        }
    }
}

/// An empty Enter counts as an answer only this long after the prompt
/// appeared and after the last key typed.
const SETTLE: Duration = Duration::from_millis(1000);

impl App {
    /// The commands that can be run now, including skills.
    fn commands(&self) -> Vec<MenuItem> {
        let mut out: Vec<MenuItem> = Vec::new();
        if self.pending_permission.is_some() {
            out.extend(ANSWERS.iter().map(MenuItem::from));
        }
        out.extend(COMMANDS.iter().map(MenuItem::from));
        let mut skills: Vec<MenuItem> = self
            .skills
            .skills
            .values()
            .filter(|s| s.user_invocable)
            .map(|s| MenuItem {
                name: format!("/{}", s.name),
                args: String::new(),
                help: s.description.lines().next().unwrap_or("").to_string(),
            })
            .filter(|s| !out.iter().any(|o| o.name == s.name))
            .collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(skills);
        out
    }

    /// The menu for what is being typed; empty = not shown. Once a command
    /// is complete, only its own line.
    pub fn menu(&self) -> Vec<MenuItem> {
        let text = self.input_buffer.as_str();
        if self.menu_closed || !text.starts_with('/') || text.contains('\n') {
            return Vec::new();
        }
        let mut all = self.commands();
        if let Some((name, _)) = text.split_once(' ') {
            all.retain(|c| c.name == name);
            return all;
        }
        let typed = text.to_lowercase();
        let starts = |c: &MenuItem| c.name.starts_with(&typed);
        if all.iter().any(starts) {
            all.retain(starts);
        } else {
            all.retain(|c| c.name.contains(&typed[1..]));
        }
        all.sort_by_key(|c| c.name != typed); // an exact match first
        all
    }

    /// The highlighted line of `menu` (which must not be empty).
    pub fn menu_selected(&self, len: usize) -> usize {
        self.menu_sel.min(len.saturating_sub(1))
    }

    /// Up/Down while the menu is shown. False if it is not.
    pub fn menu_move(&mut self, up: bool) -> bool {
        let n = self.menu().len();
        if n == 0 {
            return false;
        }
        let at = self.menu_selected(n);
        self.menu_sel = if up { (at + n - 1) % n } else { (at + 1) % n };
        true
    }

    /// Put the highlighted command into the input line.
    fn menu_fill(&mut self) -> Option<MenuItem> {
        if self.input_buffer.contains(' ') {
            return None;
        }
        let menu = self.menu();
        let item = menu.get(self.menu_selected(menu.len()))?.clone();
        let space = if item.args.is_empty() { "" } else { " " };
        self.set_input(format!("{}{space}", item.name));
        self.menu_sel = 0;
        Some(item)
    }

    /// Tab.
    pub fn menu_complete(&mut self) {
        self.menu_fill();
    }

    /// Enter: run the highlighted command, send the message, or, on an empty
    /// line, give a permission prompt its default answer.
    pub fn press_enter(&mut self) {
        let typed = self.input_buffer.trim().to_lowercase();
        if typed.is_empty() {
            let typing = self.last_typed.is_some_and(|t| t.elapsed() < SETTLE);
            if self.pending_permission.is_some()
                && !typing
                && self.permission_since.elapsed() >= SETTLE
            {
                self.handle_permission_response(true, true);
            } else if self.pending_permission.is_none() && !typing {
                // Enter on an empty line sends queued messages now: Alt+Enter
                // does not reach us from every terminal (macOS Terminal sends
                // Option+Enter as plain Enter unless Option is Meta).
                self.promote_queued();
            }
            return;
        }
        if let Some(item) = self.menu_fill() {
            let half_typed = item.name != typed;
            if half_typed && (item.args.starts_with('<') || CONFIRM.contains(&item.name.as_str())) {
                return;
            }
        }
        // So that a second Enter by mistake answers no prompt.
        self.last_typed = Some(std::time::Instant::now());
        self.submit_message();
    }

    /// Commands handled here. False if `cmd` is none of them.
    pub fn run_app_command(&mut self, cmd: &str, arg: Option<&str>) -> bool {
        let arg = arg.filter(|a| !a.is_empty());
        let reply = match cmd {
            "/always" | "/allow" | "/deny" if self.pending_permission.is_none() => {
                Some("Nothing is waiting for permission.".to_string())
            }
            "/always" => {
                match arg {
                    Some(pattern) => self.allow_pattern(pattern),
                    None => self.handle_permission_response(true, true),
                }
                None
            }
            "/allow" | "/deny" => {
                self.handle_permission_response(cmd == "/allow", false);
                None
            }
            "/btw" => self.start_btw(arg),
            "/live" => Some(self.live_command(arg)),
            "/stop" if self.compaction.is_some() && !(self.busy() && self.idle_compaction()) => {
                self.cancel_compaction();
                None
            }
            "/stop" if self.busy() => {
                self.abort_streaming();
                None
            }
            "/stop" => Some("Nothing is running.".into()),
            "/rules" => Some(self.rules_command(arg)),
            "/tasks" => Some(self.task_report()),
            "/help" => Some(self.help(arg)),
            _ => return false,
        };
        if let Some(text) = reply {
            self.messages.push(ChatEntry::System(text));
        }
        true
    }

    fn task_report(&self) -> String {
        if self.todo_items.is_empty() {
            return "No tasks yet.".into();
        }
        let current = self.current_task();
        let done = self.todo_items.iter().filter(|task| task.done).count();
        let mut report = format!("Tasks ({done}/{} done)", self.todo_items.len());
        for (index, task) in self.todo_items.iter().enumerate() {
            let marker = match (task.done, current == Some(index)) {
                (true, _) => '✓',
                (false, true) => '▸',
                (false, false) => '·',
            };
            report.push_str(&format!("\n  {marker} {}. {}", index + 1, task.text));
        }
        report
    }

    /// Save a pattern, and allow the waiting command if the pattern covers it.
    fn allow_pattern(&mut self, pattern: &str) {
        let saved = self.permissions.add_pattern(pattern);
        self.report_rule_error(saved);
        if self.prompt_is_covered() {
            self.handle_permission_response(true, false);
        } else {
            self.messages.push(ChatEntry::System(format!(
                "Saved, but '{pattern}' does not cover the command that is waiting: \
                 /always, /allow or /deny it. (/rules lists what is allowed.)"
            )));
        }
    }

    fn rules_command(&mut self, arg: Option<&str>) -> String {
        let (sub, rest) = arg
            .unwrap_or("")
            .split_once(' ')
            .unwrap_or((arg.unwrap_or(""), ""));
        match (sub, rest.trim().parse::<usize>()) {
            ("", _) => {
                let rules = self.permissions.rules();
                if rules.is_empty() {
                    return "Nothing is always allowed in this folder yet.".into();
                }
                let mut out = String::from("Always allowed in this folder:");
                for (i, (rule, pattern)) in rules.iter().enumerate() {
                    let kind = if *pattern { " (pattern)" } else { "" };
                    out.push_str(&format!("\n  {}. {rule}{kind}", i + 1));
                }
                out.push_str("\n/rules remove N asks again from then on.");
                out
            }
            ("remove", Ok(n)) => match self.permissions.remove(n) {
                Ok(Some(rule)) => format!("Removed: {rule}"),
                Ok(None) => format!("There is no rule {n}. /rules lists them."),
                Err(e) => format!("Removed for this session, but not from the file: {e:#}"),
            },
            _ => "Usage: /rules, or /rules remove N".into(),
        }
    }

    fn help(&self, arg: Option<&str>) -> String {
        let line = |c: &MenuItem| format!("  {:<30} {}", format!("{} {}", c.name, c.args), c.help);
        let answers: Vec<MenuItem> = ANSWERS.iter().map(MenuItem::from).collect();
        let mut others = self.commands();
        others.retain(|c| !answers.contains(c));
        if let Some(name) = arg {
            let name = format!("/{}", name.trim_start_matches('/'));
            return match answers.iter().chain(&others).find(|c| c.name == name) {
                Some(c) => format!("{} {}\n  {}", c.name, c.args, c.help),
                None => format!("Unknown command: {name}. Type / for a list."),
            };
        }
        let lines = |v: &[MenuItem]| v.iter().map(line).collect::<Vec<_>>().join("\n");
        format!(
            "Type / to see and filter the commands: ↑↓ choose, Tab fills in, Enter runs.\n\n\
             When the model asks for permission (Enter alone = /always):\n{}\n\n\
             Commands:\n{}\n\n\
             Still keys: Ctrl+C or a quick Esc Esc Esc stop the model, or quit when idle; \
             Alt+Enter new line; ↑↓ earlier messages; wheel, PgUp/PgDn scroll. \
             'ultrathink' in a message: most thinking for that turn.",
            lines(&answers),
            lines(&others)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;
    use crate::line_edit::EditOp;

    fn app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap()
    }

    fn type_in(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.edit_input(EditOp::Insert(ch));
        }
    }

    fn names(app: &App) -> Vec<String> {
        app.menu().into_iter().map(|m| m.name).collect()
    }

    fn last(app: &App) -> &str {
        match app.messages.last() {
            Some(ChatEntry::System(s)) => s,
            _ => "",
        }
    }

    #[test]
    fn tasks_command_lists_work_and_statuses_in_order() {
        let mut app = app();
        app.set_input("/tasks".into());
        app.press_enter();
        assert_eq!(last(&app), "No tasks yet.");

        app.handle_todo_tool(r#"{"items":["Read config","Fix parser","Update docs"]}"#);
        app.handle_todo_complete(r#"{"index":0}"#).unwrap();
        app.set_input("/tasks".into());
        app.press_enter();
        assert_eq!(
            last(&app),
            "Tasks (1/3 done)\n  ✓ 1. Read config\n  ▸ 2. Fix parser\n  · 3. Update docs"
        );
    }

    #[test]
    fn menu_filters_as_one_types() {
        let mut app = app();
        assert!(app.menu().is_empty());
        type_in(&mut app, "/");
        assert_eq!(app.menu().len(), COMMANDS.len() + app.skills.skills.len());
        type_in(&mut app, "mod");
        assert_eq!(names(&app), ["/model"]);
        type_in(&mut app, "el gpt");
        assert_eq!(names(&app), ["/model"]); // its own line stays for the arguments
        app.set_input(String::new());
        type_in(&mut app, "/think");
        assert_eq!(names(&app), ["/think", "/thinking"]);
        app.set_input(String::new());
        type_in(&mut app, "/age"); // not a start: anywhere
        assert_eq!(names(&app), ["/usage"]);
        app.set_input("not a /command".into());
        assert!(app.menu().is_empty());
    }

    #[test]
    fn arrows_choose_tab_fills_enter_runs() {
        let mut app = app();
        type_in(&mut app, "/th");
        assert!(app.menu_move(false));
        app.menu_complete();
        assert_eq!(app.input_buffer, "/thinking");
        let before = app.show_thinking;
        app.press_enter();
        assert_ne!(app.show_thinking, before);
        assert!(app.input_buffer.is_empty());
        type_in(&mut app, "/rul");
        app.press_enter();
        assert!(last(&app).contains("Nothing is always allowed"));
    }

    #[test]
    fn half_typed_quit_or_missing_argument_is_only_filled_in() {
        let mut app = app();
        type_in(&mut app, "/ex");
        app.press_enter();
        assert!(!app.should_quit && app.input_buffer == "/exit");
        app.press_enter();
        assert!(app.should_quit);
        type_in(&mut app, "/forg");
        app.press_enter();
        assert_eq!(app.input_buffer, "/forget ");
        let mut app = self::app();
        type_in(&mut app, "/qu");
        app.press_enter();
        assert!(!app.should_quit && app.input_buffer == "/quit");
        app.press_enter();
        assert!(app.should_quit);
    }

    #[test]
    fn every_listed_command_exists() {
        for c in COMMANDS.iter().chain(ANSWERS) {
            // these start something that needs a runtime
            if matches!(c.name, "/init" | "/model" | "/clear" | "/compact") {
                continue;
            }
            let mut app = app();
            app.set_input(c.name.into());
            app.submit_message();
            let said = last(&app);
            let unknown = said.contains("Unknown command") || said.contains("unknown: /");
            assert!(!unknown, "{}: {said}", c.name);
        }
    }

    #[test]
    fn help_has_all_or_one() {
        let mut app = app();
        app.run_app_command("/help", None);
        for c in COMMANDS.iter().chain(ANSWERS) {
            assert!(last(&app).contains(c.name));
        }
        app.run_app_command("/help", Some("deny"));
        assert!(last(&app).contains("do not allow"));
    }

    #[test]
    fn rules_are_listed_and_removed() {
        let mut app = app();
        app.permissions = crate::tools::permissions::PermissionManager::load(
            None,
            std::path::Path::new("/nowhere"),
        );
        app.permissions.add_pattern("git *").unwrap();
        app.permissions.add_exact("ls").unwrap();
        app.run_app_command("/rules", None);
        assert!(
            last(&app).contains("1. git * (pattern)\n  2. ls"),
            "{}",
            last(&app)
        );
        app.run_app_command("/rules", Some("remove 1"));
        assert!(!app.permissions.is_allowed("git status"));
        assert!(app.permissions.is_allowed("ls"));
        app.run_app_command("/rules", Some("remove 2"));
        assert!(last(&app).contains("no rule 2"));
    }
}
