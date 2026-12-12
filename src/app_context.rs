//! App side of context management: auto/idle/manual compaction, cache
//! warming, and the /context report. Pure logic lives in `crate::compact`.

use std::time::Instant;

use tokio::sync::{mpsc, watch};

use crate::api::client::{ApiClient, StreamEvent};
use crate::api::context::{grouped, short};
use crate::api::types::{ChatRequest, Message, ToolDefinition, Usage};
use crate::app::{App, ChatEntry, Tint};
use crate::compact;
use crate::event::AppEvent;

/// What a warm-up request prefilled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmKind {
    /// The whole conversation (after compaction).
    Conversation,
    /// Leading system messages + tools (session start, /clear).
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactReason {
    Manual,
    Threshold,
    Idle,
}

impl CompactReason {
    fn label(self) -> &'static str {
        match self {
            CompactReason::Manual => "manual",
            CompactReason::Threshold => "threshold",
            CompactReason::Idle => "idle",
        }
    }
}

/// A compaction in flight.
pub struct Compaction {
    task: tokio::task::JoinHandle<()>,
    id: u64,
    reason: CompactReason,
    during_tool_wait: bool,
    /// Send the pending request (user message / tool results) once done.
    resume: bool,
    warm_after: bool,
    pub started: Instant,
    pub progress: watch::Receiver<SummaryProgress>,
    before_tokens: u64,
    snapshot: Vec<Message>,
    cut: usize,
}

impl Drop for Compaction {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy, Debug)]
pub enum SummaryProgress {
    Waiting,
    Reading(crate::api::types::PromptProgress),
    Reasoning(usize),
    Writing(usize),
}

/// Outcome of the summary request.
#[derive(Debug)]
pub struct CompactOutcome {
    pub result: Result<String, String>,
    pub usage: Option<Usage>,
}

impl App {
    /// Level for the next request: `ultrathink` turns win over the setting.
    pub fn effective_thinking(&self) -> crate::thinking::Level {
        if self.turn_ultrathink {
            crate::thinking::Level::Max
        } else {
            self.thinking_level
        }
    }

    /// End an open reasoning block in the streaming buffer.
    pub(crate) fn close_reasoning(&mut self) {
        if self.reasoning_open {
            self.streaming_buffer.push_str("</think>");
            self.reasoning_open = false;
        }
    }

    fn thinking_status(&self) -> String {
        let budget = self.thinking_budget.map_or("no budget".to_string(), |b| {
            format!("budget {} tokens", grouped(b.into()))
        });
        let default_note = if self.thinking_level == crate::thinking::Level::Default {
            " (server/model decides)"
        } else {
            ""
        };
        format!(
            "Thinking: {}{default_note} · {budget}",
            self.thinking_level.name()
        )
    }

    pub fn set_thinking_level(&mut self, level: crate::thinking::Level) {
        if level == self.thinking_level {
            self.messages
                .push(ChatEntry::System(self.thinking_status()));
            return;
        }
        self.thinking_level = level;
        let mut text = self.thinking_status();
        let tokens = self.estimate_prompt_tokens();
        if self.context_used.is_some() && tokens > 4000 {
            text.push_str(&format!(
                ". The level is part of the rendered prompt: the next request re-reads \
                 ≈{} tokens once instead of using the cache.",
                short(tokens)
            ));
        }
        self.messages.push(ChatEntry::System(text));
        self.warm_prefix();
    }

    pub fn cycle_thinking_level(&mut self) {
        let next = self.thinking_level.next();
        self.set_thinking_level(next);
    }

    /// Shift+→ / Shift+←.
    pub fn step_thinking_level(&mut self, up: bool) {
        self.set_thinking_level(self.thinking_level.step(up));
    }

    pub fn handle_think_command(&mut self, arg: Option<&str>) {
        use crate::thinking::Command;
        match crate::thinking::parse_command(arg) {
            Command::Show => {
                let ultra = if self.turn_ultrathink {
                    "\n  This turn: max (ultrathink)."
                } else {
                    ""
                };
                self.messages.push(ChatEntry::System(format!(
                    "{}{ultra}\n  /think <default|off|low|medium|high|max> — set the level \
                     (sent as reasoning_effort)\n  /think budget <tokens|off> — hard cap on \
                     thinking tokens\n  Shift+→/← raise or lower the level, Alt+T cycles it · put \"ultrathink\" in a \
                     message for one max-effort turn\n  Start-up default: [defaults] \
                     reasoning_effort / reasoning_budget_tokens in config.toml",
                    self.thinking_status()
                )));
            }
            Command::Set(level) => self.set_thinking_level(level),
            Command::Budget(b) => {
                self.thinking_budget = b;
                self.messages
                    .push(ChatEntry::System(self.thinking_status()));
            }
            Command::Invalid(e) => self
                .messages
                .push(ChatEntry::System(format!("/think: {e}"))),
        }
    }

    /// `/system`, `/system show`, `/system reload`.
    pub fn handle_system_command(&mut self, arg: Option<&str>) -> String {
        use crate::system_prompt as sp;
        let config_root =
            dirs::config_dir().unwrap_or_else(|| std::path::PathBuf::from("~/.config"));
        let [project_file, global_file] = sp::candidates(&self.project_dir, &config_root);
        let lookup = format!(
            "Lookup (first found is used, none = no system prompt):\n  1. {}\n  2. {}\n  \
             Placeholders: {{{{cwd}}}} {{{{date}}}} {{{{time}}}} {{{{os}}}} {{{{shell}}}}\n  \
             /system show · /system reload",
            project_file.display(),
            global_file.display(),
        );
        match arg.map(str::trim).filter(|a| !a.is_empty()) {
            None => match &self.system_prompt_path {
                Some(p) => {
                    let tokens = self.conversation.first().map_or(0, compact::est_tokens);
                    format!(
                        "System prompt: {} (≈{} tokens)\n\n{lookup}",
                        p.display(),
                        short(tokens)
                    )
                }
                None => format!("No system prompt (no SYSTEM.md found).\n\n{lookup}"),
            },
            Some("show") => match (&self.system_prompt_path, self.conversation.first()) {
                (Some(_), Some(m)) if m.role == "system" => m.content.clone().unwrap_or_default(),
                _ => "No system prompt (no SYSTEM.md found).".into(),
            },
            Some("reload") => {
                if !self.idle() {
                    return "Busy: wait for the current reply to finish, then /system reload."
                        .into();
                }
                let loaded = sp::load(&self.project_dir, &config_root);
                let new_text = loaded.as_ref().map(|l| l.text.clone()).unwrap_or_default();
                self.system_prompt_path = loaded.map(|l| l.path);
                let changed = match self.conversation.first_mut() {
                    Some(m) if m.role == "system" => {
                        let changed = m.content.as_deref() != Some(new_text.as_str());
                        m.content = Some(new_text);
                        changed
                    }
                    _ => {
                        self.conversation.insert(
                            0,
                            Message {
                                role: "system".into(),
                                content: Some(new_text),
                                tool_calls: None,
                                tool_call_id: None,
                                reasoning_content: None,
                            },
                        );
                        true
                    }
                };
                let state = match &self.system_prompt_path {
                    Some(p) => format!("from {}", p.display()),
                    None => "(none: no SYSTEM.md found)".into(),
                };
                if !changed {
                    format!("System prompt unchanged {state}.")
                } else if compact::head_len(&self.conversation) < self.conversation.len() {
                    format!(
                        "System prompt reloaded {state}. The next request re-reads the whole \
                         conversation (the server's prompt cache starts at the system prompt)."
                    )
                } else {
                    self.warm_prefix();
                    format!("System prompt reloaded {state}.")
                }
            }
            Some(other) => format!("/system: unknown subcommand '{other}' (show|reload)"),
        }
    }

    /// Cap one tool output for the conversation. Over the limit, the head
    /// and tail are kept and the full text is saved under `tool_output_dir`
    /// with instructions for reading the rest.
    pub fn fit_tool_output(&self, text: String, label: &str) -> String {
        let (max_tokens, dir) = self.tool_output_limits();
        fit_output(text, label, max_tokens, dir.as_deref())
    }

    /// (token budget, save directory) for tool outputs; 0 = no cap.
    pub fn tool_output_limits(&self) -> (u64, Option<std::path::PathBuf>) {
        let mut max_tokens = self.config.context.max_tool_output_tokens;
        if max_tokens > 0
            && let Some(t) = self.compact_threshold()
        {
            max_tokens = max_tokens.min((t / 4).max(1000));
        }
        (max_tokens, self.tool_output_dir.clone())
    }

    /// All tool definitions sent with main-conversation requests. The summary
    /// and warm-up requests send the same list so the prompt prefix (tools
    /// are rendered into it) stays byte-identical for the server's cache.
    pub(crate) fn all_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.catalog(crate::app_tools::Scope::Main).request_tools()
    }

    fn tool_defs_est_tokens(&self) -> u64 {
        let defs = self.all_tool_definitions();
        serde_json::to_string(&defs).map_or(0, |s| s.len() as u64 / 4)
    }

    /// Estimated prompt size of the next request: the last real count plus
    /// estimates for messages added since; a full estimate without one.
    pub fn estimate_prompt_tokens(&self) -> u64 {
        match self.context_used {
            Some((used, false)) if self.usage_conv_len <= self.conversation.len() => {
                used + compact::est_tokens_all(&self.conversation[self.usage_conv_len..])
            }
            _ => compact::est_tokens_all(&self.conversation) + self.tool_defs_est_tokens(),
        }
    }

    pub fn compact_threshold(&self) -> Option<u64> {
        self.config
            .context
            .threshold_tokens(self.context_limit.map(|(n, _)| n))
    }

    fn should_auto_compact(&self) -> bool {
        let est = self.estimate_prompt_tokens();
        // If the last compaction could not get below the threshold (huge
        // tail or system prompt), wait until the context has grown by half
        // the kept tail again instead of compacting on every step.
        let grown = self
            .last_compact_after
            .is_none_or(|a| est >= a + self.config.context.keep_recent_tokens / 2);
        self.config.context.auto_compact
            && !self.compacted_since_reply
            && grown
            && self.compact_threshold().is_some_and(|t| est >= t)
            && self.worth_compacting()
    }

    /// Whether an automatic compaction would summarise enough to pay off.
    fn worth_compacting(&self) -> bool {
        let snapshot = compact::complete_prefix(&self.conversation);
        compact::split_point(snapshot, self.config.context.keep_recent_tokens).is_some_and(|cut| {
            compact::summarisable_tokens(snapshot, cut) >= self.config.context.compact_min_tokens
        })
    }

    fn waiting_for_tools(&self) -> bool {
        self.busy()
            && !self.waiting_for_response
            && compact::complete_prefix(&self.conversation).len() < self.conversation.len()
    }

    pub(crate) fn compaction_blocks_input(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|job| !job.during_tool_wait)
    }

    /// Send the next main-conversation request, compacting first when the
    /// context has reached the threshold. Every automatic continuation (user
    /// message, tool results, background results) goes through here.
    pub fn request_next(&mut self) {
        if let Some(job) = &mut self.compaction {
            job.resume = true;
            return;
        }
        if self.should_auto_compact() {
            self.start_compaction(CompactReason::Threshold, None, true);
        } else {
            self.send_next_request();
        }
    }

    fn send_next_request(&mut self) {
        self.inject_scheduled();
        self.inject_steer();
        self.start_streaming();
    }

    /// Start summarising older context. Returns false if there is nothing to
    /// compact (then a `resume` request is sent right away).
    pub fn start_compaction(
        &mut self,
        reason: CompactReason,
        focus: Option<String>,
        resume: bool,
    ) -> bool {
        if self.compaction.is_some() {
            if reason == CompactReason::Manual {
                self.messages.push(ChatEntry::System(
                    "Context compaction is already running.".into(),
                ));
            }
            return false;
        }
        let during_tool_wait = !resume && self.waiting_for_tools();
        if !resume && self.busy() && !during_tool_wait {
            if reason == CompactReason::Manual {
                self.messages.push(ChatEntry::System(
                    "Wait for the model to finish its reply or start a tool, then /compact.".into(),
                ));
            }
            return false;
        }
        let cfg = self.config.context.clone();
        let snapshot = compact::complete_prefix(&self.conversation);
        let Some(cut) = compact::split_point(snapshot, cfg.keep_recent_tokens) else {
            if reason == CompactReason::Manual {
                self.messages.push(ChatEntry::System(
                    "Nothing to compact: the conversation already fits in the kept recent part."
                        .into(),
                ));
            }
            if resume {
                self.send_next_request();
            }
            return false;
        };

        let before = self.estimate_prompt_tokens();
        let why = match (reason, self.compact_threshold()) {
            (CompactReason::Threshold, Some(t)) => {
                format!(
                    " — {} tokens reached the {} threshold",
                    short(before),
                    short(t)
                )
            }
            (CompactReason::Idle, _) => format!(" — idle, {} tokens", short(before)),
            _ => format!(" — {} tokens", short(before)),
        };
        self.messages.push(ChatEntry::System(format!(
            "Compacting context{why}. Summarising {} older messages, keeping {} recent ones \
             (Ctrl+C cancels)…",
            cut - compact::head_len(snapshot),
            self.conversation.len() - cut
        )));

        let mut request = self.build_request(
            compact::summary_request(snapshot, focus.as_deref()),
            Some(cfg.summary_max_tokens),
        );
        request.chat_template_kwargs =
            (!cfg.summary_thinking).then(|| serde_json::json!({ "enable_thinking": false }));
        let client = ApiClient::new(self.api_client.server().clone());
        let tx = self.event_tx.clone();
        self.compact_seq += 1;
        let id = self.compact_seq;
        let (progress_tx, progress) = watch::channel(SummaryProgress::Waiting);
        let task = tokio::spawn(async move {
            let outcome = run_summary(client, request, progress_tx).await;
            let _ = tx.send(AppEvent::CompactDone { id, outcome });
        });
        self.compaction = Some(Compaction {
            task,
            id,
            reason,
            during_tool_wait,
            resume,
            warm_after: reason == CompactReason::Idle
                && cfg.warm_after_idle_compact
                && !self.bg_tasks.has_running_tasks(),
            started: Instant::now(),
            progress,
            before_tokens: before,
            snapshot: snapshot.to_vec(),
            cut,
        });
        true
    }

    pub fn cancel_compaction(&mut self) {
        if let Some(c) = self.compaction.take() {
            // Do not retry automatically until the model has replied again.
            self.compacted_since_reply = true;
            if c.during_tool_wait {
                self.messages.push(ChatEntry::System(
                    "Compaction cancelled; context unchanged.".into(),
                ));
                if c.resume {
                    self.send_next_request();
                }
            } else {
                self.turn_busy = false;
                self.unqueue_input();
                self.messages.push(ChatEntry::System(
                    "Compaction cancelled; context unchanged. The pending request was not sent."
                        .into(),
                ));
            }
        }
    }

    pub fn finish_compaction(&mut self, id: u64, outcome: CompactOutcome) {
        if self.compaction.as_ref().is_none_or(|job| job.id != id) {
            return;
        }
        let job = self.compaction.take().unwrap();
        // No retry loop: the next automatic attempt waits for a model reply.
        self.compacted_since_reply = true;
        let applied = self.apply_compaction(&job, outcome);
        if job.resume {
            self.send_next_request();
        } else if applied && job.warm_after {
            self.warm_cache();
        }
    }

    fn apply_compaction(&mut self, job: &Compaction, outcome: CompactOutcome) -> bool {
        let secs = job.started.elapsed().as_secs_f64();

        let summary = match outcome.result {
            Ok(text) => compact::clean_summary(&text),
            Err(e) => {
                self.messages.push(ChatEntry::System(format!(
                    "Compaction failed: {e}. Context unchanged."
                )));
                return false;
            }
        };
        if summary.is_empty() || !self.conversation.starts_with(&job.snapshot) {
            let why = if summary.is_empty() {
                "the model returned no summary text"
            } else {
                "the conversation changed meanwhile"
            };
            self.messages.push(ChatEntry::System(format!(
                "Compaction discarded: {why}. Context unchanged."
            )));
            return false;
        }

        self.last_summary = Some(summary.clone());
        let todo = self.todo_summary();
        let kept = self.conversation.len() - job.cut;
        self.conversation =
            compact::compacted(&self.conversation, job.cut, &summary, todo.as_deref());
        // Real numbers come back with the next reply; estimate until then.
        self.context_used = None;
        self.usage_conv_len = 0;
        let after = self.estimate_prompt_tokens();
        let summary_msg = &self.conversation[compact::head_len(&self.conversation)];
        let summary_tokens = outcome.usage.map_or_else(
            || compact::est_tokens(summary_msg),
            |u| u64::from(u.completion_tokens),
        );
        self.last_compact_after = Some(after);
        self.messages.push(ChatEntry::System(format!(
            "Context compacted ({}): ≈{} → ≈{} tokens in {secs:.0}s; summary {} tokens, {kept} \
             recent messages kept verbatim. /context shows the breakdown, /context summary the text.",
            job.reason.label(),
            short(job.before_tokens),
            short(after),
            short(summary_tokens),
        )));

        true
    }

    /// Current todo list as text for the summary message (it lives outside
    /// the conversation, so the model would otherwise lose sight of it).
    fn todo_summary(&self) -> Option<String> {
        if self.todo_items.is_empty() {
            return None;
        }
        let mut s = String::from("Current todo list:\n");
        for t in &self.todo_items {
            s.push_str(if t.done { "- [x] " } else { "- [ ] " });
            s.push_str(&t.text);
            s.push('\n');
        }
        Some(s)
    }

    /// Prefill the compacted context once (1 output token) so the prompt
    /// cache holds it and the user's next turn does not pay for it.
    /// The request every call for this conversation is built from. All that
    /// is rendered into the prompt (model, tools, reasoning effort) comes from
    /// here, so warm-ups and summaries share their prefix with normal turns
    /// and the server's prompt cache can be reused.
    pub(crate) fn build_request(
        &self,
        messages: Vec<Message>,
        max_tokens: Option<u32>,
    ) -> ChatRequest {
        let tools = self.all_tool_definitions();
        ChatRequest {
            model: self.active_model.clone(),
            messages,
            stream: true,
            tools: (!tools.is_empty()).then_some(tools),
            think: true,
            max_tokens,
            chat_template_kwargs: None,
            reasoning_effort: self.effective_thinking().wire().map(str::to_string),
            reasoning_budget_tokens: self.thinking_budget,
        }
    }

    /// After a compaction: prefill the whole (new, shorter) conversation.
    fn warm_cache(&mut self) {
        let request = self.build_request(self.conversation.clone(), Some(1));
        self.send_warm_up(request, WarmKind::Conversation);
    }

    /// Prefill what every conversation starts with: the leading system
    /// messages and the tool list. The server keeps a saved point there, so
    /// the first reply of a session (or after /clear) reads only the new
    /// message. Runs only when the conversation has no turns yet.
    pub fn warm_prefix(&mut self) {
        let head = compact::head_len(&self.conversation);
        if self.warming {
            // The prefix may have changed (e.g. Alt+T cycling): redo it after
            // the one in flight.
            self.warm_again = true;
            return;
        }
        if !self.config.context.warm_on_start
            || !self.idle()
            || head == 0
            || head < self.conversation.len()
        {
            return;
        }
        let request = self.build_request(self.conversation[..head].to_vec(), Some(1));
        self.send_warm_up(request, WarmKind::Prefix);
    }

    fn send_warm_up(&mut self, request: ChatRequest, kind: WarmKind) {
        if tokio::runtime::Handle::try_current().is_err() {
            return; // sync unit tests
        }
        self.warming = true;
        let client = ApiClient::new(self.api_client.server().clone());
        let tx = self.event_tx.clone();
        let started = Instant::now();
        tokio::spawn(async move {
            let (stx, mut srx) = mpsc::unbounded_channel();
            let res = client.chat_stream(request, stx).await;
            let mut prompt = None;
            while let Ok(ev) = srx.try_recv() {
                if let StreamEvent::Usage(u) = ev {
                    prompt = Some(u.prompt_tokens);
                }
            }
            let _ = tx.send(AppEvent::CacheWarmed {
                kind,
                secs: started.elapsed().as_secs_f64(),
                prompt_tokens: prompt,
                error: res.err().map(|e| e.to_string()),
            });
        });
    }

    pub fn on_cache_warmed(
        &mut self,
        kind: WarmKind,
        secs: f64,
        prompt_tokens: Option<u32>,
        error: Option<String>,
    ) {
        self.warming = false;
        if std::mem::take(&mut self.warm_again) {
            self.warm_prefix();
        }
        let text = match (kind, error, prompt_tokens) {
            (_, Some(e), _) => format!("Prompt cache warm-up failed: {e}"),
            (WarmKind::Conversation, None, Some(n)) => {
                format!("Prompt cache warmed: {n} tokens prefilled in {secs:.0}s.")
            }
            (WarmKind::Conversation, None, None) => format!("Prompt cache warmed in {secs:.0}s."),
            // Already cached (e.g. after /clear): nothing worth saying.
            (WarmKind::Prefix, None, _) if secs < 2.0 => return,
            (WarmKind::Prefix, None, n) => format!(
                "Prompt cache warmed: system prompt + tools{} in {secs:.0}s; the first reply \
                 only reads your message.",
                n.map(|n| format!(" ({} tokens)", short(u64::from(n))))
                    .unwrap_or_default()
            ),
        };
        self.messages.push(ChatEntry::System(text));
    }

    /// Called periodically; compacts when the session has been idle long enough.
    pub fn maybe_idle_compact(&mut self) {
        if self.compaction.is_some() {
            return;
        }
        let detached_tools = !self.busy() && self.bg_tasks.has_running_tasks();
        let foreground_tools = self.waiting_for_tools()
            && self.pending_permission.is_none()
            && self.subagents_pending == 0;
        if (foreground_tools || detached_tools) && self.should_auto_compact() {
            self.start_compaction(CompactReason::Threshold, None, false);
            return;
        }

        let cfg = &self.config.context;
        if cfg.idle_compact_secs == 0
            || self.compacted_since_reply
            || self.busy()
            || self.last_activity.elapsed().as_secs() < cfg.idle_compact_secs
            || self.estimate_prompt_tokens() < cfg.idle_compact_min_tokens
            || !self.worth_compacting()
        {
            return;
        }
        self.start_compaction(CompactReason::Idle, None, false);
    }

    /// /context: Claude Code-style breakdown with a 10×20 grid (one cell =
    /// 0.5% of the window). Categories are estimated (chars/4) and scaled so
    /// they add up to the server's real prompt count when there is one.
    pub fn context_report(&self) -> Vec<Vec<(String, Tint)>> {
        let conv = &self.conversation;
        let head = compact::head_len(conv);
        let mut cats: Vec<(&str, Tint, u64)> = vec![
            (
                "System prompt",
                Tint::Accent,
                conv.first().map_or(0, compact::est_tokens),
            ),
            (
                "Project rules",
                Tint::Thinking,
                compact::est_tokens_all(&conv[head.min(1)..head]),
            ),
            ("Tool definitions", Tint::Tool, self.tool_defs_est_tokens()),
            ("Compacted summary", Tint::Ok, 0),
            ("Recalled memory", Tint::User, 0),
            ("Messages", Tint::Fg, 0),
            ("Tool calls & results", Tint::Denied, 0),
        ];
        for m in &conv[head..] {
            let t = compact::est_tokens(m);
            let idx = if compact::is_summary(m) {
                3
            } else if compact::is_memory_block(m) || m.role == "system" {
                4
            } else if m.role == "tool" || m.tool_calls.is_some() {
                6
            } else {
                5
            };
            cats[idx].2 += t;
        }
        let raw: u64 = cats.iter().map(|c| c.2).sum();
        let (total, exact) = match self.context_used {
            Some((_, false)) => (self.estimate_prompt_tokens(), true),
            _ => (raw, false),
        };
        if raw > 0 && total != raw {
            for c in &mut cats {
                c.2 = c.2 * total / raw;
            }
        }
        let limit = self.context_limit.map(|(n, _)| n);
        let threshold = self.compact_threshold();

        let mut lines: Vec<Vec<(String, Tint)>> = Vec::new();
        let approx = if exact { "" } else { "≈" };
        let title = match limit {
            Some(l) => format!(
                "Context usage — {} · {approx}{} / {} tokens ({:.1}%)",
                self.active_model,
                short(total),
                short(l),
                total as f64 * 100.0 / l as f64
            ),
            None => format!(
                "Context usage — {} · {approx}{} tokens (window size unknown)",
                self.active_model,
                short(total)
            ),
        };
        lines.push(vec![(title, Tint::Fg)]);

        // Grid cells: categories in order, then free space, with the cells
        // past the auto-compact threshold shown as the reserved buffer.
        const CELLS: u64 = 200;
        let mut grid: Vec<(char, Tint)> = Vec::with_capacity(CELLS as usize);
        if let Some(l) = limit.filter(|&l| l > 0) {
            for (_, tint, t) in &cats {
                let n = ((*t as f64 / l as f64) * CELLS as f64).round() as usize;
                let n = if *t > 0 { n.max(1) } else { 0 };
                grid.extend(std::iter::repeat_n(('⛁', *tint), n));
            }
            grid.truncate(CELLS as usize);
            let buffer_from = threshold.map_or(CELLS as usize, |t| {
                ((t as f64 / l as f64) * CELLS as f64).round() as usize
            });
            while grid.len() < CELLS as usize {
                if grid.len() >= buffer_from {
                    grid.push(('⛝', Tint::Border));
                } else {
                    grid.push(('⛶', Tint::Muted));
                }
            }
            for row in grid.chunks(20) {
                let mut spans = vec![("  ".to_string(), Tint::Muted)];
                for (ch, tint) in row {
                    spans.push((format!("{ch} "), *tint));
                }
                lines.push(spans);
            }
        }

        for (name, tint, t) in &cats {
            if *t == 0 {
                continue;
            }
            let pct = limit.map_or(String::new(), |l| {
                format!(" ({:.1}%)", *t as f64 * 100.0 / l as f64)
            });
            lines.push(vec![
                ("  ⛁ ".to_string(), *tint),
                (format!("{name}: {approx}{}{pct}", short(*t)), Tint::Fg),
            ]);
        }
        if let Some(l) = limit {
            let free_to = threshold.unwrap_or(l);
            lines.push(vec![
                ("  ⛶ ".to_string(), Tint::Muted),
                (
                    format!("Free space: {}", short(free_to.saturating_sub(total))),
                    Tint::Fg,
                ),
            ]);
            if let Some(t) = threshold.filter(|&t| t < l) {
                lines.push(vec![
                    ("  ⛝ ".to_string(), Tint::Border),
                    (
                        format!(
                            "Auto-compact buffer: {} (compacts at {})",
                            short(l - t),
                            grouped(t)
                        ),
                        Tint::Fg,
                    ),
                ]);
            }
        }
        let cfg = &self.config.context;
        let mode = match (cfg.auto_compact, threshold) {
            (true, Some(t)) => format!("auto-compact at {} tokens", grouped(t)),
            (true, None) => "auto-compact on, but no threshold (window size unknown)".into(),
            (false, _) => "auto-compact off".into(),
        };
        let idle = if cfg.idle_compact_secs > 0 {
            format!(
                "; idle compaction after {}s above {} tokens",
                cfg.idle_compact_secs,
                grouped(cfg.idle_compact_min_tokens)
            )
        } else {
            String::new()
        };
        lines.push(vec![(
            format!(
                "  {}{mode}{idle}; keeps ≈{} recent tokens. {} messages.{}",
                if exact { "" } else { "Estimated (chars/4). " },
                short(cfg.keep_recent_tokens),
                conv.len(),
                if self.compaction.is_some() {
                    " Compaction running."
                } else {
                    ""
                }
            ),
            Tint::Muted,
        )]);
        lines
    }
}

/// Cap one tool output for the conversation. Over the limit, the head and
/// tail are kept and the full text is saved under `dir` with instructions
/// for reading the rest.
pub fn fit_output(
    text: String,
    label: &str,
    max_tokens: u64,
    dir: Option<&std::path::Path>,
) -> String {
    if max_tokens == 0 {
        return text;
    }
    let budget = compact::char_budget(&text, max_tokens);
    let (out, info) = compact::cap_output(&text, budget);
    let Some((lines, chars, total)) = info else {
        return text;
    };
    let saved = dir.and_then(|dir| {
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
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let path = dir.join(format!("{stamp}-{safe}.txt"));
        std::fs::create_dir_all(dir).ok()?;
        std::fs::write(&path, &text).ok()?;
        prune_dir(dir, 200);
        Some(path)
    });
    let how = match saved {
        Some(p) => {
            let p = p.display();
            format!(
                "Full output ({total} lines) saved to {p}. To see more, run e.g. \
                 `sed -n '100,200p' {p}`, `grep -n PATTERN {p}` or `tail -n 50 {p}`; \
                 prefer filtering over printing it whole."
            )
        }
        None => "The full output was not saved; re-run the command with a filter \
                 (grep, head, tail, sed -n) to see other parts."
            .to_string(),
    };
    out.replace(
        "{MARKER}",
        &format!(
            "\n[... chatus: {lines} lines ({chars} chars) omitted here to save context. \
             {how}]\n"
        ),
    )
}

/// Keep only the newest `keep` files in `dir`.
fn prune_dir(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, p) in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(p);
    }
}

/// Run the summary request and collect its text.
async fn run_summary(
    client: ApiClient,
    request: ChatRequest,
    progress: watch::Sender<SummaryProgress>,
) -> CompactOutcome {
    let (stx, mut srx) = mpsc::unbounded_channel();
    let collect = async {
        let mut text = String::new();
        let mut usage = None;
        let mut reasoning_bytes = 0;
        while let Some(ev) = srx.recv().await {
            match ev {
                StreamEvent::Token(t) => {
                    text.push_str(&t);
                    progress.send_replace(SummaryProgress::Writing(text.len()));
                }
                StreamEvent::Reasoning(t) => {
                    reasoning_bytes += t.len();
                    progress.send_replace(SummaryProgress::Reasoning(reasoning_bytes));
                }
                StreamEvent::PromptProgress(pp) => {
                    progress.send_replace(SummaryProgress::Reading(pp));
                }
                StreamEvent::Usage(u) => usage = Some(u),
                StreamEvent::ToolCallDelta(_) | StreamEvent::Done => {}
            }
        }
        (text, usage)
    };
    // Joined, not spawned, so that cancelling also stops the server.
    let (sent, (text, usage)) = tokio::join!(client.chat_stream(request, stx), collect);
    let result = sent.map(|()| text).map_err(|e| e.to_string());
    CompactOutcome { result, usage }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    fn app_with(cfg: impl FnOnce(&mut AppConfig)) -> App {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = AppConfig::default();
        cfg(&mut config);
        App::new(config, McpConfig::default(), tx, None).unwrap()
    }

    fn push(app: &mut App, role: &str, chars: usize) {
        app.conversation.push(Message {
            role: role.into(),
            content: Some("x".repeat(chars)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
    }

    /// Long conversation: 10 turns of ~1000 tokens each.
    fn long_app() -> App {
        let mut app = app_with(|c| {
            c.context.compact_at_tokens = 5000;
            c.context.keep_recent_tokens = 2500;
            c.context.compact_min_tokens = 4000;
        });
        app.context_limit = Some((262_144, "/models"));
        for _ in 0..5 {
            push(&mut app, "user", 4000);
            push(&mut app, "assistant", 4000);
        }
        app
    }

    fn app_waiting_for_tool() -> App {
        use crate::api::types::{FunctionCall, ToolCall};

        let mut app = long_app();
        push(&mut app, "assistant", 0);
        app.conversation.last_mut().unwrap().tool_calls = Some(vec![ToolCall {
            id: "call-1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: "{}".into(),
            },
        }]);
        app.turn_busy = true;
        app
    }

    fn finish_summary(app: &mut App, result: Result<&str, &str>) {
        app.finish_compaction(
            app.compact_seq,
            CompactOutcome {
                result: result.map(str::to_owned).map_err(str::to_owned),
                usage: None,
            },
        );
    }

    #[test]
    fn huge_tool_output_is_capped_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(|c| c.context.max_tool_output_tokens = 1000);
        app.tool_output_dir = Some(dir.path().join("out"));
        let big: String = (1..=20_000).map(|i| format!("row {i}\n")).collect();
        let out = app.fit_tool_output(big.clone(), "call_1");
        assert!(out.len() < 3500, "{} chars", out.len());
        assert!(out.starts_with("row 1\n") && out.ends_with("row 20000\n"));
        assert!(out.contains("lines") && out.contains("sed -n"));
        let files: Vec<_> = std::fs::read_dir(dir.path().join("out")).unwrap().collect();
        assert_eq!(files.len(), 1);
        let saved = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(saved, big);
        // Small outputs untouched; without a dir nothing is written.
        assert_eq!(app.fit_tool_output("ok".into(), "c"), "ok");
        app.tool_output_dir = None;
        assert!(app.fit_tool_output(big, "c").contains("not saved"));
    }

    #[test]
    fn tool_output_cap_follows_threshold() {
        let mut app = app_with(|c| {
            c.context.max_tool_output_tokens = 12_000;
            c.context.compact_at_tokens = 8_000; // quarter = 2000 tokens
        });
        app.context_limit = Some((262_144, "/models"));
        let out = app.fit_tool_output("y\n".repeat(20_000), "c");
        // ~2000 tokens of 3.5-byte text plus the marker.
        assert!(out.len() < 7000 + 600, "{}", out.len());
        assert!(compact::est_text_tokens(&out) < 2200);
    }

    #[test]
    fn threshold_from_config() {
        let mut c = crate::config::settings::ContextConfig::default();
        assert_eq!(c.threshold_tokens(None), None);
        assert_eq!(c.threshold_tokens(Some(100_000)), Some(80_000));
        c.compact_at_tokens = 64_000;
        assert_eq!(c.threshold_tokens(Some(262_144)), Some(64_000));
        assert_eq!(c.threshold_tokens(Some(32_768)), Some(32_768));
    }

    #[test]
    fn auto_compact_trigger_and_guards() {
        let mut app = long_app();
        assert!(app.estimate_prompt_tokens() > 5000);
        assert!(app.should_auto_compact());
        app.compacted_since_reply = true;
        assert!(!app.should_auto_compact(), "never twice without a reply");
        app.compacted_since_reply = false;
        app.last_compact_after = Some(app.estimate_prompt_tokens());
        assert!(
            !app.should_auto_compact(),
            "last compaction ineffective: wait for growth"
        );
        app.config.context.auto_compact = false;
        app.last_compact_after = None;
        assert!(!app.should_auto_compact());
    }

    #[test]
    fn small_gain_is_not_auto_compacted() {
        let mut app = long_app();
        app.config.context.compact_min_tokens = 50_000;
        assert!(!app.should_auto_compact());
        app.config.context.idle_compact_secs = 1;
        app.last_activity = Instant::now() - std::time::Duration::from_secs(5);
        app.maybe_idle_compact(); // needs no runtime: returns before spawning
        assert!(app.compaction.is_none());
    }

    #[test]
    fn estimate_uses_real_count_plus_new_messages() {
        let mut app = long_app();
        app.context_used = Some((20_000, false));
        app.usage_conv_len = app.conversation.len();
        push(&mut app, "tool", 4000); // 4000/3.5 + 4 overhead = 1147
        assert_eq!(app.estimate_prompt_tokens(), 21_147);
    }

    #[tokio::test]
    async fn finish_applies_summary_and_keeps_tail() {
        let mut app = long_app();
        app.todo_items.push(crate::app::TodoItem {
            text: "write tests".into(),
            done: false,
        });
        let head = compact::head_len(&app.conversation);
        let last = app.conversation.last().unwrap().content.clone();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        finish_summary(&mut app, Ok("<think>plan</think>THE SUMMARY"));
        assert!(app.compaction.is_none());
        let s = app.conversation[head].content.as_deref().unwrap();
        assert!(s.contains("THE SUMMARY") && !s.contains("plan"));
        assert!(s.contains("- [ ] write tests"));
        assert_eq!(app.conversation.last().unwrap().content, last);
        assert!(app.conversation.len() < head + 10);
        assert!(app.compacted_since_reply);
        assert!(app.estimate_prompt_tokens() < 5000);
    }

    #[tokio::test]
    async fn failed_or_empty_summary_leaves_context() {
        let mut app = long_app();
        let before = app.conversation.len();
        for result in [Err("boom"), Ok("<think>only thoughts</think>")] {
            app.compacted_since_reply = false;
            assert!(app.start_compaction(CompactReason::Manual, None, false));
            finish_summary(&mut app, result);
            assert_eq!(app.conversation.len(), before);
        }
    }

    #[tokio::test]
    async fn cancel_keeps_context() {
        let mut app = long_app();
        let before = app.conversation.len();
        assert!(app.start_compaction(CompactReason::Threshold, None, true));
        app.cancel_compaction();
        assert!(app.compaction.is_none());
        // A late result is ignored.
        finish_summary(&mut app, Ok("late"));
        assert_eq!(app.conversation.len(), before);
    }

    #[tokio::test]
    async fn submit_is_held_while_compacting() {
        let mut app = long_app();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        let before = app.conversation.len();
        app.input_buffer = "next question".into();
        app.submit_message();
        assert_eq!(app.conversation.len(), before);
        assert_eq!(app.input_buffer, "next question");
    }

    #[tokio::test]
    async fn manual_compaction_can_finish_before_the_tool() {
        let mut app = app_waiting_for_tool();
        let tool_call = app.conversation.last().unwrap().clone();
        app.set_input("/compact focus on tests".into());
        app.submit_message();
        let job = app.compaction.as_ref().unwrap();
        assert!(job.during_tool_wait);
        assert!(!job.snapshot.contains(&tool_call));

        finish_summary(&mut app, Ok("summary"));
        assert_eq!(app.last_summary.as_deref(), Some("summary"));
        assert_eq!(app.conversation.last(), Some(&tool_call));
        assert!(app.busy());
        assert!(!app.waiting_for_response);

        app.handle_tool_result("call-1".into(), "done".into(), true);
        assert!(app.waiting_for_response);
        assert_eq!(app.conversation[app.conversation.len() - 2], tool_call);
        assert_eq!(
            app.conversation.last().unwrap().tool_call_id.as_deref(),
            Some("call-1")
        );
    }

    #[tokio::test]
    async fn threshold_compaction_keeps_a_tool_result_that_arrives_first() {
        let mut app = app_waiting_for_tool();
        app.maybe_idle_compact();
        assert_eq!(
            app.compaction.as_ref().unwrap().reason,
            CompactReason::Threshold
        );
        app.set_input("use this output".into());
        app.send_now();
        app.handle_tool_result("call-1".into(), "done".into(), true);
        assert!(!app.waiting_for_response);
        let tool_round = app.conversation[app.conversation.len() - 2..].to_vec();

        finish_summary(&mut app, Ok("summary"));
        assert!(app.waiting_for_response);
        assert_eq!(app.turn_tasks.len(), 1);
        let n = app.conversation.len();
        assert_eq!(app.conversation[n - 3..n - 1], tool_round);
        assert_eq!(
            app.conversation[n - 1].content.as_deref(),
            Some("use this output")
        );
    }

    #[tokio::test]
    async fn tool_continuation_runs_after_overlap_fails_or_is_cancelled() {
        for cancel in [false, true] {
            let mut app = app_waiting_for_tool();
            assert!(app.start_compaction(CompactReason::Manual, None, false));
            app.handle_tool_result("call-1".into(), "done".into(), true);
            let conversation = app.conversation.clone();

            if cancel {
                app.cancel_compaction();
                finish_summary(&mut app, Ok("late summary"));
            } else {
                finish_summary(&mut app, Err("failed"));
            }
            assert!(app.waiting_for_response);
            assert_eq!(app.turn_tasks.len(), 1);
            assert_eq!(app.conversation, conversation);
        }
    }

    #[tokio::test]
    async fn stopping_the_turn_invalidates_the_old_summary() {
        let mut app = app_waiting_for_tool();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        let old_id = app.compact_seq;
        app.stop_turn();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        app.finish_compaction(
            old_id,
            CompactOutcome {
                result: Ok("stale".into()),
                usage: None,
            },
        );
        assert!(app.compaction.is_some());
        assert!(app.last_summary.is_none());
        finish_summary(&mut app, Ok("current"));
        assert_eq!(app.last_summary.as_deref(), Some("current"));
    }

    #[tokio::test]
    async fn compaction_waits_for_generation_and_still_checks_the_post_tool_threshold() {
        let mut app = app_waiting_for_tool();
        app.waiting_for_response = true;
        assert!(!app.start_compaction(CompactReason::Manual, None, false));
        app.maybe_idle_compact();
        assert!(app.compaction.is_none());

        app.waiting_for_response = false;
        let before = app.estimate_prompt_tokens();
        app.config.context.compact_at_tokens = before + 100;
        app.maybe_idle_compact();
        assert!(app.compaction.is_none());

        app.handle_tool_result("call-1".into(), "x".repeat(1500), true);
        let job = app.compaction.as_ref().unwrap();
        assert!(job.resume);
        assert!(!job.during_tool_wait);
        assert_eq!(job.snapshot, app.conversation);
    }

    #[test]
    fn context_report_lists_categories() {
        let mut app = long_app();
        app.context_used = Some((12_000, false));
        app.usage_conv_len = app.conversation.len();
        let text: String = app
            .context_report()
            .iter()
            .map(|row| row.iter().map(|(t, _)| t.as_str()).collect::<String>() + "\n")
            .collect();
        assert!(text.contains("12.0k / 262k"), "{text}");
        assert!(
            text.contains("System prompt") && text.contains("Messages"),
            "{text}"
        );
        assert!(text.contains("Auto-compact buffer"), "{text}");
        assert!(text.contains("auto-compact at 5,000 tokens"), "{text}");
        assert!(
            text.matches('⛁').count() + text.matches('⛶').count() + text.matches('⛝').count()
                >= 200
        );
    }

    #[test]
    fn system_reload_fills_and_empties_the_first_slot() {
        let global = dirs::config_dir().map(|d| d.join("chatus").join("SYSTEM.md"));
        if global.as_ref().is_some_and(|g| g.exists()) {
            return; // a real global SYSTEM.md would change the expectations
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app_with(|_| {});
        app.project_dir = tmp.path().to_path_buf();
        app.conversation.clear();
        app.system_prompt_path = None;
        // Slot 0 (empty: no SYSTEM.md) and a project rule (CLAUDE.md).
        push(&mut app, "system", 0);
        app.conversation[0].content = Some(String::new());
        push(&mut app, "system", 10);
        let rule = app.conversation[1].content.clone();

        let file = tmp.path().join("SYSTEM.md");
        std::fs::write(&file, "v1 in {{cwd}}").unwrap();
        app.handle_system_command(Some("reload"));
        assert_eq!(app.system_prompt_path.as_deref(), Some(file.as_path()));
        assert_eq!(app.conversation.len(), 2);
        assert_eq!(
            app.conversation[0].content.as_deref(),
            Some(format!("v1 in {}", tmp.path().display()).as_str())
        );

        std::fs::write(&file, "v2").unwrap();
        app.handle_system_command(Some("reload"));
        assert_eq!(app.conversation[0].content.as_deref(), Some("v2"));
        assert!(
            app.handle_system_command(Some("reload"))
                .contains("unchanged")
        );

        std::fs::remove_file(&file).unwrap();
        app.handle_system_command(Some("reload"));
        assert!(app.system_prompt_path.is_none());
        assert_eq!(app.conversation.len(), 2, "the slot stays, emptied");
        assert_eq!(app.conversation[0].content.as_deref(), Some(""));
        assert_eq!(app.conversation[1].content, rule, "rule message kept");
        assert!(
            app.handle_system_command(Some("show"))
                .starts_with("No system prompt")
        );
    }

    #[test]
    fn warm_up_request_is_a_prefix_of_the_first_turn() {
        let mut app = app_with(|_| {});
        let head = compact::head_len(&app.conversation);
        assert!(head >= 1, "slot 0 is always a system message");
        let warm = app.build_request(app.conversation[..head].to_vec(), Some(1));
        push(&mut app, "user", 20);
        let turn = app.build_request(app.conversation.clone(), None);
        let ser = |r: &ChatRequest| {
            (
                serde_json::to_string(&r.tools).unwrap(),
                r.model.clone(),
                r.reasoning_effort.clone(),
                r.chat_template_kwargs.clone(),
            )
        };
        assert_eq!(
            ser(&warm),
            ser(&turn),
            "everything rendered into the prompt matches"
        );
        let w = serde_json::to_value(&warm.messages).unwrap();
        let t = serde_json::to_value(&turn.messages[..head]).unwrap();
        assert_eq!(w, t, "warm-up messages are the turn's leading messages");
        assert_eq!(turn.messages[head].role, "user");
    }
}
