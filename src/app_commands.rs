//! Slash commands: the list of them, the menu shown while one is typed,
//! /help, and those that answer a permission prompt.

use std::time::Duration;

use crate::app::{App, ChatEntry};

pub struct Command {
    pub name: &'static str,
    /// Other names it has.
    aliases: &'static [&'static str],
    /// `<needed>` or `[optional]`; empty if there are `subs`.
    args: &'static str,
    pub help: &'static str,
    /// Its subcommands. The menu, /help and the error for a wrong one all come
    /// from here.
    subs: &'static [Sub],
    /// Further lines for `/help NAME`.
    more: &'static [&'static str],
}

/// A subcommand: name, arguments, what it does.
type Sub = (&'static str, &'static str, &'static str);

const fn c(name: &'static str, args: &'static str, help: &'static str) -> Command {
    Command {
        name,
        aliases: &[],
        args,
        help,
        subs: &[],
        more: &[],
    }
}

impl Command {
    const fn subs(mut self, subs: &'static [Sub]) -> Self {
        self.subs = subs;
        self
    }
    const fn more(mut self, more: &'static [&'static str]) -> Self {
        self.more = more;
        self
    }
    const fn alias(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }
    fn is(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }
    /// The arguments: `[list|save|start [N]]`.
    fn args(&self) -> String {
        if self.subs.is_empty() {
            return self.args.into();
        }
        let subs: Vec<String> = self.subs.iter().map(|s| words(s.0, s.1)).collect();
        format!("[{}]", subs.join("|"))
    }
}

/// `name args`, without a space at the end.
fn words(name: &str, args: &str) -> String {
    format!("{name} {args}").trim_end().to_string()
}

/// Answers to a permission prompt, the default first.
const ANSWERS: &[Command] = &[
    c("/always", "[pattern]", "allow, and do not ask again").more(&[
        "With a pattern, also all it covers (* is a wildcard): /always git *",
        "/rules lists what is allowed and removes it.",
    ]),
    c("/allow", "", "allow this once"),
    c("/deny", "", "do not allow it"),
];

/// Everything else, most used first. The menu and /help show this order.
const COMMANDS: &[Command] = &[
    c(
        "/help",
        "[command]",
        "all commands and keys, or one command",
    ),
    c(
        "/live",
        "[on|off]",
        "live voice: open or close the microphone",
    ),
    c("/stop", "", "stop the model and its tools, or a compaction").more(&[
        "Stopping a turn also holds continuous operation: /schedule start goes on.",
        "Ctrl+C does the same (and quits when nothing runs).",
    ]),
    c("/rules", "", "what is always allowed in this folder").subs(&[(
        "remove",
        "N",
        "ask again for rule N of the list",
    )]),
    c("/model", "[name]", "list models or switch"),
    c("/server", "[name]", "list servers or switch"),
    c("/context", "", "what fills the context window").subs(&[
        ("summary", "", "the text of the last compaction"),
        ("log", "", "what compaction did, step by step"),
    ]),
    c("/compact", "[focus]", "summarise older messages now")
        .more(&["focus: what the summary should keep above all"]),
    c(
        "/history",
        "",
        "what is kept: screen, saved chat, transcript log",
    ),
    c(
        "/btw",
        "<question>",
        "side question; answered below, not kept",
    )
    .more(&["The model works on meanwhile. Esc closes the answer."]),
    c("/clear", "", "start a new conversation"),
    c(
        "/checkpoint",
        "",
        "the server's compactions, saved; a new chat from one",
    )
    .alias(&["/checkpoints"])
    .subs(&[
        ("list", "", "the saved checkpoints (same as /checkpoint)"),
        ("save", "", "save the server's newest compaction now"),
        (
            "start",
            "[N]",
            "a new chat from checkpoint N of the list (default 1, the newest)",
        ),
    ]),
    c("/think", "", "how much to think")
        .alias(&["/effort"])
        .subs(&[
            ("default", "", "what the server or model does by itself"),
            ("off", "", "no thinking"),
            ("low", "", "a little"),
            ("medium", "", "some"),
            ("high", "", "a lot"),
            ("max", "", "the most"),
            ("budget", "<tokens|off>", "hard cap on thinking tokens"),
        ])
        .more(&[
            "Without the level: the current one, and those the model has.",
            "Keys: Shift+→/← raise or lower it, Alt+T cycles.",
        ]),
    c("/thinking", "", "show or hide the thinking"),
    c("/system", "", "the system prompt (SYSTEM.md)").subs(&[
        ("show", "", "print it"),
        ("reload", "", "read SYSTEM.md again"),
    ]),
    c(
        "/schedule",
        "",
        "scheduled messages and continuous operation (SCHEDULE.md)",
    )
    .subs(&[
        (
            "list",
            "",
            "the entries and when they are due (same as /schedule)",
        ),
        (
            "start",
            "",
            "start continuous operation, or go on after a stop or pause",
        ),
        (
            "stop",
            "",
            "hold continuous operation; other scheduled messages still come",
        ),
        (
            "pause",
            "",
            "send nothing: no scheduled messages, no continuous operation",
        ),
        ("resume", "", "end a pause"),
        ("run", "NAME", "send an entry now, due or not"),
        (
            "reload",
            "",
            "read SCHEDULE.md now (changes are noticed by themselves)",
        ),
    ])
    .more(&[
        "stop lets the running turn end; Ctrl+C or /stop ends the turn and holds too.",
        "During both, events wait. A stop lasts over a restart, a pause does not.",
    ]),
    c(
        "/events",
        "",
        "event sources ([[events]]): state and counts",
    ),
    c("/remember", "<text>", "save a memory").more(REMEMBER_OPTIONS),
    c("/remember-this", "", "save the last reply as a memory").more(REMEMBER_OPTIONS),
    c("/memory", "", "saved memories: list, file, export").subs(&[
        (
            "list",
            "[--global|--project]",
            "the 50 newest of each, or of one (same as /memory)",
        ),
        ("organize", "", "let the model file them under topics"),
        ("export", "", "write them as files now"),
        ("disable", "", "no memory until chatus is restarted"),
    ]),
    c("/forget", "<id>", "delete a memory").more(&[
        "/memory shows the ids.",
        "--global: the id is one of the global memories",
    ]),
    c("/skills", "", "list skills"),
    c("/tools", "", "list tools and their size in the prompt"),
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

const REMEMBER_OPTIONS: &[&str] = &[
    "--global: for all folders (else: for this one)",
    "--kind=user|feedback|project|reference: what it is about (else: project)",
];

/// Keys, for /help.
const KEYS: &[(&str, &str)] = &[
    ("Enter", "send; while the model works: queue"),
    (
        "Alt+Enter",
        "new line; while the model works: send now, into its next request",
    ),
    ("Shift+Enter, Ctrl+J", "new line"),
    (
        "Enter on an empty line",
        "send queued messages now; at a permission prompt: /always",
    ),
    (
        "Ctrl+X Ctrl+S, Ctrl+Enter",
        "interrupt the model and send queued messages",
    ),
    (
        "Ctrl+C",
        "stop the model or a compaction; quit when nothing runs",
    ),
    (
        "Esc Esc Esc (quickly)",
        "stop the model; at a permission prompt: deny; else quit",
    ),
    ("↑ ↓", "lines of the message, then earlier messages"),
    ("Wheel, PgUp PgDn", "scroll; Home End: on an empty line"),
    (
        "Shift+→ Shift+←, Alt+T",
        "more or less thinking; next level",
    ),
    ("Ctrl+T", "show or hide the thinking"),
    ("Alt+P", "show or hide what is sent (/prompt)"),
    ("Ctrl+L", "repaint the screen"),
    ("'ultrathink' in a message", "most thinking for that turn"),
];

fn command(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().chain(ANSWERS).find(|c| c.is(name))
}

/// `Usage: /x [a|b]`, for a command used wrongly.
pub fn usage(name: &str) -> String {
    let Some(c) = command(name) else {
        return String::new();
    };
    let more = if c.subs.is_empty() && c.more.is_empty() {
        String::new()
    } else {
        format!(" (/help {} says more)", &c.name[1..])
    };
    format!("Usage: {}{more}", words(c.name, &c.args()))
}

/// The answer to a subcommand that `name` does not have.
pub fn unknown_sub(name: &str, sub: &str) -> String {
    format!("{name}: unknown '{sub}'. {}", usage(name))
}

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
            args: c.args(),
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
    /// is complete, its own line and its subcommands.
    pub fn menu(&self) -> Vec<MenuItem> {
        let text = self.input_buffer.as_str();
        if self.menu_closed || !text.starts_with('/') || text.contains('\n') {
            return Vec::new();
        }
        let mut all = self.commands();
        if let Some((name, rest)) = text.split_once(' ') {
            if let Some(c) = command(name).filter(|c| !c.subs.is_empty()) {
                return sub_menu(c, name, rest);
            }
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

    /// Put the highlighted command or subcommand into the input line. None if
    /// it is there already.
    fn menu_fill(&mut self) -> Option<MenuItem> {
        let menu = self.menu();
        let item = menu.get(self.menu_selected(menu.len()))?.clone();
        let typed = self.input_buffer.as_str();
        if typed.contains(' ')
            && typed
                .strip_prefix(item.name.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        {
            return None;
        }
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
            // A subcommand is only filled in: the next Enter runs it.
            if item.name.contains(' ') && item.name != typed {
                return;
            }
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
            ("remove", Err(_)) => usage("/rules"),
            _ => unknown_sub("/rules", sub),
        }
    }

    fn help(&self, arg: Option<&str>) -> String {
        if let Some(arg) = arg {
            let name = format!("/{}", arg.trim_start_matches('/'));
            // "/help schedule stop" too
            let name = name.split_whitespace().next().unwrap_or("/");
            if let Some(c) = command(name) {
                return help_one(c);
            }
            return match self.commands().iter().find(|c| c.name == name) {
                Some(skill) => format!("{}\n  {}", skill.name, skill.help),
                None => format!("Unknown command: {name}. Type / for a list."),
            };
        }
        let answers: Vec<MenuItem> = ANSWERS.iter().map(MenuItem::from).collect();
        let mut others = self.commands();
        others.retain(|c| !answers.contains(c));
        let lines = |v: &[MenuItem]| {
            v.iter()
                .map(|c| columns(&words(&c.name, &c.args), &c.help))
                .collect::<String>()
        };
        let keys: String = KEYS.iter().map(|(k, what)| columns(k, what)).collect();
        format!(
            "Type / to see and filter the commands: ↑↓ choose, Tab fills in, Enter runs. \
             /help NAME explains one.\n\n\
             When the model asks for permission (Enter alone = /always):\n{}\n\
             Commands:\n{}\nKeys:\n{}",
            lines(&answers),
            lines(&others),
            keys.trim_end()
        )
    }
}

/// `  what    explanation`; a long `what` has a line of its own.
fn columns(what: &str, explanation: &str) -> String {
    if explanation.is_empty() {
        format!("  {what}\n")
    } else if what.chars().count() > 30 {
        format!("  {what}\n  {:<30} {explanation}\n", "")
    } else {
        format!("  {what:<30} {explanation}\n")
    }
}

/// /help NAME
fn help_one(c: &Command) -> String {
    let mut out = format!("{}\n  {}\n", words(c.name, &c.args()), c.help);
    for (name, args, what) in c.subs {
        out.push_str(&columns(&words(&words(c.name, name), args), what));
    }
    for line in c.more {
        out.push_str(&format!("  {line}\n"));
    }
    if !c.aliases.is_empty() {
        out.push_str(&format!("  Also: {}\n", c.aliases.join(", ")));
    }
    out.trim_end().to_string()
}

/// The menu after `/command `: the command itself and its subcommands, those
/// that fit what is typed of one.
fn sub_menu(c: &Command, name: &str, rest: &str) -> Vec<MenuItem> {
    let own = MenuItem {
        name: name.into(),
        args: c.args(),
        help: c.help.into(),
    };
    let item = |s: &Sub| MenuItem {
        name: format!("{name} {}", s.0),
        args: s.1.into(),
        help: s.2.into(),
    };
    let typed = rest.to_lowercase();
    let first = typed.split(' ').next().unwrap_or("");
    if first.is_empty() {
        return std::iter::once(own)
            .chain(c.subs.iter().map(item))
            .collect();
    }
    if let Some(s) = c.subs.iter().find(|s| s.0 == first) {
        return vec![item(s)];
    }
    let near: Vec<MenuItem> = c
        .subs
        .iter()
        .filter(|s| s.0.starts_with(typed.as_str()))
        .map(item)
        .collect();
    if near.is_empty() { vec![own] } else { near }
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

    /// `sub` with something for its arguments.
    fn call(c: &Command, (name, args, _): &Sub) -> String {
        let arg = match args.trim_matches(['[', ']', '<', '>']) {
            "" => "",
            "N" => "1",
            "tokens|off" => "off",
            "--global|--project" => "--global",
            _ => "x",
        };
        words(&words(c.name, name), arg)
    }

    #[test]
    fn every_listed_subcommand_is_taken() {
        for c in COMMANDS.iter().chain(ANSWERS) {
            for s in c.subs {
                let mut app = app();
                app.scheduler = Some(crate::schedule::Scheduler::load(
                    vec![],
                    None,
                    chrono::Local::now(),
                ));
                app.set_input(call(c, s));
                app.submit_message();
                let said = last(&app);
                assert!(
                    !said.contains(": unknown") && !said.starts_with("Usage"),
                    "{}: {said}",
                    call(c, s)
                );
            }
            // Checkpoints need a saved chat, which this one is not.
            if c.subs.is_empty() || c.name == "/checkpoint" {
                continue;
            }
            let mut app = app();
            app.scheduler = Some(crate::schedule::Scheduler::load(
                vec![],
                None,
                chrono::Local::now(),
            ));
            app.set_input(format!("{} nonsense", c.name));
            app.submit_message();
            assert!(last(&app).contains(&usage(c.name)), "{}", last(&app));
        }
    }

    #[test]
    fn the_readme_lists_every_command_with_its_arguments() {
        let readme = include_str!("../README.md").replace("\\|", "|");
        for c in COMMANDS.iter().chain(ANSWERS) {
            let shown = words(c.name, &c.args());
            assert!(readme.contains(&format!("`{shown}`")), "README: {shown}");
        }
    }

    #[test]
    fn subcommands_are_offered_and_only_filled_in() {
        let mut app = app();
        type_in(&mut app, "/schedule ");
        assert_eq!(app.menu().len(), 8, "the command and its 7");
        type_in(&mut app, "st");
        assert_eq!(names(&app), ["/schedule start", "/schedule stop"]);
        app.menu_move(false);
        app.press_enter();
        assert_eq!(app.input_buffer, "/schedule stop", "filled in, not run");
        app.press_enter();
        assert!(app.input_buffer.is_empty());
        type_in(&mut app, "/schedule r");
        app.menu_move(false);
        app.menu_complete();
        assert_eq!(app.input_buffer, "/schedule run ");
        type_in(&mut app, "morning");
        assert_eq!(names(&app), ["/schedule run"]);
        app.menu_complete();
        assert_eq!(app.input_buffer, "/schedule run morning");
        app.set_input(String::new());
        type_in(&mut app, "/effort hi");
        assert_eq!(names(&app), ["/effort high"], "another name of /think");
        // The plain command runs with a space after it, too.
        app.set_input(String::new());
        type_in(&mut app, "/rules ");
        app.press_enter();
        assert!(last(&app).contains("Nothing is always allowed"));
    }

    #[test]
    fn help_for_one_command_explains_its_subcommands() {
        let mut app = app();
        app.run_app_command("/help", Some("schedule"));
        for word in ["start", "stop", "pause", "resume", "run NAME", "restart"] {
            assert!(last(&app).contains(word), "{word}: {}", last(&app));
        }
        app.run_app_command("/help", Some("effort"));
        assert!(last(&app).starts_with("/think [default|off|"));
        app.run_app_command("/help", Some("nonsense"));
        assert!(last(&app).contains("Unknown command"));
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
