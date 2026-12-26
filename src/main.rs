mod api;
mod app;
mod app_backend;
mod app_btw;
mod app_checkpoint;
mod app_commands;
mod app_context;
mod app_events;
mod app_history;
mod app_loop_guard;
mod app_prompt_view;
mod app_schedule;
mod app_seamless;
mod app_skills;
mod app_tools;
mod autonomy;
mod background_extract;
#[cfg(test)]
mod bench_context;
mod chat_log;
mod checkpoint;
#[allow(
    dead_code,
    reason = "shared with the library, which also exposes legacy compaction helpers"
)]
mod compact;
mod compression_ledger;
mod config;
mod event;
mod events;
mod history;
mod line_edit;
mod live;
mod loop_guard;
mod mcp;
mod memory;
mod migrate;
mod resume;
mod schedule;
mod seamless_view;
mod skills;
mod stuck;
mod subagent;
mod system_prompt;
mod thinking;
mod tools;
mod transcript;
mod triple_esc;
mod ui;
mod web;

use std::io;
use std::path::PathBuf;

use anyhow::Result;
use crossterm::{
    event::{
        self as ct_event, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste,
        EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseEventKind,
    },
    execute,
    style::ResetColor,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::app::App;
use crate::config::mcp_config::McpConfig;
use crate::config::settings::AppConfig;
use crate::event::AppEvent;

const USAGE: &str = "\
Usage: chatus [options]

  -c, --continue   go on with the last chat in this folder
      --yolo       run every tool without asking
      --ask        ask before running tools, even with yolo in the config
  -V, --version    show the installed version
  -h, --help       show this

Type / in the chat for its commands.";

/// BEL can trigger sound or flash the screen, depending on the terminal.
struct QuietTerminal<W>(W);

impl<W: io::Write> io::Write for QuietTerminal<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match buf.iter().position(|&byte| byte == b'\x07') {
            Some(0) => Ok(1),
            Some(end) => self.0.write(&buf[..end]),
            None => self.0.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[test]
fn terminal_output_suppresses_bells() {
    use io::Write;

    let mut writer = QuietTerminal(Vec::new());
    writer.write_all(b"\x07text\x07\x07\x1b[0m\x07").unwrap();
    assert_eq!(writer.0, b"text\x1b[0m");
}

#[cfg(not(tarpaulin_include))]
#[tokio::main]
async fn main() -> Result<()> {
    let (mut yolo, mut ask, mut continue_chat) = (false, false, false);
    // Internal: `--extract-session ID [--server NAME] [--model M]`, the
    // detached memory extraction /exit leaves behind (see background_extract).
    let mut extract = background_extract::Job::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .and_then(|v| v.into_string().ok())
                .unwrap_or_default()
        };
        match arg.to_str() {
            Some("--yolo") => yolo = true,
            Some("--ask") => ask = true,
            Some("--continue" | "-c") => continue_chat = true,
            Some("--extract-session") => {
                if let Ok(id) = value().parse() {
                    extract.sessions.push(id);
                }
            }
            Some("--server") => extract.server = Some(value()),
            Some("--model") => extract.model = Some(value()),
            Some("--version" | "-V") => {
                println!("chatus {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => {
                eprintln!("chatus: unknown option {}\n\n{USAGE}", arg.display());
                std::process::exit(2);
            }
        }
    }

    let project_dir = std::env::current_dir()?;
    // before anything reads or creates a folder under the new name
    let moved = migrate::run(&project_dir);

    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("chatus");

    let config = AppConfig::load(&config_dir.join("config.toml"))?;
    let mcp_config = McpConfig::load(&config_dir.join("mcp.json"))?;
    crate::web::init(
        config.web.clone(),
        config.research.clone(),
        dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("chatus"),
    );

    if !extract.sessions.is_empty() {
        return background_extract::run(extract, &config, &project_dir).await;
    }
    let retention = resume::Retention {
        keep: config.history.chats_keep,
        keep_days: config.history.chats_keep_days,
        max_mb: config.history.chats_max_mb,
    };
    let mut chat_store = resume::ChatStore::default_root()
        .map(|root| resume::ChatStore::new(&root, &project_dir).with_retention(retention));
    let mut saved_chat = None;
    if continue_chat && let Some(s) = &mut chat_store {
        match s.load_last() {
            Ok(chat) => saved_chat = chat,
            Err(e) => {
                eprintln!("chatus: cannot continue: {e}");
                std::process::exit(1);
            }
        }
    }
    let (memory, memory_disabled_reason) = if config.memory.enabled {
        match crate::memory::MemoryService::open(&config, &project_dir).await {
            Ok(svc) => {
                if config.memory.mirror {
                    svc.start_mirror();
                }
                (Some(std::sync::Arc::new(svc)), None)
            }
            Err(e) => {
                eprintln!("[memory] disabled: {e}");
                (None, Some(e.to_string()))
            }
        }
    } else {
        (None, None)
    };

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AppEvent>();

    // before the tools are listed: the shell tool's description names them
    let shell_limits =
        crate::tools::shell::set_limits(&config.tools.shell_cpus, config.tools.shell_nice);
    let mut app = App::new(config, mcp_config.clone(), event_tx.clone(), memory.clone())?;
    match (shell_limits, crate::tools::shell::limits()) {
        (Err(e), _) => app.messages.push(app::ChatEntry::System(format!(
            "[tools] {e}: shell commands run without limits."
        ))),
        (Ok(()), Some(l)) => app.messages.push(app::ChatEntry::System(format!(
            "Shell commands run on CPU threads {} at nice {} ([tools] shell_cpus, shell_nice).",
            app.config.tools.shell_cpus.trim(),
            l.nice
        ))),
        (Ok(()), None) => {}
    }
    app.chat_store = chat_store;
    if app.config.history.log {
        app.transcript = transcript::Transcript::default_root()
            .map(|root| transcript::Transcript::new(&root, &project_dir, &app.config.history));
    }
    if let Some(chat) = saved_chat {
        app.restore_chat(chat);
    } else if continue_chat {
        app.messages.push(app::ChatEntry::System(
            "No saved chat in this folder yet; this is a new one.".into(),
        ));
    }
    app.messages
        .extend(moved.into_iter().map(app::ChatEntry::System));
    app.refresh_context_limit();
    app.tool_output_dir = dirs::cache_dir().map(|d| d.join("chatus/tool-output"));
    app.history = history::InputHistory::with_file(
        config_dir.join("history.jsonl"),
        history::DEFAULT_MAX_ENTRIES,
    );

    if let Some(reason) = memory_disabled_reason {
        app.memory_disabled_reason = Some(reason);
    }

    app.yolo = !ask && (yolo || app.config.defaults.yolo);

    // Recover orphan sessions on startup
    if let Some(svc) = memory {
        let api = app.api_client.clone();
        let model = app.active_model.clone();
        let resumed = app.resume_session;
        let tx = event_tx.clone();
        tokio::spawn(async move {
            match svc.check_embeddings().await {
                Ok(()) => {
                    let _ = svc.embed_missing().await;
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!(
                        "{e}. Memory remains available with keyword search."
                    )));
                }
            }
            if let Ok(n) = svc.recover_orphans(&api, model, resumed).await
                && n > 0
            {
                // The screen is up by now: a note in the chat, not stderr.
                let _ = tx.send(AppEvent::Notice(format!(
                    "Memory: saved {n} earlier session{} that ended without it.",
                    if n == 1 { "" } else { "s" }
                )));
            }
        });
    }

    // How many requests the server runs at once decides whether there are
    // subagents, so it is known before the first request too.
    let slots_probe = {
        let client = api::client::ApiClient::new(app.api_client.server().clone());
        tokio::spawn(async move { client.total_slots().await })
    };
    // MCP servers connect in parallel. Wait briefly for them before the
    // first request, so the tool list (part of the cached prompt prefix)
    // is complete from the start; late ones are still added.
    let (mcp_tx, mut mcp_rx) = mpsc::unbounded_channel::<AppEvent>();
    let mut mcp_waiting = 0usize;
    for (name, entry) in &mcp_config.mcp_servers {
        if entry.disabled {
            continue;
        }
        mcp_waiting += 1;
        let name = name.clone();
        let entry = entry.clone();
        let tx = mcp_tx.clone();
        tokio::spawn(async move {
            let ev = match mcp::McpServer::connect(name.clone(), &entry).await {
                Ok(server) => AppEvent::McpConnected {
                    server_name: name,
                    entry,
                    server: std::sync::Arc::new(tokio::sync::Mutex::new(server)),
                },
                Err(e) => AppEvent::McpError {
                    server_name: name,
                    error: format!("{e:#}"),
                },
            };
            let _ = tx.send(ev);
        });
    }
    drop(mcp_tx);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while mcp_waiting > 0 {
        match tokio::time::timeout_at(deadline, mcp_rx.recv()).await {
            Ok(Some(ev)) => {
                mcp_waiting -= 1;
                app.handle_mcp_event(ev, false).await;
            }
            _ => break,
        }
    }
    if let Ok(slots) = slots_probe.await {
        app.server_slots = slots;
    }
    if let Some(note) = app.subagents_note() {
        app.messages.push(app::ChatEntry::System(note));
    }
    if mcp_waiting > 0 {
        app.messages.push(app::ChatEntry::System(format!(
            "{mcp_waiting} MCP server(s) still connecting; they will be added when ready."
        )));
        let tx = event_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = mcp_rx.recv().await {
                let _ = tx.send(ev);
            }
        });
    }
    {
        // Scheduled messages: global then project SCHEDULE.md.
        let files = vec![
            config_dir.join(crate::schedule::FILE_NAME),
            project_dir.join(crate::schedule::FILE_NAME),
        ];
        let state = dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| d.join("chatus/schedule-state.json"));
        let sched = crate::schedule::Scheduler::load(files, state, chrono::Local::now());
        if !sched.entries.is_empty() || !sched.errors.is_empty() {
            let next = sched
                .entries
                .iter()
                .filter_map(|e| sched.next_run(e).map(|t| (t, e.name.clone())))
                .min();
            let mut note = format!(
                "Schedule: {} entr{}",
                sched.entries.len(),
                if sched.entries.len() == 1 { "y" } else { "ies" }
            );
            if let Some((t, name)) = next {
                note.push_str(&format!(", next '{name}' at {}", t.format("%a %H:%M")));
            }
            note.push_str(" (/schedule)");
            for e in &sched.errors {
                note.push_str(&format!("\n! {e}"));
            }
            app.messages.push(app::ChatEntry::System(note));
        }
        app.scheduler = Some(sched);
        // Continuous operation, if SCHEDULE.md has it: before the prefill,
        // since it adds the next_cycle tool.
        app.auto.path = dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| autonomy::heartbeat_path(&d, &project_dir));
        app.auto_follow_schedule();
        app.events_start(&mcp_config);
    }
    // Tool list and system messages are final now: prefill them while the
    // user types the first message ([context] warm_on_start).
    app.warm_prefix();
    if let Some(note) = crate::app_tools::project_mcp_notice(&project_dir, &mcp_config) {
        app.messages.push(app::ChatEntry::System(note));
    }
    if let Some(note) = crate::tools::permissions::legacy_notice(&project_dir) {
        app.messages.push(app::ChatEntry::System(note));
    }

    // A crash must not leave the terminal unusable and its message unseen.
    // (Only here: a panic in a worker task does not end the app.)
    let main_thread = std::thread::current().id();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main_thread {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                DisableMouseCapture,
                LeaveAlternateScreen,
                crossterm::cursor::Show
            );
            default_hook(info);
        }
    }));
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Bracketed paste: a paste arrives as one Event::Paste instead of key
    // presses, so its newlines do not submit it line by line.
    execute!(
        stdout,
        ResetColor,
        EnterAlternateScreen,
        EnableBracketedPaste
    )?;
    if app.mouse_scroll {
        execute!(stdout, EnableMouseCapture)?;
    }
    let (theme, mut startup_input) = ui::terminal_colors::resolve(&app.config.theme, &mut stdout);
    app.theme = theme;
    let backend = CrosstermBackend::new(QuietTerminal(stdout));
    let mut terminal = Terminal::new(backend)?;

    // Terminal input is read with crossterm's *blocking* poll/read, so it runs on a
    // plain OS thread, not a tokio task. As a tokio task it never reached an
    // `.await`, so the runtime could not cancel it: on /exit, Esc or Ctrl+C the
    // main loop ended, the terminal was restored, and then the runtime's shutdown
    // waited forever for that worker — the process hung instead of returning to
    // the shell. A detached thread does not hold up shutdown; it also stops by
    // itself once the receiving side of the channel is gone.
    let input_tx = event_tx.clone();
    std::thread::Builder::new()
        .name("chatus-input".into())
        .spawn(move || {
            loop {
                let event = startup_input.pop_front().or_else(|| {
                    if ct_event::poll(std::time::Duration::from_millis(50)).unwrap_or(false) {
                        ct_event::read().ok()
                    } else {
                        None
                    }
                });
                if let Some(event) = event {
                    let sent = match event {
                        Event::Key(key) if key.kind == ct_event::KeyEventKind::Release => continue,
                        Event::Key(key) => input_tx.send(AppEvent::Key(key)),
                        Event::Resize(_, _) => input_tx.send(AppEvent::Resize),
                        Event::Paste(text) => input_tx.send(AppEvent::Paste(text)),
                        // Wheel only; clicks and motion are dropped here.
                        Event::Mouse(m) => match m.kind {
                            MouseEventKind::ScrollUp => input_tx.send(AppEvent::Scroll(-3)),
                            MouseEventKind::ScrollDown => input_tx.send(AppEvent::Scroll(3)),
                            _ => Ok(()),
                        },
                        _ => Ok(()),
                    };
                    if sent.is_err() {
                        break;
                    }
                } else if input_tx.is_closed() {
                    break;
                }
            }
        })?;

    let health_tx = event_tx.clone();
    let (health_watch, mut health_server) =
        tokio::sync::watch::channel(app.api_client.server().clone());
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        loop {
            let server = health_server.borrow_and_update().clone();
            let mut req = client.get(format!("{}/models", server.url));
            if let Some(ref key) = server.api_key {
                req = req.bearer_auth(key);
            }
            let healthy = req
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            // Not if the server was switched during the check.
            match health_server.has_changed() {
                Ok(false) => {
                    let _ = health_tx.send(AppEvent::HealthCheck(healthy));
                }
                Ok(true) => continue,
                Err(_) => break,
            }
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(30), health_server.changed())
                    .await;
        }
    });

    // Background compaction on a seamless server: its status every 2 s. A
    // GET that never reaches the engine; nothing is asked of other servers.
    let seamless_tx = event_tx.clone();
    let mut seamless_server = health_watch.subscribe();
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        let mut asked = false;
        loop {
            if !crate::api::client::seamless_on() {
                if asked {
                    asked = false;
                    let _ = seamless_tx.send(AppEvent::SeamlessStatus(None));
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
            let server = seamless_server.borrow_and_update().clone();
            let mut req = client.get(format!("{}/seamless", server.url));
            if let Some(ref key) = server.api_key {
                req = req.bearer_auth(key);
            }
            let got = match req.timeout(std::time::Duration::from_secs(3)).send().await {
                Ok(r) if r.status().is_success() => {
                    r.json::<crate::seamless_view::Status>().await.ok()
                }
                _ => None,
            };
            asked = true;
            if seamless_tx.send(AppEvent::SeamlessStatus(got)).is_err() {
                break;
            }
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), seamless_server.changed())
                    .await;
        }
    });

    let idle_tx = event_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            interval.tick().await;
            if idle_tx.send(AppEvent::IdleTick).is_err() {
                break;
            }
        }
    });

    let mut ctrl_x_pending = false;
    let mut triple_esc = triple_esc::TripleEsc::default();
    loop {
        // The health check follows /server.
        health_watch.send_if_modified(|s| {
            let now = app.api_client.server();
            let changed = s.url != now.url || s.api_key != now.api_key;
            if changed {
                *s = now.clone();
            }
            changed
        });
        terminal.draw(|f| {
            ui::draw(f, &app, &app.theme);
        })?;

        app.anim_frame = app.anim_frame.wrapping_add(1);

        // Handle the event that woke us plus whatever else is already queued
        // (up to a batch) before redrawing: a command printing 200k lines
        // sends one event per line, and one full redraw per line made
        // the UI fall minutes behind.
        // While something runs, redraw at least once a second so elapsed
        // times move even when the server is quiet (e.g. a queued request).
        let ticking = !app.idle() || app.btw.as_ref().is_some_and(|b| !b.finished());
        // A request in progress: four frames a second, so its timers, bar
        // and speed move as the server goes.
        let live = app.live.is_some() || app.warm_live.is_some();
        let beat = std::time::Duration::from_millis(if live { 250 } else { 1000 });
        let mut pending = if ticking || live {
            match tokio::time::timeout(beat, event_rx.recv()).await {
                Ok(ev) => ev,
                Err(_) => continue,
            }
        } else {
            event_rx.recv().await
        };
        let mut batch = 0;
        while let Some(event) = pending.take() {
            let event = match event {
                // Left over from work that was stopped or cleared.
                AppEvent::Turn { turn, .. } if turn != app.turn => {
                    pending = event_rx.try_recv().ok();
                    continue;
                }
                AppEvent::Turn { event, .. } => *event,
                other => other,
            };
            match event {
                AppEvent::Turn { .. } => {} // unwrapped above
                AppEvent::Key(_) | AppEvent::Paste(_) | AppEvent::Scroll(_) => {
                    app.auto.human = std::time::Instant::now();
                }
                AppEvent::Resize
                | AppEvent::IdleTick
                | AppEvent::HealthCheck(_)
                | AppEvent::ModelsLoaded(_)
                | AppEvent::ContextLimit { .. }
                | AppEvent::MemoryStatus { .. }
                | AppEvent::MemoryExtractionDone { .. }
                | AppEvent::MemoryCheckpointDone { .. }
                | AppEvent::Source { .. }
                | AppEvent::McpConnected { .. }
                | AppEvent::McpError { .. }
                | AppEvent::Error(_)
                | AppEvent::Checkpoint { .. }
                | AppEvent::EventsDue
                | AppEvent::Notice(_) => {}
                // Stream, tool, subagent, compression and background events:
                // the work is moving (see the heartbeat's "stalled").
                _ => app.auto.progress = std::time::Instant::now(),
            }
            match event {
                AppEvent::Turn { .. } => {} // unwrapped above
                AppEvent::StreamFailed(id, e) if id == app.request_seq => {
                    app.handle_stream_failed(e)
                }
                AppEvent::StreamFailed(..) => {}
                AppEvent::SubagentFailed {
                    index,
                    request,
                    error,
                } => {
                    if app.subagent_request_current(index, request) {
                        app.handle_subagent_failed(index, error);
                    }
                }
                AppEvent::Key(key) => {
                    app.last_activity = std::time::Instant::now();
                    if key.code != KeyCode::Esc {
                        triple_esc.reset();
                    }
                    // Scrolling and the prompt view work in every state.
                    let alt = key.modifiers.contains(KeyModifiers::ALT);
                    let ctrl = key.modifiers == KeyModifiers::CONTROL;
                    let after_ctrl_x = std::mem::replace(
                        &mut ctrl_x_pending,
                        ctrl && matches!(key.code, KeyCode::Char('x' | 'X')),
                    );
                    let handled = match key.code {
                        KeyCode::Char('s' | 'S') if ctrl && after_ctrl_x => {
                            app.send_queue_now();
                            true
                        }
                        KeyCode::Enter if ctrl => {
                            app.send_queue_now();
                            true
                        }
                        KeyCode::PageUp => {
                            app.scroll_page(true);
                            true
                        }
                        KeyCode::PageDown => {
                            app.scroll_page(false);
                            true
                        }
                        KeyCode::Home if app.input_buffer.is_empty() => {
                            app.scroll_to(true);
                            true
                        }
                        KeyCode::End if app.input_buffer.is_empty() => {
                            app.scroll_to(false);
                            true
                        }
                        KeyCode::Char('p' | 'P') if alt => {
                            app.toggle_prompt_view();
                            true
                        }
                        // Repaint everything: clears what another program
                        // wrote over the screen.
                        KeyCode::Char('l' | 'L') if ctrl => {
                            terminal.clear()?;
                            true
                        }
                        _ => false,
                    };
                    if handled {
                    } else if key.code == KeyCode::Esc
                        && app.pending_permission.is_none()
                        && app.close_btw()
                    {
                        // Esc closes the /btw panel first.
                        triple_esc.reset();
                    } else if key.code == KeyCode::Esc {
                        use triple_esc::Target;
                        let target = if app.pending_permission.is_some() {
                            Target::Deny
                        } else if app.busy() {
                            Target::Stop
                        } else {
                            Target::Quit
                        };
                        if triple_esc.press(std::time::Instant::now(), target) {
                            match target {
                                Target::Deny => app.handle_permission_response(false, false),
                                Target::Stop => app.abort_streaming(),
                                Target::Quit => app.should_quit = true,
                            }
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                if app.compaction.is_some()
                                    && !(app.busy() && app.idle_compaction())
                                {
                                    app.cancel_compaction();
                                } else if app.busy() {
                                    app.abort_streaming();
                                } else {
                                    app.should_quit = true;
                                }
                            }
                            KeyCode::Char('t' | 'T')
                                if key.modifiers.contains(KeyModifiers::ALT) =>
                            {
                                app.cycle_thinking_level();
                            }
                            KeyCode::Left | KeyCode::Right
                                if key.modifiers == KeyModifiers::SHIFT =>
                            {
                                app.step_thinking_level(key.code == KeyCode::Right);
                            }
                            KeyCode::Char('t' | 'T')
                                if key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                app.toggle_thinking();
                            }
                            // Alt+Enter while the model works: send now (into its
                            // next request); otherwise a newline, like Shift+Enter.
                            KeyCode::Enter
                                if key.modifiers.contains(KeyModifiers::ALT)
                                    && app.busy()
                                    && !app.input_buffer.trim().is_empty() =>
                            {
                                app.send_now();
                            }
                            KeyCode::Enter
                                if key
                                    .modifiers
                                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                            {
                                app.edit_input(line_edit::EditOp::Insert('\n'));
                            }
                            // Ctrl+J (a raw line feed): newline in every terminal.
                            KeyCode::Char('j' | 'J')
                                if key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                app.edit_input(line_edit::EditOp::Insert('\n'));
                            }
                            KeyCode::Enter => {
                                app.press_enter();
                            }
                            KeyCode::Up => {
                                if !app.menu_move(true) {
                                    app.arrow_up();
                                }
                            }
                            KeyCode::Down => {
                                if !app.menu_move(false) {
                                    app.arrow_down();
                                }
                            }
                            KeyCode::Tab => app.menu_complete(),
                            _ => {
                                if let Some(op) = line_edit::op_for_key(&key) {
                                    app.edit_input(op);
                                }
                            }
                        }
                    }
                }
                AppEvent::Stream(id, _) if id != app.request_seq => {}
                AppEvent::Stream(_, stream_event) => {
                    app.last_activity = std::time::Instant::now();
                    let done = matches!(stream_event, crate::api::client::StreamEvent::Done);
                    app.handle_stream_event(stream_event);
                    if done {
                        app.schedule_tick();
                    }
                }
                AppEvent::ToolResult {
                    tool_call_id,
                    result,
                    success,
                } => {
                    app.handle_tool_result(tool_call_id, result, success);
                }
                AppEvent::ToolOutputChunk {
                    agent: Some(i),
                    chunk,
                } => {
                    if let Some(state) = app.subagent_states.get_mut(i) {
                        state.output_bytes += chunk.len();
                        state.output_tail = chunk;
                    }
                }
                AppEvent::ToolOutputChunk { agent: None, chunk } => {
                    app.tool_output_lines += chunk.matches('\n').count();
                    app.tool_output_buffer.push_str(&chunk);
                }
                ev @ (AppEvent::McpConnected { .. } | AppEvent::McpError { .. }) => {
                    app.handle_mcp_event(ev, true).await;
                }
                AppEvent::CompactDone { id } => {
                    app.last_activity = std::time::Instant::now();
                    app.collect_compaction(id);
                }
                AppEvent::WarmStream { id, event } => app.on_warm_stream(id, event),
                AppEvent::CacheWarmed {
                    id,
                    kind,
                    secs,
                    prompt_tokens,
                    error,
                } => {
                    app.on_cache_warmed(id, kind, secs, prompt_tokens, error);
                }
                AppEvent::IdleTick => {
                    app.schedule_tick();
                    app.skills_poll();
                }
                AppEvent::EventsDue => app.events_due(),
                AppEvent::Paste(text) => {
                    ctrl_x_pending = false;
                    app.last_activity = std::time::Instant::now();
                    app.paste(&text);
                }
                AppEvent::Scroll(lines) => {
                    app.scroll_lines(lines);
                }
                AppEvent::Resize => {
                    // Redraw with new dimensions happens at top of loop
                }
                AppEvent::ContextLimit {
                    server,
                    model,
                    limit,
                    slots,
                    info,
                } => {
                    // Ignore a lookup that finished after a /model or /server switch.
                    if server == app.active_server_name && model == app.active_model {
                        app.apply_context_limit(limit, slots, info);
                    }
                }
                AppEvent::ModelsLoaded(models) => {
                    if models.is_empty() {
                        app.messages.push(app::ChatEntry::System(
                            "No models available on this server.".into(),
                        ));
                    } else {
                        let list: Vec<String> = models.iter().map(|m| format!("  {m}")).collect();
                        app.messages.push(app::ChatEntry::System(format!(
                            "Available models:\n{}",
                            list.join("\n")
                        )));
                    }
                }
                AppEvent::HealthCheck(healthy) => app.health_checked(healthy),
                AppEvent::Checkpoint { key, outcome } => app.checkpoint_done(key, outcome),
                AppEvent::SeamlessStatus(status) => match status {
                    Some(s) => {
                        if let Some(w) = app.seamless.update(s) {
                            app.messages.push(app::ChatEntry::System(w));
                        }
                    }
                    None => app.seamless.clear(),
                },
                AppEvent::Error(e) => {
                    app.messages
                        .push(app::ChatEntry::System(format!("Error: {e}")));
                }
                AppEvent::Notice(note) => {
                    app.messages.push(app::ChatEntry::System(note));
                }
                AppEvent::SubagentStream {
                    index,
                    request,
                    event,
                } => {
                    if app.subagent_request_current(index, request) {
                        app.handle_subagent_stream(index, event);
                    }
                }
                AppEvent::Btw { id, event } => app.handle_btw_event(id, event),
                AppEvent::BtwFailed { id, error } => app.handle_btw_failed(id, error),
                AppEvent::SubagentToolResult {
                    index,
                    tool_call_id,
                    result,
                    success,
                } => {
                    app.handle_subagent_tool_result(index, tool_call_id, result, success);
                }
                AppEvent::MemoryStatus { disabled, reason } => {
                    if disabled {
                        app.memory_disabled_reason = Some(reason);
                        app.memory = None;
                        app.memory_session_id = None;
                    } else if let Some(rest) = reason.strip_prefix("session:")
                        && let Ok(id) = rest.parse::<i64>()
                    {
                        app.memory_session_id = Some(id);
                    }
                }
                AppEvent::MemoryExtractionDone { message } => {
                    app.messages.push(app::ChatEntry::System(message));
                    app.warm_prefix();
                }
                AppEvent::Source { name, note } => app.source_note(&name, note),
                AppEvent::MemoryCheckpointDone { result } => {
                    app.on_memory_checkpoint(result);
                }
                AppEvent::BackgroundTaskDone {
                    label,
                    result,
                    success,
                } => {
                    app.background_done(&label, result, success);
                }
                AppEvent::BackgroundTaskOutput { label, chunk } => {
                    app.background_output(&label, chunk);
                }
            }
            app.on_idle();
            batch += 1;
            if batch < 512 && !app.should_quit {
                pending = event_rx.try_recv().ok();
            }
        }

        if app.should_quit {
            app.save_chat_on_quit();
            app.auto_shutdown();
            break;
        }
        if event_rx.is_empty() {
            app.maybe_idle_compact();
            app.maybe_settle_thinking();
            app.maybe_memory_checkpoint();
        }
        app.keep_bounded();
        app.save_chat();
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    // /exit or /quit: this session's memories are extracted by a detached
    // process (a model call, so it can take a while), not while you wait.
    if !app.exit_extract.is_empty() {
        let job = background_extract::Job {
            sessions: std::mem::take(&mut app.exit_extract),
            server: Some(app.active_server_name.clone()),
            model: Some(app.active_model.clone()),
        };
        match background_extract::spawn(&job, &project_dir) {
            Ok(log) => println!(
                "Saving memories from this session in the background (log: {}).",
                log.display()
            ),
            Err(e) => println!(
                "Could not start the memory extraction ({e}); the next start in this \
                 folder picks the session up."
            ),
        }
    }

    Ok(())
}
