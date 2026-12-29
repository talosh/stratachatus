//! App side of context management: auto/idle/manual compaction, cache
//! warming, and the /context report. Pure logic lives in `crate::compact`.

use std::time::Instant;

use tokio::sync::{mpsc, watch};

use crate::api::client::{ApiClient, StreamEvent};
use crate::api::context::{grouped, short};
use crate::api::types::{ChatRequest, Message, ToolDefinition, Usage};
use crate::app::{App, ChatEntry, Tint};
use crate::compact;
use crate::compression_ledger::Ticket;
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

/// Saved alongside the conversation, including the original tool payloads.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Segment {
    start: usize,
    source: Vec<Message>,
    summary: String,
}

/// A compaction in flight.
pub struct Compaction {
    task: tokio::task::JoinHandle<()>,
    id: u64,
    reason: CompactReason,
    during_tool_wait: bool,
    /// Send the pending request (user message / tool results) once done.
    resume: bool,
    ticket: Option<Ticket>,
    source_ids: Vec<u64>,
    source_hash: String,
    revision: u64,
    outcome: tokio::sync::oneshot::Receiver<CompactOutcome>,
    pub started: Instant,
    pub progress: watch::Receiver<SummaryProgress>,
    before_tokens: u64,
    snapshot: Vec<Message>,
    /// The request was shortened to fit the window (see `fit_summary_request`).
    fitted: bool,
    /// Estimated tokens of the summary instruction.
    instruction_tokens: u64,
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

/// Trimming thoughts takes the place of a summary only when it brings the
/// prompt down to this share of the threshold. Stopping just under it would
/// trim again every step or two, and each trim makes the server read again.
const TRIM_LOW_WATER_PCT: u64 = 85;

/// Lengths the tool outputs of the recent messages are cut to, in turn, when
/// nothing else makes the next request fit.
const RECENT_OUTPUT_CAPS: [u64; 2] = [2_000, 500];

/// Idle work starts during a tool call only once it has run this long.
const TOOL_WAIT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The last summary that staged a segment or compacted the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastCompression {
    /// An idle segment (staged), else full compaction (applied).
    pub segment: bool,
    /// Estimated tokens: the segment's source and its summary, or the whole
    /// prompt before and after full compaction.
    pub before: u64,
    pub after: u64,
    pub secs: u64,
}

/// What the header shows about compression.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CompressionStatus {
    pub auto: bool,
    /// Idle work starts above this; full compaction at `full_at`.
    pub idle_at: Option<u64>,
    pub full_at: Option<u64>,
    /// Running now: "compressing segment 7", "full compaction", ...
    pub activity: Option<String>,
    /// Above the idle threshold, but idle work waits until the server has
    /// read this context (a reply or a warm-up).
    pub waits_for_reply: bool,
    pub staged: usize,
    pub staged_savings: u64,
    pub recovered: u64,
    pub last: Option<LastCompression>,
}

/// Outcome of the summary request.
#[derive(Debug)]
pub struct CompactOutcome {
    pub result: Result<String, String>,
    pub usage: Option<Usage>,
    /// The server answered but the summary did not end normally (output
    /// cap, tool call). A link or server error leaves this false.
    pub incomplete: bool,
    /// What was written when the summary reached its output cap.
    pub partial: Option<String>,
}

impl App {
    /// Level for the next request: `ultrathink` turns win over the setting.
    /// A level the model lacks goes as the nearest one it has.
    pub fn effective_thinking(&self) -> crate::thinking::Level {
        let level = if self.turn_ultrathink {
            crate::thinking::Level::Max
        } else {
            self.thinking_level
        };
        crate::thinking::clamp_in(crate::thinking::available().as_ref(), level)
    }

    /// What /v1/models says of the model: the name it runs under and the
    /// levels it thinks at (`[thinking] levels` wins over the server).
    pub fn apply_model_info(&mut self, info: crate::api::context::ModelInfo) {
        use crate::thinking::{Levels, available, set_available};
        if let Some(id) = info.served {
            let was = std::mem::replace(&mut self.active_model, id.clone());
            self.messages.push(ChatEntry::System(format!(
                "The server runs {id}; shown under that name instead of {was} \
                 (the server serves one model and ignores the name it is sent)."
            )));
        }
        let own = &self.config.thinking.levels;
        let levels = if !own.is_empty() {
            Levels::from_words(own, None)
        } else {
            match (info.efforts.as_deref(), info.thinking_off) {
                (Some(words), off) => Levels::from_words(words, off),
                (None, Some(false)) => {
                    Levels::from_words(&["low", "medium", "high", "xhigh"], Some(false))
                }
                (None, _) => None,
            }
        };
        if levels == available() {
            return;
        }
        set_available(levels.clone());
        let Some(l) = levels else { return };
        let mut text = format!("This model thinks at {}", l.names());
        if !l.has(crate::thinking::Level::Off) {
            text.push_str(" (it cannot think not at all)");
        }
        let sent = l.clamp(self.thinking_level);
        if sent != self.thinking_level {
            text.push_str(&format!(
                ". Your level {} is sent as {}",
                self.thinking_level.name(),
                sent.name()
            ));
        }
        text.push('.');
        self.messages.push(ChatEntry::System(text));
    }

    /// A server that refused the thinking level: what to do about it.
    pub(crate) fn effort_refused_hint(&self, error: &str) -> Option<String> {
        let e = error.to_ascii_lowercase();
        if !(e.contains("reasoning effort") || e.contains("reasoning_effort")) {
            return None;
        }
        Some(format!(
            "The server refused the thinking level ({} sent). /think lists the levels; \
             /think default sends none. If the server does not report its levels in \
             /v1/models, name them in {}: [thinking] levels = [\"low\", \
             \"medium\", \"high\"].",
            self.effective_thinking().wire().unwrap_or("nothing"),
            crate::config::shown("config.toml")
        ))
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
            " (server/model decides)".to_string()
        } else {
            String::new()
        };
        let model_note = crate::thinking::available().map_or(String::new(), |l| {
            let sent = l.clamp(self.thinking_level);
            let sent = if sent == self.thinking_level {
                String::new()
            } else {
                format!(", sent as {}", sent.name())
            };
            format!(" · this model: {}{sent}", l.names())
        });
        let t = &self.config.thinking;
        let guard = match (t.loop_guard, t.max_chars) {
            (false, 0) => "no loop guard".to_string(),
            (true, 0) => "loops are cut".to_string(),
            (repeats, max) => format!(
                "{}cut past {} characters",
                if repeats {
                    "loops and thinking "
                } else {
                    "thinking "
                },
                grouped(max as u64)
            ),
        };
        format!(
            "Thinking: {}{default_note}{model_note} · {budget} · {guard}",
            self.thinking_level.name()
        )
    }

    pub fn set_thinking_level(&mut self, level: crate::thinking::Level) {
        if let Some(l) = crate::thinking::available()
            && !l.has(level)
        {
            let near = l.clamp(level);
            self.messages.push(ChatEntry::System(format!(
                "This model has no {} level ({}): {} instead.",
                level.name(),
                l.names(),
                near.name()
            )));
            return self.set_thinking_level(near);
        }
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
        let levels = crate::thinking::available();
        let next = crate::thinking::next_in(levels.as_ref(), self.thinking_level);
        self.set_thinking_level(next);
    }

    /// Shift+→ / Shift+←.
    pub fn step_thinking_level(&mut self, up: bool) {
        let levels = crate::thinking::available();
        let next = crate::thinking::step_in(levels.as_ref(), self.thinking_level, up);
        self.set_thinking_level(next);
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
                let choices = crate::thinking::available()
                    .map_or("default|off|low|medium|high|max".to_string(), |l| {
                        format!("default|{}", l.names().replace(", ", "|"))
                    });
                self.messages.push(ChatEntry::System(format!(
                    "{}{ultra}\n  /think <{choices}> — set the level \
                     (sent as reasoning_effort)\n  /think budget <tokens|off> — hard cap on \
                     thinking tokens\n  Shift+→/← raise or lower the level, Alt+T cycles it · put \"ultrathink\" in a \
                     message for one max-effort turn\n  Start-up default: [defaults] \
                     reasoning_effort / reasoning_budget_tokens in {}",
                    self.thinking_status(),
                    crate::config::shown("config.toml")
                )));
            }
            Command::Set(level) => self.set_thinking_level(level),
            Command::Budget(b) => {
                self.thinking_budget = b;
                self.messages
                    .push(ChatEntry::System(self.thinking_status()));
            }
            Command::Invalid(e) => self.messages.push(ChatEntry::System(format!(
                "/think: {e}. {}",
                crate::app_commands::usage("/think")
            ))),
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
                _ => format!("No system prompt (no SYSTEM.md found).\n\n{lookup}"),
            },
            Some("reload") => {
                if !self.idle() {
                    return "Busy: wait for the current reply to finish, then /system reload."
                        .into();
                }
                let loaded = sp::load(&self.project_dir, &config_root);
                let new_text = loaded.as_ref().map(|l| l.text.clone()).unwrap_or_default();
                self.system_prompt_path = loaded.map(|l| l.path);
                let changed = match self.conversation.first() {
                    Some(m) if m.role == "system" => self.conversation.set_content(0, new_text),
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
                    let seamless = if crate::api::client::seamless_on() {
                        " The server's compactions of this conversation no longer match either: \
                         it compacts the whole history again, which on a long chat takes a long \
                         time. A new chat avoids that."
                    } else {
                        ""
                    };
                    format!(
                        "System prompt reloaded {state}. The next request re-reads the whole \
                         conversation (the server's prompt cache starts at the system prompt).\
                         {seamless}"
                    )
                } else {
                    self.warm_prefix();
                    format!("System prompt reloaded {state}.")
                }
            }
            Some(other) => crate::app_commands::unknown_sub("/system", other),
        }
    }

    /// Cap one tool output for the conversation. Over the limit, the head
    /// and tail are kept and the full text is saved under `tool_output_dir`
    /// with instructions for reading the rest.
    pub fn fit_tool_output(&self, text: String, label: &str) -> String {
        self.fit_tool_output_for(text, label, None)
    }

    /// `fit_tool_output` for the output of `tool` (its limit in
    /// `[context.tool_output]`, if any). Each output is cut once, before it
    /// is first sent: one that was sent is never shortened, or the server
    /// would read everything after it again.
    pub fn fit_tool_output_for(&self, text: String, label: &str, tool: Option<&str>) -> String {
        let (max_tokens, dir) = self.tool_output_limits_for(tool);
        fit_output(text, label, max_tokens, dir.as_deref())
    }

    /// (token budget, save directory) for tool outputs; 0 = no cap.
    pub fn tool_output_limits(&self) -> (u64, Option<std::path::PathBuf>) {
        self.tool_output_limits_for(None)
    }

    /// The limit of `tool`: its own (`[context.tool_output]`, by its name or
    /// an MCP tool's own name: `watch_list` for `mcp_dzambala_revolutx_watch_list`),
    /// else `max_tool_output_tokens`.
    fn tool_output_limits_for(&self, tool: Option<&str>) -> (u64, Option<std::path::PathBuf>) {
        let own = tool.and_then(|name| {
            let per = &self.config.context.tool_output;
            per.get(name).copied().or_else(|| {
                name.starts_with("mcp_")
                    .then(|| {
                        per.iter()
                            .filter(|(k, _)| name.ends_with(&format!("_{k}")))
                            .max_by_key(|(k, _)| k.len())
                            .map(|(_, v)| *v)
                    })
                    .flatten()
            })
        });
        let mut max_tokens = own.unwrap_or(self.config.context.max_tool_output_tokens);
        if max_tokens > 0
            && let Some(t) = self.compact_threshold_for(false)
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
        self.compact_threshold_for(crate::api::client::server_waits())
    }

    /// `server_waits`: the server compacts this conversation and holds a
    /// request until it has. Our own summary then waits until the prompt no
    /// longer fits, whatever threshold is configured.
    pub(crate) fn compact_threshold_for(&self, server_waits: bool) -> Option<u64> {
        let window = self.context_limit.map(|(n, _)| n);
        let t = self.config.context.threshold_tokens(window)?;
        if server_waits && let Some(w) = window {
            return Some(w.saturating_sub(reply_room(w) + estimate_margin(w)));
        }
        // Whatever is configured, summaries start before a reply stops
        // fitting: from there on old messages are dropped instead.
        Some(window.map_or(t, |w| {
            let fits = w.saturating_sub(reply_room(w) + estimate_margin(w));
            t.min(fits.saturating_sub(w / 20))
        }))
    }

    fn over_compact_threshold(&self) -> bool {
        self.config.context.auto_compact
            && self
                .compact_threshold()
                .is_some_and(|t| self.estimate_prompt_tokens() >= t)
    }

    fn should_auto_compact(&self) -> bool {
        self.over_compact_threshold() && self.history_cut().is_some()
    }

    fn history_cut(&self) -> Option<usize> {
        self.eligibility().iter().rposition(|&e| e).map(|i| i + 1)
    }

    /// Edited messages have new IDs: retire the idle work planned on them.
    /// Not where the server compacts the conversation itself and nothing is
    /// staged here: no idle work is planned then (`maybe_idle_compact`
    /// steps aside), and on a 28,000-message chat this walk held the screen
    /// for ~0.9 s at the end of every turn. Idle work and /compact plan
    /// before they start in any case.
    fn retire_planned(&mut self) {
        if crate::api::client::seamless_on() && self.ledger.staged() == 0 {
            return;
        }
        let eligible = self.eligibility();
        self.ledger.plan(&self.conversation, &eligible);
    }

    fn eligibility(&self) -> Vec<bool> {
        self.ledger.eligible(
            &self.conversation,
            self.config.context.keep_recent_tokens.max(8192),
        )
    }

    /// The largest segment whose request fits the window: it sends the
    /// conversation, the segment again as an excerpt, and room to answer.
    fn segment_room(&self) -> u64 {
        match self.context_limit {
            Some((n, _)) => n.saturating_sub(
                self.estimate_prompt_tokens() + u64::from(compact::SEGMENT_MAX_TOKENS) + 1024,
            ),
            None => 16_384,
        }
    }

    fn waiting_for_tools(&self) -> bool {
        self.busy()
            && !self.waiting_for_response
            && compact::complete_prefix(&self.conversation).len() < self.conversation.len()
    }

    pub(crate) fn idle_compaction(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|job| job.reason == CompactReason::Idle)
    }

    pub(crate) fn compaction_blocks_input(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|job| job.reason != CompactReason::Idle && !job.during_tool_wait)
    }

    /// Send the next main-conversation request, compacting first when the
    /// context has reached the threshold. Every automatic continuation (user
    /// message, tool results, background results) goes through here.
    pub fn request_next(&mut self) {
        self.preempt_maintenance();
        self.inject_events();
        self.inject_scheduled();
        self.push_background_results();
        self.inject_steer();
        // Before the threshold check: what it leaves out does not count.
        self.drop_settled_thinking();
        if let Some(job) = &mut self.compaction {
            job.resume = true;
            return;
        }
        if self.hand_to_server(crate::api::client::server_takes_oversize()) {
            return;
        }
        let mut over = self.over_compact_threshold();
        if over && self.should_auto_compact() && self.activation_suffices() {
            self.activate_staged();
            over = self.over_compact_threshold();
        }
        if over && self.trim_thoughts_for_room() {
            self.send_next_request();
            return;
        }
        // Still `over` after a trim that did not go far enough, even if the
        // prompt is now a little under the threshold.
        if over && self.history_cut().is_some() {
            self.start_compaction(CompactReason::Threshold, None, true);
        } else {
            self.send_next_request();
        }
    }

    /// A server that compacts a conversation of any size (strata's seamless
    /// compaction) owns the history: it knows the conversation by a hash of
    /// its messages, and its compactions apply only while they match. So the
    /// history goes out as it is, whatever its size: nothing is summarised,
    /// dropped or shortened here (thinking, which the hash leaves out, is the
    /// exception). When the server refuses it, the same history is sent again
    /// later (`seamless_refused`). Returns whether it was sent.
    pub(crate) fn hand_to_server(&mut self, takes_oversize: bool) -> bool {
        if !takes_oversize {
            return false;
        }
        if self.fits_window() {
            self.start_streaming();
            return true;
        }
        // Only when the server's own count says so. Without one, all there
        // is is an estimate of the whole local history, which on a seamless
        // server is far larger than what it reads (23M "tokens" for a 50k
        // prompt): the request goes out the same way, without the warning.
        if self.server_counted() {
            self.messages.push(ChatEntry::System(format!(
                "The conversation (≈{} tokens) is larger than the model's context: the server \
                 compacts it first. This can take a few minutes.",
                short(self.estimate_prompt_tokens()),
            )));
        }
        self.start_streaming();
        self.oversize_sent = true;
        true
    }

    /// Send the conversation as it is, after making room if a reply would
    /// not fit: a failed or impossible compaction must not end in a request
    /// the server refuses on every cycle.
    fn send_next_request(&mut self) {
        self.drop_settled_thinking();
        if !self.fits_window() && !self.make_room() {
            self.context_full();
            return;
        }
        self.start_streaming();
    }

    /// Activating staged summaries rewrites old history, so the next request
    /// reads everything after the first of them again. At the hard threshold
    /// that is worth it only when the context drops below the soft threshold.
    /// Otherwise the full summary extends the cached prompt and supersedes
    /// the staged ones.
    fn activation_suffices(&self) -> bool {
        let limit = self.context_limit.map(|(n, _)| n);
        let target = match (
            self.config.context.soft_tokens(limit),
            self.compact_threshold(),
        ) {
            (Some(soft), Some(hard)) => soft.min(hard),
            (soft, hard) => match soft.or(hard) {
                Some(t) => t,
                None => return false,
            },
        };
        self.ledger.staged() > 0
            && self
                .estimate_prompt_tokens()
                .saturating_sub(self.ledger.staged_savings())
                < target
    }

    /// Start summarising older context. Returns false if there is nothing to
    /// compact (then a `resume` request is sent right away).
    pub fn start_compaction(
        &mut self,
        reason: CompactReason,
        focus: Option<String>,
        resume: bool,
    ) -> bool {
        if reason != CompactReason::Idle {
            self.preempt_maintenance();
        }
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
        let eligible = self.eligibility();
        self.ledger.plan(&self.conversation, &eligible);
        let snapshot = compact::complete_prefix(&self.conversation);
        let Some(limit) = self.history_cut() else {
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

        let incremental = reason == CompactReason::Idle;
        let head = compact::head_len(snapshot);
        let (ticket, range) = if incremental {
            let room = self.segment_room();
            let Some((ticket, r)) = self.ledger.begin(&self.conversation, &eligible, room) else {
                return false;
            };
            (Some(ticket), r)
        } else {
            (None, head..limit)
        };
        let cut = range.end;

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
        if !incremental {
            self.messages.push(ChatEntry::System(format!(
                "Compacting context{why}. Summarising {} older messages, keeping {} recent ones (Ctrl+C cancels)…",
                cut - head, self.conversation.len() - cut
            )));
        }
        let focus = self.summary_focus(focus);
        let mut request = self.summary_chat_request(
            snapshot,
            incremental.then(|| range.clone()),
            focus.as_deref(),
        );
        let instruction_tokens = request.messages.last().map_or(0, compact::est_tokens);
        let fitted = !incremental && {
            let replaced: Vec<usize> = range.clone().filter(|&i| eligible[i]).collect();
            self.fit_summary_request(&mut request, snapshot, &replaced, cut, focus.as_deref())
        };
        let client = ApiClient::new(self.api_client.server().clone());
        let tx = self.event_tx.clone();
        self.compact_seq += 1;
        let id = self.compact_seq;
        let (progress_tx, progress) = watch::channel(SummaryProgress::Waiting);
        let (outcome_tx, outcome) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            // Segments have their own retries, in idle time.
            let work = run_summary(client, request, progress_tx, !incremental);
            let outcome = crate::guard::caught(work)
                .await
                .unwrap_or_else(|e| CompactOutcome {
                    result: Err(e),
                    usage: None,
                    incomplete: false,
                    partial: None,
                });
            let _ = outcome_tx.send(outcome);
            let _ = tx.send(AppEvent::CompactDone { id });
        });
        self.compaction = Some(Compaction {
            task,
            id,
            reason,
            during_tool_wait,
            resume,
            ticket,
            source_ids: if incremental {
                vec![]
            } else {
                self.conversation.ids()[range.clone()].to_vec()
            },
            source_hash: if incremental {
                String::new()
            } else {
                crate::compression_ledger::source_hash(&self.conversation, range.clone())
            },
            revision: self.context_revision,
            outcome,
            started: Instant::now(),
            progress,
            before_tokens: before,
            snapshot: if incremental {
                Vec::new()
            } else {
                snapshot.to_vec()
            },
            fitted,
            instruction_tokens,
        });
        true
    }

    /// A full summary request that would not fit the window with room for
    /// the summary is rebuilt from less: without the thinking of the replies
    /// it replaces, then without the recent messages it keeps, then with
    /// long outputs cut (see `compact::fitted_summary_request`). The server
    /// reads it all again, but a request it refuses frees nothing. Returns
    /// whether the request was rebuilt.
    fn fit_summary_request(
        &self,
        request: &mut ChatRequest,
        snapshot: &[Message],
        replaced: &[usize],
        keep_from: usize,
        focus: Option<&str>,
    ) -> bool {
        let Some((window, _)) = self.context_limit else {
            return false;
        };
        let cap = self.config.context.summary_max_tokens;
        let limit = window.saturating_sub(u64::from(cap) + estimate_margin(window));
        let instruction = request.messages.last().map_or(0, compact::est_tokens);
        // A summary request carries no seamless header: the server reads all
        // of it, however small the compacted prompt it last reported was.
        let whole = compact::est_tokens_all(snapshot) + self.tool_defs_est_tokens();
        if self.estimate_prompt_tokens().max(whole) + instruction <= limit {
            return false;
        }
        let (messages, _) = compact::fitted_summary_request(
            snapshot,
            replaced,
            keep_from,
            focus,
            compact::summary_budget(cap).1,
            limit.saturating_sub(self.tool_defs_est_tokens()),
            self.estimate_scale(),
        );
        request.messages = messages;
        true
    }

    /// How much the server counted over our estimate of what it last
    /// counted: at least 1, so a rebuilt request errs on the short side.
    fn estimate_scale(&self) -> f64 {
        match self.context_used {
            Some((used, false))
                if self.usage_conv_len > 0 && self.usage_conv_len <= self.conversation.len() =>
            {
                let ours = compact::est_tokens_all(&self.conversation[..self.usage_conv_len])
                    + self.tool_defs_est_tokens();
                (used as f64 / ours.max(1) as f64).clamp(1.0, 2.0)
            }
            _ => 1.0,
        }
    }

    /// Whether the next request leaves room for a reply in the window
    /// (always, when the window is unknown).
    pub(crate) fn fits_window(&self) -> bool {
        self.context_limit.is_none_or(|(window, _)| {
            self.estimate_prompt_tokens() + reply_room(window) + estimate_margin(window) <= window
        })
    }

    /// First thing tried at the threshold: leave out all but the
    /// `keep_thoughts` newest thoughts, the recent messages' included. It
    /// needs no model call, and in long tool loops old thinking is usually
    /// the largest part. Returns whether that alone made enough room to go
    /// on without a summary.
    fn trim_thoughts_for_room(&mut self) -> bool {
        let keep = self.config.context.keep_thoughts;
        let Some(threshold) = self.compact_threshold() else {
            return false;
        };
        if keep == 0 {
            return false;
        }
        let before = self.estimate_prompt_tokens();
        let dropped = self.strip_thoughts(keep);
        if dropped == 0 {
            return false;
        }
        let after = self.estimate_prompt_tokens();
        let enough = after <= threshold * TRIM_LOW_WATER_PCT / 100 && self.fits_window();
        self.messages.push(ChatEntry::System(format!(
            "Context at ≈{} tokens (threshold {}): left out the thinking of {dropped} older \
             repl{}, the newest {keep} stay. Now ≈{}{}",
            short(before),
            short(threshold),
            if dropped == 1 { "y" } else { "ies" },
            short(after),
            if enough { ", no summary needed." } else { "." },
        )));
        enough
    }

    /// Leave out the thinking of all but the `keep` newest replies that have
    /// any (0: of every reply). Returns how many lost theirs.
    fn strip_thoughts(&mut self, keep: usize) -> usize {
        let with: Vec<usize> = self
            .conversation
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == "assistant" && m.reasoning_content.is_some())
            .map(|(i, _)| i)
            .collect();
        let before = self.estimate_prompt_tokens();
        let scale = self.estimate_scale();
        let (mut dropped, mut freed) = (0, 0);
        for &i in &with[..with.len().saturating_sub(keep)] {
            let t = self.conversation[i]
                .reasoning_content
                .as_deref()
                .map_or(0, compact::est_text_tokens);
            if self.conversation.update(i, |m| m.reasoning_content = None) {
                dropped += 1;
                freed += compact::scaled(t, scale);
            }
        }
        if dropped > 0 {
            // A seamless server leaves old thinking out itself, so its count
            // may never have included this.
            let counted = if crate::api::client::seamless_on() {
                0
            } else {
                freed
            };
            self.after_dropping(before, counted, scale);
        }
        dropped
    }

    /// Messages were shortened in place: retire what was planned on them and
    /// size the prompt again. It is the old size less what the server had
    /// `counted` of the dropped text, and no more than what is left in all.
    /// (An estimate of everything alone would be far too high on a server
    /// that compacts the conversation itself.)
    fn after_dropping(&mut self, before: u64, counted: u64, scale: f64) {
        self.retire_planned();
        self.context_revision += 1;
        self.request_seq += 1;
        let whole = compact::scaled(
            compact::est_tokens_all(&self.conversation) + self.tool_defs_est_tokens(),
            scale,
        );
        self.context_used = Some((before.saturating_sub(counted).min(whole), false));
        self.usage_conv_len = self.conversation.len();
    }

    /// The next request would not fit. Give up detail in steps, the least
    /// valuable first, until it does. Returns whether it fits.
    fn make_room(&mut self) -> bool {
        let keep = self.config.context.keep_thoughts;
        // Never on a server that owns the history (see `hand_to_server`):
        // only thinking may go there.
        let owned = crate::api::client::server_takes_oversize();
        if keep > 0 {
            let before = self.estimate_prompt_tokens();
            let n = self.strip_thoughts(keep);
            if n > 0 {
                self.say_dropped(
                    before,
                    &format!("left out the thinking of {n} older replies, the newest {keep} stay"),
                );
            }
            if self.fits_window() {
                return true;
            }
        }
        if !owned {
            self.drop_old_detail();
            if self.fits_window() {
                return true;
            }
        }
        let before = self.estimate_prompt_tokens();
        if self.strip_thoughts(0) > 0 {
            self.say_dropped(before, "left out the remaining thinking");
            if self.fits_window() {
                return true;
            }
        }
        if !owned {
            self.shorten_tool_outputs();
        }
        self.fits_window()
    }

    fn say_dropped(&mut self, before: u64, what: &str) {
        let window = self.context_limit.map_or(0, |(n, _)| n);
        self.messages.push(ChatEntry::System(format!(
            "The conversation (≈{} tokens) left no room to answer in the model's context ({}): \
             {what}, now ≈{} tokens.",
            short(before),
            short(window),
            short(self.estimate_prompt_tokens()),
        )));
    }

    /// Last step: cut the largest tool outputs that are still whole, recent
    /// ones included, to their start and end. The full text is saved where
    /// the model can read it.
    fn shorten_tool_outputs(&mut self) {
        let start = self.estimate_prompt_tokens();
        let dir = self.tool_output_dir.clone();
        let mut cut = std::collections::HashSet::new();
        for cap in RECENT_OUTPUT_CAPS {
            let mut outputs: Vec<(u64, usize)> = self
                .conversation
                .iter()
                .enumerate()
                .filter(|(_, m)| m.role == "tool")
                .map(|(i, m)| (compact::est_tokens(m), i))
                .filter(|&(size, _)| size > cap + cap / 4 + 128)
                .collect();
            outputs.sort_unstable_by(|a, b| b.cmp(a));
            for (size, i) in outputs {
                if self.fits_window() {
                    break;
                }
                let before = self.estimate_prompt_tokens();
                let scale = self.estimate_scale();
                let m = &self.conversation[i];
                let label = m.tool_call_id.clone().unwrap_or_default();
                let text = fit_output(
                    m.content.clone().unwrap_or_default(),
                    &label,
                    cap,
                    dir.as_deref(),
                );
                let freed = size.saturating_sub(compact::est_text_tokens(&text) + 4);
                if freed > 0 && self.conversation.set_content(i, text) {
                    cut.insert(i);
                    self.after_dropping(before, compact::scaled(freed, scale), scale);
                }
            }
        }
        if !cut.is_empty() {
            let n = cut.len();
            self.say_dropped(start, &format!("shortened {n} tool output{}", plural(n)));
        }
    }

    /// Without the model: leave out the thinking of older replies, oldest
    /// first, then replace the largest older tool outputs with a short note,
    /// until the prompt is below the compaction threshold (at least: fits
    /// the window). The recent messages compaction keeps are not touched.
    /// Returns whether anything was dropped.
    pub(crate) fn drop_old_detail(&mut self) -> bool {
        let Some((window, _)) = self.context_limit else {
            return false;
        };
        let fits = window.saturating_sub(reply_room(window) + estimate_margin(window));
        let target = self.compact_threshold().map_or(fits, |t| t.min(fits));
        let before = self.estimate_prompt_tokens();
        let scale = self.estimate_scale();
        let mut left = before;
        let eligible = self.eligibility();
        let older: Vec<usize> = (0..self.conversation.len())
            .filter(|&i| eligible[i])
            .collect();
        let (mut thinking, mut outputs) = (0, 0);
        let mut counted = 0;
        let seamless = crate::api::client::seamless_on();
        for &i in &older {
            if left <= target {
                break;
            }
            let Some(r) = self.conversation[i].reasoning_content.as_deref() else {
                continue;
            };
            let freed = compact::est_text_tokens(r);
            if self.conversation.update(i, |m| m.reasoning_content = None) {
                left = left.saturating_sub(compact::scaled(freed, scale));
                if !seamless {
                    counted += compact::scaled(freed, scale);
                }
                thinking += 1;
            }
        }
        let mut tools: Vec<(u64, usize)> = older
            .iter()
            .filter(|&&i| self.conversation[i].role == "tool")
            .map(|&i| (compact::est_tokens(&self.conversation[i]), i))
            .collect();
        tools.sort_unstable_by(|a, b| b.cmp(a));
        for (size, i) in tools {
            if left <= target || size < 256 {
                break;
            }
            let text = self.conversation[i].content.clone().unwrap_or_default();
            let note = compact::dropped_output(&text);
            let freed = size.saturating_sub(compact::est_text_tokens(&note) + 4);
            if self.conversation.set_content(i, note) {
                left = left.saturating_sub(compact::scaled(freed, scale));
                counted += compact::scaled(freed, scale);
                outputs += 1;
            }
        }
        if thinking + outputs == 0 {
            return false;
        }
        self.after_dropping(before, counted, scale);
        let after = self.estimate_prompt_tokens();
        let what = match (thinking, outputs) {
            (0, o) => format!("{o} older tool output{}", plural(o)),
            (t, 0) => format!(
                "the thinking of {t} older repl{}",
                if t == 1 { "y" } else { "ies" }
            ),
            (t, o) => format!(
                "the thinking of {t} older repl{} and {o} older tool output{}",
                if t == 1 { "y" } else { "ies" },
                plural(o)
            ),
        };
        self.messages.push(ChatEntry::System(format!(
            "The conversation (≈{} tokens) left no room to answer in the model's context ({}): \
             dropped {what}, now ≈{} tokens. The recent messages are unchanged.",
            short(before),
            short(window),
            short(after),
        )));
        true
    }

    /// The next request cannot fit even without older detail: say so
    /// instead of sending what the server would refuse, and hold continuous
    /// operation (every cycle would only add to it).
    fn context_full(&mut self) {
        let window = self.context_limit.map_or(0, |(n, _)| n);
        let text = format!(
            "The conversation (≈{} tokens) does not fit the model's context ({} tokens) with \
             room to answer, even without thinking and with tool outputs dropped or shortened, \
             so the request was not sent. /compact summarises what can be, /clear starts over.",
            short(self.estimate_prompt_tokens()),
            short(window),
        );
        self.auto.failed(&text);
        self.turn_busy = false;
        self.waiting_for_response = false;
        self.unqueue_input();
        self.messages.push(ChatEntry::System(text));
        self.auto_hold("the conversation does not fit the context");
        self.pause_scheduled();
    }

    /// The summary request for a compaction job. Both kinds extend the
    /// conversation as it was last sent, with the same model, tools and
    /// effort, so the server reads only the new instruction (and, for a
    /// segment, the excerpt) instead of replacing its cached prompt.
    fn summary_chat_request(
        &self,
        snapshot: &[Message],
        segment: Option<std::ops::Range<usize>>,
        focus: Option<&str>,
    ) -> ChatRequest {
        let cfg = &self.config.context;
        let is_segment = segment.is_some();
        let (messages, cap) = match segment {
            Some(range) => (
                compact::segment_request(snapshot, range, focus),
                compact::SEGMENT_MAX_TOKENS,
            ),
            None => (
                compact::summary_request(
                    snapshot,
                    focus,
                    compact::summary_budget(cfg.summary_max_tokens).1,
                ),
                cfg.summary_max_tokens,
            ),
        };
        let mut request = self.build_request(messages, Some(cap));
        let can_off = crate::thinking::can_turn_off_in(crate::thinking::available().as_ref());
        if !cfg.summary_thinking && can_off {
            request.chat_template_kwargs = Some(serde_json::json!({ "enable_thinking": false }));
        } else {
            if !cfg.summary_thinking {
                // A model that always thinks: its lowest level, budgeted below.
                request.reasoning_effort = crate::thinking::quiet_word();
            }
            // The turns' thinking level, not "off": templates that render it
            // into the prompt (Qwen4: the first system line) would otherwise
            // be read again from the start. A budget leaves room to answer.
            let budget = if is_segment {
                compact::SEGMENT_THINK_BUDGET
            } else {
                compact::summary_budget(cap).0
            };
            request.reasoning_budget_tokens = Some(
                request
                    .reasoning_budget_tokens
                    .filter(|&b| b > 0)
                    .map_or(budget, |b| b.min(budget)),
            );
        }
        request
    }

    pub(crate) fn discard_compaction(&mut self) {
        if let Some(job) = self.compaction.take()
            && let Some(ticket) = job.ticket
        {
            self.ledger.cancel(ticket);
        }
    }

    pub fn cancel_compaction(&mut self) {
        if self.idle_compaction() {
            let checked = self.idle_checked;
            self.preempt_maintenance();
            self.idle_checked = checked;
            return;
        }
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

    pub fn collect_compaction(&mut self, id: u64) {
        if let Some(job) = &mut self.compaction
            && job.id == id
            && let Ok(outcome) = job.outcome.try_recv()
        {
            self.finish_compaction(id, outcome);
        }
    }

    pub fn finish_compaction(&mut self, id: u64, outcome: CompactOutcome) {
        if self.compaction.as_ref().is_none_or(|job| job.id != id) {
            return;
        }
        let job = self.compaction.take().unwrap();
        if let Some(ticket) = job.ticket {
            let current = job.revision == self.context_revision;
            let rejected = match outcome.result {
                Ok(text) if current => {
                    let staged = self.ledger.stage(
                        &self.conversation,
                        ticket,
                        compact::clean_summary(&text),
                    );
                    if staged && let Some(r) = self.ledger.records.get(&ticket.id) {
                        self.last_compression = Some(LastCompression {
                            segment: true,
                            before: r.original_tokens,
                            after: r.compressed_tokens,
                            secs: job.started.elapsed().as_secs(),
                        });
                    }
                    !staged
                }
                Err(e) if current && outcome.incomplete => {
                    self.ledger.reject(ticket, &e);
                    true
                }
                _ => {
                    self.ledger.cancel(ticket);
                    false
                }
            };
            if rejected {
                // Nothing else changed, so the idle check would wait for the
                // next turn. Retry or move on now; failures are bounded per
                // segment. Link errors keep waiting instead of spinning.
                self.idle_checked = None;
            }
            return;
        }
        if job.revision != self.context_revision {
            return;
        }
        self.compacted_since_reply = true;
        self.apply_compaction(&job, outcome);
        if job.resume {
            let before = self.conversation.len();
            self.inject_events();
            self.inject_scheduled();
            self.inject_steer();
            if self.conversation.len() != before && self.should_auto_compact() {
                self.start_compaction(CompactReason::Threshold, None, true);
            } else {
                self.send_next_request();
            }
        }
    }

    fn activate_staged(&mut self) {
        if self.ledger.staged() == 0 {
            return;
        }
        let eligible = self.eligibility();
        let Some(summary) = self.ledger.activate(&mut self.conversation, &eligible) else {
            return;
        };
        self.last_summary = Some(summary);
        self.request_seq += 1;
        self.context_revision += 1;
        self.drop_thinking(true);
        self.estimate_context();
    }

    /// After the conversation shrank: show an estimate until the server
    /// counts it (the warm-up or the next reply).
    fn estimate_context(&mut self) {
        self.context_used = None;
        self.usage_conv_len = 0;
        // On a seamless server the local history is far longer than what
        // the server reads (it compacts its own copy): an estimate of it
        // is no size at all. "—" until the server counts.
        if !crate::api::client::seamless_on() {
            self.context_used = Some((self.estimate_prompt_tokens(), true));
        }
    }

    /// The context size comes from the server's count (plus estimates of
    /// what was added since), not from an estimate of the whole history.
    pub(crate) fn server_counted(&self) -> bool {
        matches!(self.context_used, Some((_, false)))
            && self.usage_conv_len <= self.conversation.len()
    }

    fn apply_compaction(&mut self, job: &Compaction, outcome: CompactOutcome) -> bool {
        let secs = job.started.elapsed().as_secs_f64();

        let (summary, cut_off) = match outcome.result {
            Ok(text) => (compact::clean_summary(&text), false),
            Err(e) => match outcome
                .partial
                .as_deref()
                .and_then(compact::salvage_summary)
            {
                // Most of a summary beats none: the next attempt would read
                // the same conversation and stop at the same cap.
                Some(text) => (text, true),
                None => {
                    self.learn_overflow(job, &e);
                    self.messages.push(ChatEntry::System(format!(
                        "Compaction failed: {e}. Context unchanged."
                    )));
                    return false;
                }
            },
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

        let Some(start) = self
            .conversation
            .ids()
            .iter()
            .position(|id| Some(id) == job.source_ids.first())
        else {
            return false;
        };
        let range = start..start + job.source_ids.len();
        if self.conversation.ids().get(range.clone()) != Some(job.source_ids.as_slice())
            || crate::compression_ledger::source_hash(&self.conversation, range.clone())
                != job.source_hash
        {
            return false;
        }
        // Standing instructions of the summary being replaced that the new
        // one dropped go back in.
        let earlier = job
            .snapshot
            .get(range.clone())
            .unwrap_or_default()
            .iter()
            .find(|m| compact::is_summary(m))
            .and_then(|m| m.content.clone());
        let (summary, carried) = match earlier {
            Some(e) => compact::carry_forward(&e, &summary),
            None => (summary, 0),
        };
        let eligible = self.eligibility();
        let positions: Vec<_> = range.filter(|&i| eligible[i]).collect();
        let source_tokens: u64 = positions
            .iter()
            .map(|&i| compact::est_tokens(&self.conversation[i]))
            .sum();
        // Staged segment summaries hold exact values a single summary tends to
        // drop (measured: 10/10 facts vs 0–10/10 across samples); keep them.
        let parts = self.ledger.staged_within(&self.conversation, &positions);
        let summary = if parts.is_empty() {
            summary
        } else {
            let mut text = format!(
                "{summary}\n\nDetails condensed earlier from parts of the replaced \
                 messages, oldest first:"
            );
            for (i, part) in parts.iter().enumerate() {
                text.push_str(&format!("\n\n[part {}]\n{}", i + 1, part.trim()));
            }
            text
        };
        let replacement = compact::full_summary(&summary, self.todo_summary().as_deref());
        let cost = compact::est_tokens(&replacement);
        if cost >= source_tokens * 3 / 4 {
            self.messages.push(ChatEntry::System(
                "Compaction discarded: insufficient token savings.".into(),
            ));
            return false;
        }
        let kept = self.conversation.len() - positions.len();
        self.ledger.consolidate(
            &mut self.conversation,
            &positions,
            replacement,
            summary.clone(),
        );
        self.context_revision += 1;
        // The prompt changes from the summary on anyway: old thinking leaves with it.
        self.drop_thinking(true);
        self.last_summary = Some(summary);
        self.request_seq += 1;
        // Real numbers come back with the warm-up or the next reply.
        self.estimate_context();
        let after = self.estimate_prompt_tokens();
        let summary_tokens = outcome
            .usage
            .map_or(cost, |u| u64::from(u.completion_tokens));
        self.last_compact_after = Some(after);
        self.last_compression = Some(LastCompression {
            segment: false,
            before: job.before_tokens,
            after,
            secs: secs as u64,
        });
        let how = match (cut_off, job.fitted) {
            (false, false) => String::new(),
            (true, false) => {
                "; the summary reached its output cap and is kept as far as it got".into()
            }
            (false, true) => {
                "; the request left out older thinking to fit the context window".into()
            }
            (true, true) => "; the request left out older thinking to fit the context window, \
                 and the summary is kept as far as it got before its output cap"
                .into(),
        };
        let how = if carried > 0 {
            format!(
                "{how}; {carried} earlier instruction{} the summary left out put back",
                plural(carried)
            )
        } else {
            how
        };
        self.messages.push(ChatEntry::System(format!(
            "Context compacted ({}{how}): ≈{} → ≈{} tokens in {secs:.0}s; summary {} tokens, \
             {kept} recent messages kept verbatim. /context shows the breakdown, /context \
             summary the text.",
            job.reason.label(),
            short(job.before_tokens),
            short(after),
            short(summary_tokens),
        )));

        true
    }

    /// Additional instructions for a summary: the project's checklist
    /// (`.chatus/compact.md`), then `/compact`'s focus.
    pub(crate) fn summary_focus(&self, focus: Option<String>) -> Option<String> {
        let parts: Vec<String> = [self.compact_checklist(), focus]
            .into_iter()
            .flatten()
            .filter(|p| !p.trim().is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// What a summary of this project must keep: `.chatus/compact.md`, read
    /// at each compaction (so edits apply at once). None if absent or empty.
    pub(crate) fn compact_checklist(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.project_dir.join(".chatus/compact.md")).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    /// `[context] keep_thinking`: the thinking of replies before the latest
    /// user message is not sent again. The chat and the transcript keep it;
    /// the conversation sent to the model drops it. Dropping changes the
    /// prompt from the first reply that had thinking, so the server reads
    /// everything after it again: "turn" does it at every new message,
    /// "compact" only when it costs little (see `drop_thinking`).
    pub(crate) fn drop_settled_thinking(&mut self) -> usize {
        self.drop_thinking(false)
    }

    /// `[context] keep_thoughts`: all but the most recent thoughts go, whether
    /// or not their turn has ended. Called when a compaction is applied.
    fn drop_old_thoughts(&mut self) -> usize {
        let keep = self.config.context.keep_thoughts;
        if keep == 0 {
            return 0;
        }
        let oldest_kept = self
            .conversation
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, m)| m.role == "assistant" && m.reasoning_content.is_some())
            .nth(keep - 1)
            .map(|(i, _)| i);
        oldest_kept.map_or(0, |end| self.drop_thinking_before(end))
    }

    /// `free`: the prompt changes anyway (a compaction was just applied), so
    /// nothing is read again that would not be read now.
    pub(crate) fn drop_thinking(&mut self, free: bool) -> usize {
        self.drop_thinking_upto(free, false)
    }

    /// `finished`: the turn has ended, so its own thinking goes too (what
    /// the next message would drop), not only that of the turns before it.
    pub(crate) fn drop_thinking_upto(&mut self, free: bool, finished: bool) -> usize {
        if self.config.context.keep_thoughts > 0 {
            // Leaving out a thought changes the middle of the prompt, and the
            // server reads again from there: only when it does that anyway.
            return if free { self.drop_old_thoughts() } else { 0 };
        }
        let mode = self.config.context.keep_thinking.as_str();
        if mode != "turn" && mode != "compact" {
            return 0;
        }
        let Some(mut last_user) = self.conversation.iter().rposition(|m| m.role == "user") else {
            return 0;
        };
        if finished {
            last_user = self.conversation.len();
        }
        if mode == "compact" && !free {
            let first = self.conversation[..last_user]
                .iter()
                .position(|m| m.role == "assistant" && m.reasoning_content.is_some());
            let Some(first) = first else {
                return 0;
            };
            let reread = compact::scaled(
                compact::est_tokens_all(&self.conversation[first..]),
                self.estimate_scale(),
            );
            if reread > self.config.context.thinking_reread_tokens {
                return 0; // it goes with the next compaction
            }
        }
        self.drop_thinking_before(last_user)
    }

    fn drop_thinking_before(&mut self, end: usize) -> usize {
        let scale = self.estimate_scale();
        let (mut dropped, mut counted) = (0, 0);
        for i in 0..end {
            let m = &self.conversation[i];
            if m.role != "assistant" {
                continue;
            }
            let Some(freed) = m.reasoning_content.as_deref().map(compact::est_text_tokens) else {
                continue;
            };
            if self.conversation.update(i, |m| m.reasoning_content = None) {
                dropped += 1;
                if i < self.usage_conv_len {
                    counted += freed;
                }
            }
        }
        if dropped > 0 {
            self.retire_planned();
            self.context_revision += 1;
            self.request_seq += 1;
            // The server's count less what was left out, rather than an
            // estimate of everything: this happens every turn.
            match self.context_used {
                Some((used, false)) if self.usage_conv_len <= self.conversation.len() => {
                    let left = used.saturating_sub(compact::scaled(counted, scale));
                    self.context_used = Some((left, false));
                }
                _ => self.estimate_context(),
            }
        }
        dropped
    }

    /// The server refused the summary request for its size: its count of
    /// the conversation (the prompt less the instruction) replaces our
    /// estimate, so what follows knows the request does not fit.
    fn learn_overflow(&mut self, job: &Compaction, error: &str) {
        if job.fitted || !compact::is_context_overflow(error) {
            return;
        }
        let window = self.context_limit.map(|(n, _)| n);
        if let Some(n) = compact::overflow_prompt_tokens(error, window)
            && self.conversation.starts_with(&job.snapshot)
        {
            self.context_used = Some((n.saturating_sub(job.instruction_tokens), false));
            self.usage_conv_len = job.snapshot.len();
        }
    }

    /// A request was refused for its size: take the server's count of the
    /// whole conversation. Returns it.
    pub(crate) fn learn_request_overflow(&mut self, error: &str) -> Option<u64> {
        let window = self.context_limit.map(|(n, _)| n);
        let n = compact::overflow_prompt_tokens(error, window)?;
        self.context_used = Some((n, false));
        self.usage_conv_len = self.conversation.len();
        Some(n)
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
            // the tighter of ikuri's live cap (quick replies while people talk) and the events cap
            reasoning_budget_tokens: match (self.live_budget(), self.event_budget()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            wire: None,
        }
    }

    /// A request with the whole conversation, from the wire cache: only
    /// messages new since the last request are encoded.
    pub(crate) fn conversation_request(&mut self, max_tokens: Option<u32>) -> ChatRequest {
        let mut wire = self
            .wire_cache
            .build(self.conversation.ids(), &self.conversation);
        wire.carry_on_lost = self.may_carry_over();
        let mut request = self.build_request(Vec::new(), max_tokens);
        request.wire = Some(wire);
        request
    }

    /// After a memory extraction: read the conversation into the cache again
    /// if the server had it, in case that request pushed it out.
    pub(crate) fn rewarm_after_checkpoint(&mut self) {
        if self.config.context.warm_after_idle_compact
            && self.idle()
            && self.compaction.is_none()
            && !self.warming
            && self.served_revision == Some(self.context_revision)
        {
            self.warm_cache();
        }
    }

    /// After a compaction: prefill the whole (new, shorter) conversation.
    fn warm_cache(&mut self) {
        self.warm_revision = self.context_revision;
        self.warm_len = self.conversation.len();
        let request = self.conversation_request(Some(1));
        self.send_warm_up(request, WarmKind::Conversation);
    }

    /// A reply has ended and nothing else is going on: drop the finished
    /// turn's thinking now, as the next message would, and have the server
    /// read the result while we wait for that message. Without this the
    /// first reply to it waits for the whole turn to be read again (40 s and
    /// more in a long loop). The server keeps checkpoints at the starts of
    /// the last turns, so it reads from the turn's start, not from the top,
    /// and the next message then only adds itself.
    pub fn maybe_settle_thinking(&mut self) {
        let mode = self.config.context.keep_thinking.as_str();
        if !self.config.context.warm_after_turn
            || (mode != "turn" && mode != "compact" && self.config.context.keep_thoughts == 0)
            || !self.idle()
            || self.compaction.is_some()
            || self.warming
            || self.memory_checkpoint.is_some()
            || self.subagents_pending > 0
            || self.btw.as_ref().is_some_and(|b| !b.finished())
            || self.clear_task.as_ref().is_some_and(|t| !t.is_finished())
            || !self.streaming_buffer.is_empty()
            || !self.assembling_tool_calls.is_empty()
            || self.waiting_for_tools()
            || self.tool_just_started()
        {
            return;
        }
        let mark = (
            self.request_seq,
            self.context_revision,
            self.conversation.generation(),
        );
        if self.settle_checked == Some(mark) {
            return;
        }
        self.settle_checked = Some(mark);
        if self.drop_thinking_upto(false, true) > 0 {
            self.warm_cache();
        }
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
        self.warm_seq += 1;
        let id = self.warm_seq;
        self.end_warm_live(crate::live::Outcome::Stopped);
        self.warm_live = Some(crate::live::Live::new(true, std::time::Duration::ZERO));
        self.warm_task = Some(tokio::spawn(async move {
            let (stx, mut srx) = mpsc::unbounded_channel();
            // Events go to the header as they come; the usage is kept.
            let forward = async {
                let mut prompt = None;
                while let Some(ev) = srx.recv().await {
                    if let StreamEvent::Usage(u) = &ev {
                        prompt = Some(u.prompt_tokens);
                    }
                    let _ = tx.send(AppEvent::WarmStream { id, event: ev });
                }
                prompt
            };
            let (res, prompt) = tokio::join!(
                client.chat_stream_with(
                    request,
                    serde_json::json!({"strata_checkpoint": false}),
                    stx,
                ),
                forward
            );
            let _ = tx.send(AppEvent::CacheWarmed {
                id,
                kind,
                secs: started.elapsed().as_secs_f64(),
                prompt_tokens: prompt,
                error: res.err().map(|e| e.to_string()),
            });
        }));
    }

    /// A warm-up's stream event: only the header's line learns from it.
    pub fn on_warm_stream(&mut self, id: u64, event: StreamEvent) {
        if id != self.warm_seq {
            return;
        }
        let signal = match event {
            StreamEvent::Reasoning(_) => Some(crate::live::Signal::Thinking),
            StreamEvent::Token(_) => Some(crate::live::Signal::Answering),
            ref e => self.live_signal(e),
        };
        if let (Some(live), Some(signal)) = (self.warm_live.as_mut(), signal) {
            live.feed(signal);
        }
    }

    fn end_warm_live(&mut self, outcome: crate::live::Outcome) {
        if let Some(live) = self.warm_live.take() {
            self.last_live = Some(live.finish(outcome, None));
        }
    }

    pub fn on_cache_warmed(
        &mut self,
        id: u64,
        kind: WarmKind,
        secs: f64,
        prompt_tokens: Option<u32>,
        error: Option<String>,
    ) {
        if id != self.warm_seq {
            return;
        }
        self.end_warm_live(if error.is_none() {
            crate::live::Outcome::Done
        } else {
            crate::live::Outcome::Failed
        });
        self.warm_task = None;
        self.warming = false;
        if kind == WarmKind::Conversation
            && error.is_none()
            && self.warm_revision == self.context_revision
        {
            self.served_revision = Some(self.context_revision);
            // The warm-up sent the whole conversation: its count is exact.
            if let Some(n) = prompt_tokens
                && self.context_used.is_none_or(|(_, est)| est)
                && self.warm_len <= self.conversation.len()
            {
                self.context_used = Some((u64::from(n), false));
                self.usage_conv_len = self.warm_len;
            }
        }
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

    pub(crate) fn cancel_warm(&mut self) {
        if let Some(task) = self.warm_task.take() {
            task.abort();
            self.warm_seq += 1;
        }
        self.end_warm_live(crate::live::Outcome::Stopped);
        self.warming = false;
        self.warm_again = false;
    }

    pub(crate) fn preempt_maintenance(&mut self) {
        self.cancel_warm();
        self.pause_memory_checkpoint();
        if let Some(job) = self
            .compaction
            .as_mut()
            .filter(|j| j.reason == CompactReason::Idle)
        {
            // Closing before draining linearizes cancellation against the
            // worker publishing a finished result. No wait on foreground input.
            job.outcome.close();
            let id = job.id;
            self.collect_compaction(id);
            self.discard_compaction();
            self.idle_checked = None;
        }
    }

    pub(crate) fn change_context_backend(&mut self) {
        if self.busy() || self.compaction_blocks_input() {
            self.stop_turn();
        } else {
            self.preempt_maintenance();
        }
        self.activate_staged();
        self.context_revision += 1;
        self.context_used = None;
        self.last_token_usage = None;
        self.usage_conv_len = 0;
    }

    /// Evaluate at event boundaries after queued foreground work was dispatched.
    pub fn maybe_idle_compact(&mut self) {
        // the server compacts this conversation itself (strata's seamless compaction): idle work is its job; the
        // threshold compaction before a request stays as the safety net
        if crate::api::client::seamless_on() {
            return;
        }
        if !self.config.context.auto_compact
            || self.compaction.is_some()
            || self.voice.talking()
            || self.warming
            || self.memory_checkpoint.is_some()
            || self.subagents_pending > 0
            || self.btw.as_ref().is_some_and(|b| !b.finished())
            || self.clear_task.as_ref().is_some_and(|t| !t.is_finished())
            || !self.streaming_buffer.is_empty()
            || !self.assembling_tool_calls.is_empty()
            || (self.busy() && !self.waiting_for_tools())
            || self.tool_just_started()
        {
            return;
        }
        let threshold = self
            .config
            .context
            .soft_tokens(self.context_limit.map(|(n, _)| n));
        let served = self.served_revision == Some(self.context_revision);
        let mark = (
            self.request_seq,
            self.context_revision,
            self.conversation.generation(),
            self.ledger.staged(),
            threshold,
            served,
        );
        if self.idle_checked == Some(mark) {
            return;
        }
        self.idle_checked = Some(mark);
        if served
            && threshold.is_some_and(|n| self.estimate_prompt_tokens() >= n)
            && self.start_compaction(CompactReason::Idle, None, false)
        {
            return;
        }
        let eligible = self.eligibility();
        self.ledger.plan(&self.conversation, &eligible);
        // Activation changes early messages: the server reads everything
        // after them again (51 s for 59K on strata), so small gains wait.
        if self.ledger.staged() > 0
            && self.ledger.staged_savings() >= self.config.context.compact_min_tokens
        {
            let before = self.context_revision;
            self.activate_staged();
            if self.context_revision != before && self.config.context.warm_after_idle_compact {
                self.warm_cache();
            }
        }
    }

    /// Background work in progress: a segment, full compaction, warm-up or
    /// memory extraction.
    pub fn maintenance(&self) -> Option<String> {
        match &self.compaction {
            Some(job) => Some(match job.ticket {
                Some(t) => format!("compressing segment {}", t.id),
                None => format!("full compaction ({})", job.reason.label()),
            }),
            None if self.warming => Some("warming cache".into()),
            None => self
                .memory_checkpoint
                .is_some()
                .then(|| "saving memories".into()),
        }
    }

    pub fn compression_status(&self) -> CompressionStatus {
        let limit = self.context_limit.map(|(n, _)| n);
        let auto = self.config.context.auto_compact;
        let idle_at = self.config.context.soft_tokens(limit);
        let activity = self.maintenance();
        let served = self.served_revision == Some(self.context_revision);
        CompressionStatus {
            auto,
            idle_at,
            full_at: self.compact_threshold(),
            waits_for_reply: auto
                && activity.is_none()
                && !served
                && !self.busy()
                && idle_at.is_some_and(|n| self.estimate_prompt_tokens() >= n),
            activity,
            staged: self.ledger.staged(),
            staged_savings: self.ledger.staged_savings(),
            recovered: self.ledger.recovered(),
            last: self.last_compression,
        }
    }

    /// Most tool calls end before a segment would. Cancelling one then
    /// delays the next turn: strata finishes the prefill step it is in.
    fn tool_just_started(&self) -> bool {
        self.waiting_for_tools()
            && self
                .running_tool
                .as_ref()
                .is_some_and(|(_, since)| since.elapsed() < TOOL_WAIT_GRACE)
    }

    pub(crate) fn ledger_report(&self) -> String {
        let activity = self.maintenance().map_or("Idle".into(), |a| {
            let mut c = a.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        });
        format!(
            "{} · Maintenance: {activity} · {} staged · /context log",
            self.ledger
                .statistics(&self.conversation, &self.eligibility()),
            self.ledger.staged()
        )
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
        for (i, m) in conv.iter().enumerate().skip(head) {
            let t = compact::est_tokens(m);
            let idx = if self.ledger.is_output(conv.ids()[i]) {
                3
            } else if compact::is_memory_block(m) || m.role == "system" {
                4
            } else if m.role == "tool" || m.tool_calls.is_some() {
                6
            } else {
                5
            };
            let recalled = compact::recalled_tokens(m).min(t);
            cats[4].2 += recalled;
            cats[idx].2 += t - recalled;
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
        let idle = cfg
            .soft_tokens(limit)
            .filter(|_| cfg.auto_compact)
            .map(|n| format!(", idle segments at {} tokens", grouped(n)))
            .unwrap_or_default();
        lines.push(vec![(
            format!(
                "  {}{mode}{idle}; keeps ≈{} recent tokens. {} messages.{}",
                if exact { "" } else { "Estimated (chars/4). " },
                short(cfg.keep_recent_tokens.max(8192)),
                conv.len(),
                if self.compaction.is_some() {
                    " Compaction running."
                } else {
                    ""
                }
            ),
            Tint::Muted,
        )]);
        lines.push(vec![(self.ledger_report(), Tint::Fg)]);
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
    let budget = compact::tool_char_budget(&text, max_tokens);
    if text.len() <= budget {
        return text;
    }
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
    // A JSON list loses whole entries, not parts of them.
    if let Some(cut) = compact::cap_json_list(&text, budget) {
        let (from, to, path) = (cut.from, cut.to, &cut.path);
        let how = match &saved {
            Some(p) => {
                let p = p.display();
                let jq = if path == "." {
                    format!(".[{from}:{to}]")
                } else {
                    format!("{path}[{from}:{to}]")
                };
                format!(
                    "The full output is saved to {p}: read the entries left out with e.g. \
                     `jq '{jq}' {p}`, or grep it; prefer filtering over printing it whole."
                )
            }
            None => "The full output was not saved; ask for fewer entries (a filter or a \
                     limit) to see the others."
                .to_string(),
        };
        return format!(
            "{}\n[... chatus: {} of {} entries of {path} left out here to save context. {how}]",
            cut.text,
            to - from,
            cut.total
        );
    }
    let (out, info) = compact::cap_output(&text, budget);
    let Some((lines, chars, total)) = info else {
        return text;
    };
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

/// Room a reply needs in the window (thinking and answer); servers that
/// limit thinking to what is left (strata) still answer in less.
fn reply_room(window: u64) -> u64 {
    8192.min(window / 4)
}

/// Allowance for the error of our token estimates.
fn estimate_margin(window: u64) -> u64 {
    1024 + window / 50
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

async fn run_summary(
    client: ApiClient,
    request: ChatRequest,
    progress: watch::Sender<SummaryProgress>,
    retry_without_tools: bool,
) -> CompactOutcome {
    let retry = (retry_without_tools && request.tools.is_some()).then(|| request.clone());
    let (outcome, finish) = summary_attempt(&client, request, &progress, false).await;
    let Some(request) = retry.filter(|_| finish.as_deref() == Some("tool_calls")) else {
        return outcome;
    };
    // In the middle of a task the model tends to take its next step instead.
    // Asked again with tool calls ruled out, it has only the summary to write.
    progress.send_replace(SummaryProgress::Waiting);
    let (mut outcome, _) = summary_attempt(&client, request, &progress, true).await;
    // Without tools on offer a call can still come out, as plain text.
    let is_call = |t: &str| compact::clean_summary(t).contains("<tool_call>");
    if outcome.result.as_deref().is_ok_and(is_call)
        || outcome.partial.as_deref().is_some_and(is_call)
    {
        outcome.result = Err("the model called a tool instead of summarising".into());
        outcome.incomplete = true;
        outcome.partial = None;
    }
    if let Err(e) = &mut outcome.result {
        e.push_str(" (second attempt, with tools off)");
    }
    outcome
}

/// One summary request: its outcome, and the finish reason if it was not a
/// normal stop.
async fn summary_attempt(
    client: &ApiClient,
    request: ChatRequest,
    progress: &watch::Sender<SummaryProgress>,
    no_tools: bool,
) -> (CompactOutcome, Option<String>) {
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
                StreamEvent::ToolCallDelta(_)
                | StreamEvent::ServerWait(_)
                | StreamEvent::Sent { .. }
                | StreamEvent::Accepted
                | StreamEvent::Beat
                | StreamEvent::ServerContext(_)
                | StreamEvent::Done => {}
            }
        }
        (text, usage)
    };
    // Dropping the job drops the HTTP reader. Engine release is backend-specific.
    let (sent, (text, usage)) =
        tokio::join!(client.summary_stream(request, no_tools, stx), collect);
    let stop = sent
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<crate::api::client::SummaryIncomplete>());
    let incomplete = stop.is_some();
    let finish = stop.and_then(|s| s.finish.clone());
    let partial = stop
        .is_some_and(|s| s.finish.as_deref() == Some("length"))
        .then(|| text.clone());
    let result = sent.map(|()| text).map_err(|e| e.to_string());
    let outcome = CompactOutcome {
        result,
        usage,
        incomplete,
        partial,
    };
    (outcome, finish)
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
        config.context.keep_thoughts = 0; // the tests of `keep_thoughts` turn it on
        cfg(&mut config);
        App::new(config, McpConfig::default(), tx, None).unwrap()
    }

    #[test]
    fn a_single_model_server_names_the_model_shown() {
        // No levels in the answer, so the shared level list is left alone.
        let mut app = app_with(|_| {});
        app.active_model = "strata-q5-2x".into();
        app.apply_model_info(crate::api::context::ModelInfo {
            served: Some("nemochonk-nano".into()),
            ..Default::default()
        });
        assert_eq!(app.active_model, "nemochonk-nano");
        assert!(
            matches!(app.messages.last(), Some(ChatEntry::System(t)) if t.contains("strata-q5-2x"))
        );
    }

    #[test]
    fn a_refused_level_points_at_the_setting() {
        let app = app_with(|_| {});
        let e = r#"400 {"error":{"message":"unknown reasoning effort \"xhigh\": use low, medium or high"}}"#;
        let hint = app.effort_refused_hint(e).unwrap();
        assert!(hint.contains("[thinking] levels"));
        assert_eq!(app.effort_refused_hint("400 context too long"), None);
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
        // As after a finished reply: the server holds this context.
        app.served_revision = Some(app.context_revision);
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
                incomplete: false,
                partial: None,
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
    fn a_tool_with_its_own_limit_and_a_json_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(|c| {
            c.context.max_tool_output_tokens = 4000;
            c.context.tool_output.insert("watch_list".into(), 500);
            c.context.tool_output.insert("read_file".into(), 8000);
        });
        app.tool_output_dir = Some(dir.path().join("out"));
        let rows: Vec<String> = (0..300)
            .map(|i| {
                format!("    {{\"id\": \"w-{i}\", \"symbol\": \"LTC/USD\", \"active\": true}}")
            })
            .collect();
        let text = format!(
            "{{\n  \"ok\": true,\n  \"result\": [\n{}\n  ]\n}}",
            rows.join(",\n")
        );
        let out =
            app.fit_tool_output_for(text.clone(), "c1", Some("mcp_dzambala_revolutx_watch_list"));
        assert!(out.len() < 500 * 3 + 600, "its own limit: {}", out.len());
        assert!(
            out.contains("entries of .result left out") && out.contains("jq '.result["),
            "{out}"
        );
        let json_part = out.rsplit_once("\n[... chatus:").unwrap().0;
        assert!(serde_json::from_str::<serde_json::Value>(json_part).is_ok());
        // another tool: the default (4000 tokens: about 12,000 bytes)
        let small = format!("{{\n  \"result\": [\n{}\n  ]\n}}", rows[..100].join(",\n"));
        assert!(small.len() < 12_000);
        let other = app.fit_tool_output_for(
            small.clone(),
            "c2",
            Some("mcp_dzambala_revolutx_get_orders"),
        );
        assert_eq!(other, small, "under the default: uncut");
        let big =
            app.fit_tool_output_for(text.clone(), "c3", Some("mcp_dzambala_revolutx_get_orders"));
        assert!(big.len() < 12_000 + 600 && big.contains("entries of .result left out"));
        assert_eq!(app.tool_output_limits_for(Some("read_file")).0, 8000);
        assert_eq!(app.tool_output_limits_for(None).0, 4000);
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
        assert!(app.should_auto_compact());
        app.compacted_since_reply = false;
        app.last_compact_after = Some(app.estimate_prompt_tokens());
        assert!(
            app.should_auto_compact(),
            "hard threshold bypasses cooldown"
        );
        app.config.context.auto_compact = false;
        app.last_compact_after = None;
        assert!(!app.should_auto_compact());
    }

    #[test]
    fn hard_threshold_ignores_old_minimum() {
        let mut app = long_app();
        app.config.context.compact_min_tokens = 50_000;
        assert!(app.should_auto_compact());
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
        let before = app.estimate_prompt_tokens();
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
        assert!(app.estimate_prompt_tokens() < before);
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
        assert_eq!(app.queued_input, ["next question"]);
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

        app.config.context.auto_compact = false;
        app.handle_tool_result("call-1".into(), "done".into(), true);
        assert!(app.waiting_for_response);
        assert_eq!(app.conversation[app.conversation.len() - 2], tool_call);
        assert_eq!(
            app.conversation.last().unwrap().tool_call_id.as_deref(),
            Some("call-1")
        );
    }

    #[tokio::test]
    async fn idle_activation_waits_for_savings_worth_a_reread() {
        for (min, activates) in [(u64::MAX, false), (1_000, true)] {
            let mut app = app_with_staged_segment().await;
            app.config.context.compact_min_tokens = min;
            app.config.context.warm_after_idle_compact = false;
            let before = app.conversation.len();
            for _ in 0..50 {
                if app.compaction.is_none() {
                    app.maybe_idle_compact();
                }
                if app.compaction.is_none() {
                    break;
                }
                finish_summary(&mut app, Ok("Done."));
            }
            assert!(app.compaction.is_none());
            assert_eq!(app.ledger.staged() == 0, activates, "min {min}");
            assert_eq!(app.conversation.len() < before, activates, "min {min}");
        }
    }

    #[tokio::test]
    async fn idle_work_lets_a_short_tool_call_finish_first() {
        let mut app = app_waiting_for_tool();
        app.config.context.soft_compact_at_tokens = 2000;
        app.running_tool = Some(("shell".into(), Instant::now()));
        app.maybe_idle_compact();
        assert!(app.compaction.is_none(), "most tool calls end sooner");
        app.running_tool = Some((
            "shell".into(),
            Instant::now() - TOOL_WAIT_GRACE - std::time::Duration::from_secs(1),
        ));
        app.maybe_idle_compact();
        assert_eq!(app.compaction.as_ref().unwrap().reason, CompactReason::Idle);
    }

    #[tokio::test]
    async fn threshold_compaction_keeps_a_tool_result_that_arrives_first() {
        let mut app = app_waiting_for_tool();
        app.config.context.soft_compact_at_tokens = 2000;
        app.maybe_idle_compact();
        assert_eq!(app.compaction.as_ref().unwrap().reason, CompactReason::Idle);
        app.set_input("use this output".into());
        app.send_now();
        app.handle_tool_result("call-1".into(), "done".into(), true);
        assert!(!app.waiting_for_response);
        let n = app.conversation.len();
        let tool_round = app.conversation[n - 3..n - 1].to_vec();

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
                incomplete: false,
                partial: None,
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
        assert_eq!(job.snapshot, app.conversation.to_vec());
    }

    #[tokio::test]
    async fn preemption_keeps_finished_segments_and_ignores_late_results() {
        let mut app = long_app();
        for _ in 0..4 {
            push(&mut app, "user", 4000);
            push(&mut app, "assistant", 4000);
        }
        app.config.context.soft_compact_at_tokens = 3000;
        app.config.context.compact_at_tokens = 100_000;
        let original = app.conversation.clone();
        app.maybe_idle_compact();
        finish_summary(&mut app, Ok("The first turn is complete."));
        assert_eq!(app.ledger.staged(), 1);
        app.maybe_idle_compact();
        let stale = app.compaction.as_ref().unwrap().id;
        app.request_next();
        assert!(app.waiting_for_response);
        assert!(app.compaction.is_none());
        app.finish_compaction(
            stale,
            CompactOutcome {
                result: Ok("late".into()),
                usage: None,
                incomplete: false,
                partial: None,
            },
        );
        assert_eq!(app.ledger.staged(), 1);
        assert_eq!(app.conversation, original);
    }

    /// Like the trading chat that stopped: older replies carry long thinking
    /// and the whole is past the window (32K here).
    #[test]
    fn the_projects_checklist_goes_into_every_summary_request() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app_with(|_| {});
        app.project_dir = tmp.path().to_path_buf();
        assert_eq!(app.summary_focus(None), None);
        assert_eq!(
            app.summary_focus(Some("on tests".into())).as_deref(),
            Some("on tests")
        );
        std::fs::create_dir_all(tmp.path().join(".chatus")).unwrap();
        std::fs::write(
            tmp.path().join(".chatus/compact.md"),
            "\n- open orders with ids\n",
        )
        .unwrap();
        assert_eq!(
            app.summary_focus(None).as_deref(),
            Some("- open orders with ids")
        );
        assert_eq!(
            app.summary_focus(Some("on tests".into())).as_deref(),
            Some("- open orders with ids\n\non tests")
        );
        let full = app.summary_chat_request(&app.conversation, None, Some("- open orders"));
        let segment =
            app.summary_chat_request(&app.conversation, Some(1..1), Some("- open orders"));
        for r in [full, segment] {
            let instruction = r.messages.last().unwrap().content.clone().unwrap();
            assert!(instruction.contains("- open orders"), "{instruction}");
        }
    }

    #[tokio::test]
    async fn instructions_a_new_summary_drops_are_put_back() {
        let mut app = long_app();
        let head = compact::head_len(&app.conversation);
        app.conversation.insert(
            head,
            compact::full_summary(
                "## 1. Instructions\n- Never modify anything inside live/.\n- Report times in UTC.\n\
                 ## 2. Facts and decisions\n- XRP maker line closed.",
                None,
            ),
        );
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        finish_summary(
            &mut app,
            Ok(
                "## 1. Instructions\n- Report all times in UTC.\n## 2. Facts and decisions\n- XRP maker line closed.\n## 5. Done so far\n- audit",
            ),
        );
        let summary = app.conversation[head].content.clone().unwrap();
        assert!(
            summary.contains("Carried over from the earlier summary"),
            "{summary}"
        );
        assert!(summary.contains("- Never modify anything inside live/."));
        assert_eq!(
            summary.matches("UTC").count(),
            1,
            "kept in other words: not repeated"
        );
        let note = app
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatEntry::System(t) if t.starts_with("Context compacted") => Some(t.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            note.contains("1 earlier instruction the summary left out put back"),
            "{note}"
        );
    }

    #[test]
    fn with_keep_thinking_turn_only_the_current_turns_thinking_is_sent() {
        let build = |keep: &str| {
            let keep = keep.to_string();
            let mut app = app_with(move |c| c.context.keep_thinking = keep);
            push(&mut app, "user", 100);
            for _ in 0..2 {
                push(&mut app, "assistant", 100);
                app.conversation.last_mut().unwrap().reasoning_content = Some("hmm ".repeat(700));
                push(&mut app, "tool", 100);
            }
            push(&mut app, "user", 100); // a new cycle
            push(&mut app, "assistant", 100);
            app.conversation.last_mut().unwrap().reasoning_content = Some("now ".repeat(700));
            app
        };
        let thinking = |app: &App| -> Vec<bool> {
            app.conversation
                .iter()
                .filter(|m| m.role == "assistant")
                .map(|m| m.reasoning_content.is_some())
                .collect()
        };

        let mut all = build("all");
        assert_eq!(all.drop_settled_thinking(), 0);
        assert_eq!(thinking(&all), [true, true, true]);

        let mut app = build("turn");
        // The server counted everything but the last reply.
        app.context_used = Some((5_000, false));
        app.usage_conv_len = app.conversation.len() - 1;
        let revision = app.context_revision;
        assert_eq!(app.drop_settled_thinking(), 2);
        assert_eq!(
            thinking(&app),
            [false, false, true],
            "the turn in progress keeps it"
        );
        assert_eq!(app.context_revision, revision + 1);
        // ~800 tokens of thinking each, scaled as the server counts (×1–2),
        // taken off the real count.
        let (left, estimated) = app.context_used.unwrap();
        assert!(!estimated && (1_800..=3_400).contains(&left), "{left}");
        assert_eq!(app.drop_settled_thinking(), 0, "nothing left to drop");
        assert_eq!(app.context_revision, revision + 1);
    }

    #[test]
    fn thoughts_stay_during_a_run_and_the_oldest_go_at_a_compaction() {
        assert_eq!(AppConfig::default().context.keep_thoughts, 2, "the default");
        for mode in ["all", "turn"] {
            for keep in [1usize, 2] {
                let mut app = app_with(move |c| {
                    c.context.keep_thinking = mode.into();
                    c.context.keep_thoughts = keep;
                });
                push(&mut app, "user", 100);
                for step in 1..=6usize {
                    push(&mut app, "assistant", 100);
                    app.conversation.last_mut().unwrap().reasoning_content =
                        Some(format!("thought {step}"));
                    push(&mut app, "tool", 100);
                    let sent = app.conversation.to_vec();
                    assert_eq!(app.drop_settled_thinking(), 0);
                    assert_eq!(app.conversation.to_vec(), sent, "the prompt only grows");
                }
                push(&mut app, "user", 100); // a new message is no reason either
                assert_eq!(app.drop_settled_thinking(), 0);
                assert_eq!(app.drop_thinking(true), 6 - keep);
                let left: Vec<String> = app
                    .conversation
                    .iter()
                    .filter_map(|m| m.reasoning_content.clone())
                    .collect();
                let want: Vec<String> = (7 - keep..=6).map(|n| format!("thought {n}")).collect();
                assert_eq!(left, want, "{mode}, keep {keep}");
            }
        }
    }

    /// A long run on a seamless server: the server reports the size of its compacted
    /// prompt, the chat here holds everything.
    fn app_compacted_by_the_server() -> App {
        let mut app = app_with(|c| {
            c.context.compact_at_tokens = 92_000;
            c.context.keep_recent_tokens = 8192;
        });
        app.context_limit = Some((98_304, "/models"));
        push(&mut app, "user", 400);
        for _ in 0..35 {
            push(&mut app, "assistant", 400);
            push(&mut app, "tool", 16_000);
        }
        assert!(compact::est_tokens_all(&app.conversation) > 130_000);
        app.context_used = Some((87_500, false));
        app.usage_conv_len = app.conversation.len();
        app.served_revision = Some(app.context_revision);
        app
    }

    #[test]
    fn a_threshold_above_the_room_for_a_reply_is_lowered() {
        let app = app_compacted_by_the_server();
        let t = app.compact_threshold().unwrap();
        let fits = 98_304 - reply_room(98_304) - estimate_margin(98_304);
        assert!(
            t < fits,
            "summaries start at {t}, dropping starts at {fits}"
        );
        // one that leaves room is used as it is
        let mut app = app_compacted_by_the_server();
        app.config.context.compact_at_tokens = 60_000;
        assert_eq!(app.compact_threshold(), Some(60_000));
    }

    #[tokio::test]
    async fn near_the_window_a_long_run_is_summarised_not_cut() {
        let mut app = app_compacted_by_the_server();
        let before = app.conversation.to_vec();
        app.request_next();
        assert_eq!(
            app.conversation.to_vec(),
            before,
            "no tool output was dropped"
        );
        assert!(app.compaction.is_some(), "a summary was started");
        app.cancel_compaction();
    }

    #[test]
    fn a_summary_request_is_sized_by_what_it_sends() {
        let app = app_compacted_by_the_server();
        let mut app = app;
        app.context_used = Some((60_000, false));
        let snapshot = compact::complete_prefix(&app.conversation).to_vec();
        let eligible = app.eligibility();
        let cut = app.history_cut().unwrap();
        let replaced: Vec<usize> = (0..cut).filter(|&i| eligible[i]).collect();
        let mut request = app.summary_chat_request(&snapshot, None, None);
        assert!(
            app.fit_summary_request(&mut request, &snapshot, &replaced, cut, None),
            "it goes out without the seamless header: the server reads all of it"
        );
        assert!(compact::est_tokens_all(&request.messages) < 98_304 - 8_192);
    }

    #[test]
    fn a_finished_turn_drops_its_thinking_at_once_and_is_warmed_once() {
        let build = |mode: &str, warm: bool| {
            let mode = mode.to_string();
            let mut app = app_with(move |c| {
                c.context.keep_thinking = mode.clone();
                c.context.warm_after_turn = warm;
            });
            push(&mut app, "user", 100);
            for _ in 0..2 {
                push(&mut app, "assistant", 100);
                app.conversation.last_mut().unwrap().reasoning_content = Some("hmm ".repeat(50));
                push(&mut app, "tool", 100);
            }
            push(&mut app, "assistant", 100);
            app.conversation.last_mut().unwrap().reasoning_content = Some("done ".repeat(50));
            app
        };
        let kept = |app: &App| {
            app.conversation
                .iter()
                .filter(|m| m.reasoning_content.is_some())
                .count()
        };
        let mut app = build("turn", true);
        app.maybe_settle_thinking();
        assert_eq!(
            kept(&app),
            0,
            "the whole finished turn, not only the turns before it"
        );
        let rev = app.context_revision;
        app.maybe_settle_thinking();
        assert_eq!(
            app.context_revision, rev,
            "nothing more to do the second time"
        );
        // off, "all", and a turn still being written keep it
        let mut app = build("turn", false);
        app.maybe_settle_thinking();
        assert_eq!(kept(&app), 3);
        let mut app = build("all", true);
        app.maybe_settle_thinking();
        assert_eq!(kept(&app), 3);
        // "compact" keeps its cap: a turn too long to read again waits for a compaction
        let mut app = app_with(|c| {
            c.context.keep_thinking = "compact".into();
            c.context.thinking_reread_tokens = 100;
        });
        push(&mut app, "user", 100);
        push(&mut app, "assistant", 3000);
        app.conversation.last_mut().unwrap().reasoning_content = Some("hmm ".repeat(500));
        app.maybe_settle_thinking();
        assert_eq!(kept(&app), 1);
    }

    #[test]
    fn with_keep_thinking_compact_old_thinking_goes_when_it_is_cheap_or_with_a_compaction() {
        let build = |cap: u64| {
            let mut app = app_with(move |c| {
                c.context.keep_thinking = "compact".into();
                c.context.thinking_reread_tokens = cap;
            });
            push(&mut app, "user", 100);
            for _ in 0..2 {
                push(&mut app, "assistant", 100);
                app.conversation.last_mut().unwrap().reasoning_content = Some("hmm ".repeat(700));
                push(&mut app, "tool", 100);
            }
            push(&mut app, "user", 100); // a new cycle
            push(&mut app, "assistant", 100);
            app.conversation.last_mut().unwrap().reasoning_content = Some("now ".repeat(700));
            app
        };
        let kept = |app: &App| -> usize {
            app.conversation
                .iter()
                .filter(|m| m.reasoning_content.is_some())
                .count()
        };
        // what the server would read again is ~2,000 tokens or more: over a cap of 500
        let mut app = build(500);
        assert_eq!(app.drop_settled_thinking(), 0);
        assert_eq!(
            kept(&app),
            3,
            "a turn too long to read again keeps its thinking"
        );
        // ... until the prompt changes anyway
        assert_eq!(app.drop_thinking(true), 2);
        assert_eq!(kept(&app), 1, "the turn in progress keeps it");
        // a short stretch is dropped at once
        let mut app = build(50_000);
        assert_eq!(app.drop_settled_thinking(), 2);
        assert_eq!(kept(&app), 1);
        // "all" never drops, not even with a compaction
        let mut all = app_with(|_| {});
        push(&mut all, "assistant", 100);
        all.conversation.last_mut().unwrap().reasoning_content = Some("x".into());
        push(&mut all, "user", 100);
        assert_eq!(all.drop_thinking(true), 0);
    }

    fn app_over_window() -> App {
        let mut app = app_with(|_| {});
        app.context_limit = Some((32_768, "/models"));
        push(&mut app, "user", 2_000);
        for _ in 0..3 {
            push(&mut app, "assistant", 500);
            app.conversation.last_mut().unwrap().reasoning_content = Some("hmm ".repeat(12_000));
            push(&mut app, "user", 500);
        }
        // The recent part compaction keeps (≥ 8192 tokens).
        push(&mut app, "user", 15_000);
        push(&mut app, "assistant", 15_000);
        app
    }

    fn last_note(app: &App) -> String {
        app.messages
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatEntry::System(t) => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn oversized() -> crate::app::App {
        let mut app = app_with(|c| c.context.auto_compact = true);
        app.context_limit = Some((32_768, "test"));
        app.conversation.push(Message {
            role: "user".into(),
            content: Some("word ".repeat(60_000)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        app.context_used = None;
        app
    }

    #[tokio::test]
    async fn the_too_large_warning_needs_the_servers_count() {
        // No count: only an estimate of the whole local history, which on a
        // seamless server is no size at all. Handed over without a warning.
        let mut app = oversized();
        assert!(app.hand_to_server(true));
        assert!(
            !last_note(&app).contains("larger than the model"),
            "{}",
            last_note(&app)
        );
        app.stop_turn();
        // A stale estimate counts as none.
        let mut app = oversized();
        app.context_used = Some((6_904_574, true));
        assert!(app.hand_to_server(true));
        assert!(!last_note(&app).contains("larger than the model"));
        app.stop_turn();
        // The server counted more than fits: then it is said.
        let mut app = oversized();
        app.context_used = Some((40_000, false));
        app.usage_conv_len = app.conversation.len();
        assert!(app.hand_to_server(true));
        assert!(last_note(&app).contains("larger than the model"));
        app.stop_turn();
    }

    #[tokio::test]
    async fn an_oversized_conversation_goes_to_a_server_that_takes_it() {
        let mut app = oversized();
        let before = app.conversation.to_vec().len();
        assert!(!app.hand_to_server(false));
        assert!(app.hand_to_server(true));
        assert!(app.oversize_sent && app.waiting_for_response);
        assert!(app.compaction.is_none());
        assert_eq!(app.conversation.to_vec().len(), before);
    }

    #[tokio::test]
    async fn a_conversation_that_fits_goes_as_it_is() {
        let mut app = oversized();
        app.context_limit = Some((1_000_000, "test"));
        assert!(app.hand_to_server(true));
        assert!(!app.oversize_sent && app.waiting_for_response);
    }

    #[tokio::test]
    async fn a_server_that_could_not_gets_the_same_history_later() {
        let mut app = oversized();
        let before = app.conversation.to_vec();
        assert!(app.hand_to_server(true));
        app.handle_stream_failed("server error: request exceeds the context window".into());
        assert!(app.seamless_retry.is_some());
        assert_eq!(app.conversation.to_vec(), before);
        assert!(app.hand_to_server(true), "asked again");
    }

    #[tokio::test]
    async fn a_reply_whose_usage_comes_late_is_not_taken_for_an_oversized_conversation() {
        // A long seamless chat: huge here, 12k as the server sends it on.
        let mut app = oversized();
        app.context_used = Some((12_000, false));
        app.usage_conv_len = app.conversation.len();
        app.waiting_for_response = true;
        app.streaming_reply = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut reader = crate::api::client::SseReader::default();
        // As strata sends it: the finish_reason first, the usage in a later chunk.
        let chunks: [&[u8]; 2] = [
            b"data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            b"data: {\"id\":\"1\",\"choices\":[],\"usage\":{\"prompt_tokens\":12050,\"completion_tokens\":2,\"total_tokens\":12052}}\n\n",
        ];
        for chunk in chunks {
            reader.feed(chunk, &tx).unwrap();
            while let Ok(event) = rx.try_recv() {
                app.handle_stream_event(event);
            }
            // Whatever has arrived so far, a request sent now must not look oversized.
            assert!(
                app.fits_window(),
                "≈{} tokens",
                app.estimate_prompt_tokens()
            );
        }
        assert!(!app.waiting_for_response, "the reply must have ended");
    }

    #[test]
    fn a_server_that_waits_for_its_compaction_leaves_our_summary_as_the_last_resort() {
        let mut app = app_with(|c| c.context.compact_at_tokens = 65_536);
        app.context_limit = Some((147_456, "test"));
        let w = 147_456;
        let fits = w - reply_room(w) - estimate_margin(w);
        assert_eq!(app.compact_threshold_for(false), Some(65_536));
        assert_eq!(app.compact_threshold_for(true), Some(fits));
        assert!(fits > w * 85 / 100, "the server starts to hold at 85 %");
    }

    #[test]
    fn a_summary_request_past_the_window_leaves_out_older_thinking() {
        let app = app_over_window();
        assert!(app.estimate_prompt_tokens() > 32_768);
        let snapshot = compact::complete_prefix(&app.conversation).to_vec();
        let eligible = app.eligibility();
        let cut = app.history_cut().unwrap();
        let replaced: Vec<usize> = (0..cut).filter(|&i| eligible[i]).collect();
        let mut request = app.summary_chat_request(&snapshot, None, None);
        assert!(app.fit_summary_request(&mut request, &snapshot, &replaced, cut, None));
        assert!(
            request
                .messages
                .iter()
                .all(|m| m.reasoning_content.is_none())
        );
        let limit = 32_768 - 8_192 - estimate_margin(32_768);
        assert!(compact::est_tokens_all(&request.messages) + app.tool_defs_est_tokens() <= limit);
        // One that fits is sent as it is, to reuse the cached prompt.
        let app = long_app();
        let snapshot = compact::complete_prefix(&app.conversation).to_vec();
        let mut request = app.summary_chat_request(&snapshot, None, None);
        let sent = request.messages.clone();
        assert!(!app.fit_summary_request(&mut request, &snapshot, &[], 0, None));
        assert_eq!(request.messages, sent);
    }

    #[tokio::test]
    async fn a_summary_cut_off_at_its_cap_still_compacts() {
        let cut_off = |partial: &str| CompactOutcome {
            result: Err("the summary reached its output cap".into()),
            usage: None,
            incomplete: true,
            partial: Some(partial.into()),
        };
        // Too little written: nothing changes.
        let mut app = long_app();
        let before = app.conversation.len();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        app.finish_compaction(app.compact_seq, cut_off("1. Primary request\n2. Ke"));
        assert_eq!(app.conversation.len(), before);
        assert!(last_note(&app).starts_with("Compaction failed"));
        // Most of a summary: kept up to its last whole line.
        let mut app = long_app();
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        let partial = "- a fact the work still needs\n".repeat(50) + "8. Next st";
        app.finish_compaction(app.compact_seq, cut_off(&partial));
        assert!(app.conversation.len() < before);
        let head = compact::head_len(&app.conversation);
        let summary = app.conversation[head].content.as_deref().unwrap();
        assert!(summary.contains("cut off here") && !summary.contains("8. Next st"));
        assert!(
            last_note(&app).contains("kept as far as it got"),
            "{}",
            last_note(&app)
        );
    }

    #[tokio::test]
    async fn a_request_past_the_window_drops_older_thinking_and_goes_out() {
        let mut app = app_over_window();
        app.config.context.auto_compact = false;
        let recent = app.conversation[app.conversation.len() - 2..].to_vec();
        assert!(!app.fits_window());
        app.request_next();
        assert!(app.fits_window());
        assert!(app.waiting_for_response, "sent");
        assert!(
            last_note(&app).contains("dropped the thinking of"),
            "{}",
            last_note(&app)
        );
        assert_eq!(&app.conversation[app.conversation.len() - 2..], &recent[..]);
        // Older tool outputs go once there is no thinking left to drop.
        let mut app = app_over_window();
        app.config.context.auto_compact = false;
        for i in 0..app.conversation.len() {
            if app.conversation[i].reasoning_content.is_some() {
                app.conversation.update(i, |m| {
                    m.reasoning_content = None;
                    m.role = "tool".into();
                    m.content = Some("{\"rows\": 1}\n".to_string() + &"x".repeat(48_000));
                });
            }
        }
        app.request_next();
        assert!(app.waiting_for_response, "sent");
        assert!(
            last_note(&app).contains("older tool output"),
            "{}",
            last_note(&app)
        );
        let notes = app.conversation.iter().filter(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.starts_with("[Output dropped"))
        });
        assert!(notes.count() >= 2);
    }

    #[tokio::test]
    async fn a_request_that_cannot_fit_is_not_sent() {
        let mut app = app_with(|c| c.context.auto_compact = false);
        app.context_limit = Some((32_768, "/models"));
        push(&mut app, "user", 150_000); // all of it recent
        app.turn_busy = true;
        app.request_next();
        assert!(!app.turn_busy && !app.waiting_for_response);
        assert!(
            last_note(&app).contains("was not sent"),
            "{}",
            last_note(&app)
        );
    }

    #[tokio::test]
    async fn a_refused_request_is_retried_once_with_the_servers_count() {
        let mut app = long_app();
        app.turn_busy = true;
        app.waiting_for_response = true;
        let refused = "API error 400 Bad Request: request exceeds the context window: prompt \
                       (300000 tokens) leaves no room to answer in the context (262144)";
        app.handle_stream_failed(refused.into());
        assert!(app.overflow_retried);
        assert_eq!(app.context_used, Some((300_000, false)));
        assert!(app.compaction.is_some(), "compacts before sending again");
        app.handle_stream_failed(refused.into());
        assert!(last_note(&app).starts_with("Error:"), "{}", last_note(&app));
        assert!(!app.turn_busy);
    }

    /// A tool loop that stopped with "does not fit": a 98k window, ≈101k
    /// held, older messages already stripped bare, and the weight in the recent
    /// part, which the emergency path used to leave alone.
    fn app_with_the_weight_in_recent_thoughts() -> App {
        let mut app = app_with(|c| {
            c.context.compact_at_tokens = 92_000;
            c.context.keep_recent_tokens = 30_000;
            c.context.keep_thoughts = 2;
        });
        app.context_limit = Some((98_304, "/models"));
        // 331 older messages: one thought left, no tool output worth dropping.
        push(&mut app, "user", 400);
        for i in 0..165 {
            push(&mut app, "assistant", 720);
            if i == 0 {
                app.conversation.last_mut().unwrap().reasoning_content = Some("o".repeat(3_500));
            }
            push(&mut app, "tool", 760);
        }
        // 20 recent ones, each reply with its thinking.
        for i in 1..=10 {
            push(&mut app, "assistant", 200);
            app.conversation.last_mut().unwrap().reasoning_content =
                Some(format!("thought {i} {}", "h".repeat(9_200)));
            push(&mut app, "tool", 800);
        }
        app.turn_busy = true;
        app
    }

    fn thoughts_of(app: &App) -> Vec<String> {
        app.conversation
            .iter()
            .filter_map(|m| m.reasoning_content.as_deref())
            .map(|t| t.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect()
    }

    #[tokio::test]
    async fn a_failed_summary_does_not_stop_the_loop() {
        let mut app = app_with_the_weight_in_recent_thoughts();
        assert!(!app.fits_window(), "{}", app.estimate_prompt_tokens());
        assert_eq!(app.compact_threshold(), Some(82_207), "82.2k, as reported");
        app.request_next();
        // The trim is not enough to do without a summary, and the summary
        // is made of the trimmed history.
        let job = app.compaction.as_ref().expect("a summary was started");
        let in_snapshot = job
            .snapshot
            .iter()
            .filter(|m| m.reasoning_content.is_some())
            .count();
        assert_eq!(in_snapshot, 2);
        finish_summary(
            &mut app,
            Err("the model called a tool instead of summarising"),
        );
        assert!(app.waiting_for_response, "not sent: {}", last_note(&app));
        assert!(app.fits_window());
        assert_eq!(thoughts_of(&app), ["thought 9", "thought 10"]);
        assert!(
            !app.conversation.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("chatus:") || c.starts_with("[Output dropped"))),
            "trimming was enough to fit: no tool output was touched"
        );
    }

    /// A tool loop whose context is mostly thinking.
    fn app_full_of_thoughts(steps: usize, thought_chars: usize, output_chars: usize) -> App {
        let mut app = app_with(|c| {
            c.context.compact_at_tokens = 92_000;
            c.context.keep_recent_tokens = 8192;
            c.context.keep_thoughts = 2;
        });
        app.context_limit = Some((98_304, "/models"));
        push(&mut app, "user", 400);
        for i in 1..=steps {
            push(&mut app, "assistant", 200);
            app.conversation.last_mut().unwrap().reasoning_content =
                Some(format!("thought {i} {}", "h".repeat(thought_chars)));
            push(&mut app, "tool", output_chars);
        }
        app.turn_busy = true;
        app
    }

    #[tokio::test]
    async fn at_the_threshold_old_thoughts_go_and_no_summary_is_needed() {
        let mut app = app_full_of_thoughts(30, 10_000, 800);
        assert!(app.over_compact_threshold());
        app.request_next();
        assert!(app.compaction.is_none(), "no model call");
        assert!(app.waiting_for_response, "sent");
        assert_eq!(thoughts_of(&app), ["thought 29", "thought 30"]);
        assert!(app.estimate_prompt_tokens() < 30_000);
        assert!(
            last_note(&app).contains("no summary needed"),
            "{}",
            last_note(&app)
        );
    }

    #[tokio::test]
    async fn below_the_threshold_no_thought_is_touched() {
        let mut app = app_full_of_thoughts(20, 10_000, 800);
        assert!(!app.over_compact_threshold());
        let before = app.conversation.to_vec();
        app.request_next();
        assert!(app.waiting_for_response);
        assert_eq!(app.conversation.to_vec(), before);
    }

    #[tokio::test]
    async fn a_trim_that_lands_just_under_the_threshold_still_summarises() {
        let mut app = app_full_of_thoughts(30, 1_400, 8_300);
        let t = app.compact_threshold().unwrap();
        assert!(app.over_compact_threshold());
        app.request_next();
        let after = app.estimate_prompt_tokens();
        assert!(
            after < t && after > t * TRIM_LOW_WATER_PCT / 100,
            "the case under test: {after} of {t}"
        );
        assert!(
            app.compaction.is_some(),
            "or it would trim again every step"
        );
        app.cancel_compaction();
    }

    #[tokio::test]
    async fn keep_thoughts_off_leaves_the_threshold_to_the_summary() {
        let mut app = app_full_of_thoughts(30, 10_000, 800);
        app.config.context.keep_thoughts = 0;
        let before = app.conversation.to_vec();
        app.request_next();
        assert!(app.compaction.is_some());
        assert_eq!(app.conversation.to_vec(), before);
        app.cancel_compaction();
    }

    #[tokio::test]
    async fn nothing_is_trimmed_under_a_summary_in_flight() {
        // An edit now would make the summary stale, and a stale summary
        // does not send the request that waits for it.
        let mut app = app_full_of_thoughts(30, 10_000, 800);
        app.turn_busy = false;
        assert!(app.start_compaction(CompactReason::Manual, None, false));
        let before = app.conversation.to_vec();
        app.request_next();
        assert_eq!(app.conversation.to_vec(), before);
        assert!(app.compaction.as_ref().unwrap().resume);
        app.cancel_compaction();
    }

    #[test]
    fn dropping_what_the_server_never_counted_frees_nothing() {
        // A seamless server: it counts 87k of a chat that holds far more.
        let mut app = app_compacted_by_the_server();
        app.after_dropping(87_500, 0, 1.0);
        assert_eq!(app.estimate_prompt_tokens(), 87_500);
        app.after_dropping(87_500, 7_500, 1.0);
        assert_eq!(app.estimate_prompt_tokens(), 80_000);
    }

    #[tokio::test]
    async fn at_the_wall_the_last_thoughts_go_before_any_recent_output() {
        let mut app = app_full_of_thoughts(2, 160_000, 160_000);
        app.config.context.auto_compact = false;
        push(&mut app, "assistant", 200);
        push(&mut app, "tool", 160_000);
        let outputs: Vec<_> = app
            .conversation
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.clone())
            .collect();
        app.config.context.keep_recent_tokens = 400_000; // all of it is recent
        app.context_limit = Some((180_000, "/models"));
        assert!(!app.fits_window());
        app.request_next();
        assert!(app.waiting_for_response, "{}", last_note(&app));
        assert!(thoughts_of(&app).is_empty());
        let now: Vec<_> = app
            .conversation
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(now, outputs, "thinking was enough");
    }

    #[tokio::test]
    async fn at_the_wall_recent_outputs_are_shortened_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(|c| {
            c.context.auto_compact = false;
            c.context.keep_recent_tokens = 400_000;
        });
        app.tool_output_dir = Some(dir.path().to_path_buf());
        app.context_limit = Some((98_304, "/models"));
        push(&mut app, "user", 400);
        let big: String = (1..=40_000).map(|i| format!("price row {i}\n")).collect();
        push(&mut app, "assistant", 200);
        push(&mut app, "tool", 0);
        let i = app.conversation.len() - 1;
        app.conversation.set_content(i, big.clone());
        push(&mut app, "assistant", 200);
        push(&mut app, "tool", 4_000);
        app.turn_busy = true;
        assert!(!app.fits_window());
        app.request_next();
        assert!(app.waiting_for_response, "{}", last_note(&app));
        assert!(app.fits_window());
        let cut = app.conversation[i].content.clone().unwrap();
        assert!(cut.starts_with("price row 1\n") && cut.contains("Full output"));
        let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "only the one that had to go");
        let saved = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(saved, big);
        assert_eq!(
            app.conversation
                .last()
                .unwrap()
                .content
                .as_ref()
                .unwrap()
                .len(),
            4_000
        );
        assert!(
            last_note(&app).contains("shortened 1 tool output"),
            "{}",
            last_note(&app)
        );
    }

    /// A server that answers one summary request per reply in `replies`
    /// (finish reason, text), and hands back the request bodies.
    async fn summary_server(
        replies: Vec<(&'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for (finish, text) in replies {
                let wait = std::time::Duration::from_secs(10);
                let (mut sock, _) = tokio::time::timeout(wait, listener.accept())
                    .await
                    .expect("an expected summary request never came")
                    .unwrap();
                let mut buf = Vec::new();
                let body = loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "request cut off");
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if buf.len() >= at + 4 + len {
                        break serde_json::from_slice(&buf[at + 4..at + 4 + len]).unwrap();
                    }
                };
                bodies.push(body);
                let event = serde_json::json!({"choices": [{
                    "index": 0, "delta": {"content": text}, "finish_reason": finish
                }]});
                let out = format!("data: {event}\n\ndata: [DONE]\n\n");
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n",
                    out.len()
                );
                sock.write_all((head + &out).as_bytes()).await.unwrap();
                sock.shutdown().await.ok();
            }
            bodies
        });
        (url, task)
    }

    async fn summarise_against(
        replies: Vec<(&'static str, &'static str)>,
        retry: bool,
    ) -> (CompactOutcome, Vec<serde_json::Value>) {
        let (url, server) = summary_server(replies).await;
        let app = app_with(|_| {});
        let mut config = app.api_client.server().clone();
        config.url = url;
        let mut request = app.build_request(vec![compact::user("summarise".into())], Some(100));
        request.tools = Some(vec![ToolDefinition {
            tool_type: "function".into(),
            function: crate::api::types::FunctionDefinition {
                name: "shell".into(),
                description: String::new(),
                parameters: serde_json::json!({}),
            },
        }]);
        let (progress, _rx) = watch::channel(SummaryProgress::Waiting);
        let outcome = run_summary(ApiClient::new(config), request, progress, retry).await;
        (outcome, server.await.unwrap())
    }

    #[tokio::test]
    async fn a_summary_answered_with_a_tool_call_is_asked_again_without_tools() {
        let (outcome, sent) =
            summarise_against(vec![("tool_calls", ""), ("stop", "THE SUMMARY")], true).await;
        assert_eq!(outcome.result.as_deref(), Ok("THE SUMMARY"));
        assert_eq!(sent.len(), 2);
        assert!(sent[0].get("tool_choice").is_none());
        assert_eq!(sent[1]["tool_choice"], "none");
        assert_eq!(sent[0]["messages"], sent[1]["messages"]);
    }

    #[tokio::test]
    async fn a_summary_is_retried_once_only() {
        let (outcome, sent) =
            summarise_against(vec![("tool_calls", ""), ("tool_calls", "")], true).await;
        assert_eq!(sent.len(), 2);
        assert_eq!(
            outcome.result.unwrap_err(),
            "the model called a tool instead of summarising (second attempt, with tools off)"
        );
    }

    #[tokio::test]
    async fn a_tool_call_written_as_text_is_not_a_summary() {
        let call = "<tool_call>\n{\"name\": \"shell\"}\n</tool_call>";
        let (outcome, _) = summarise_against(vec![("tool_calls", ""), ("stop", call)], true).await;
        assert!(outcome.result.is_err() && outcome.partial.is_none());
    }

    #[tokio::test]
    async fn segments_and_other_failures_are_not_retried() {
        let (outcome, sent) = summarise_against(vec![("tool_calls", "")], false).await;
        assert!(outcome.result.is_err());
        assert_eq!(sent.len(), 1);
        let (outcome, sent) = summarise_against(vec![("length", "half")], true).await;
        assert!(outcome.result.is_err());
        assert_eq!(sent.len(), 1);
    }

    /// Idle work with one staged segment, and more pending, in a context far
    /// above the soft threshold.
    async fn app_with_staged_segment() -> App {
        let mut app = long_app();
        for _ in 0..4 {
            push(&mut app, "user", 4000);
            push(&mut app, "assistant", 4000);
        }
        app.config.context.soft_compact_at_tokens = 3000;
        app.config.context.compact_at_tokens = 100_000;
        app.maybe_idle_compact();
        finish_summary(&mut app, Ok("The first turn is complete."));
        assert_eq!(app.ledger.staged(), 1);
        app
    }

    fn ticket_id(app: &App) -> Option<u64> {
        Some(app.compaction.as_ref()?.ticket?.id)
    }

    #[tokio::test]
    async fn idle_work_waits_until_the_server_has_read_the_context() {
        let mut app = long_app();
        app.config.context.soft_compact_at_tokens = 3000;
        app.config.context.compact_at_tokens = 100_000;
        app.served_revision = None; // e.g. a chat restored from disk
        app.maybe_idle_compact();
        assert!(app.compaction.is_none(), "would read the whole chat cold");
        app.warm_cache();
        let id = app.warm_seq;
        app.context_used = Some((9_000, true));
        app.on_cache_warmed(id, WarmKind::Conversation, 1.0, Some(12_000), None);
        assert_eq!(
            app.context_used,
            Some((12_000, false)),
            "the warm-up counted it"
        );
        app.maybe_idle_compact();
        assert_eq!(app.compaction.as_ref().unwrap().reason, CompactReason::Idle);
        app.preempt_maintenance();
        // A warm-up for an older revision does not count.
        app.served_revision = None;
        app.warm_cache();
        app.context_revision += 1;
        let id = app.warm_seq;
        app.on_cache_warmed(id, WarmKind::Conversation, 1.0, Some(12_000), None);
        assert_eq!(app.served_revision, None);
    }

    #[tokio::test]
    async fn segment_request_extends_the_turn_prompt() {
        let app = app_with_staged_segment().await;
        let turn = app.build_request(app.conversation.to_vec(), None);
        let snapshot = compact::complete_prefix(&app.conversation);
        let segment = app.summary_chat_request(snapshot, Some(1..3), None);
        let rendered = |r: &ChatRequest| {
            (
                serde_json::to_string(&r.tools).unwrap(),
                r.model.clone(),
                r.reasoning_effort.clone(),
                r.chat_template_kwargs.clone(),
            )
        };
        assert_eq!(rendered(&segment), rendered(&turn));
        assert!(
            segment.tools.is_some(),
            "tools are part of the cached prompt"
        );
        assert_eq!(segment.messages.len(), turn.messages.len() + 1);
        assert_eq!(
            serde_json::to_value(&segment.messages[..turn.messages.len()]).unwrap(),
            serde_json::to_value(&turn.messages).unwrap(),
            "the conversation as last sent comes first"
        );
        assert_eq!(segment.max_tokens, Some(compact::SEGMENT_MAX_TOKENS));
        assert_eq!(
            segment.reasoning_budget_tokens,
            Some(compact::SEGMENT_THINK_BUDGET)
        );
        // Full compaction: half the cap for thinking, a word limit for the rest.
        let full = app.summary_chat_request(snapshot, None, None);
        assert_eq!(full.max_tokens, Some(8192));
        assert_eq!(full.reasoning_budget_tokens, Some(4096));
        let prompt = full.messages.last().unwrap().content.as_deref().unwrap();
        assert!(prompt.contains("under 1500 words"), "{prompt}");
        let mut app = app;
        app.thinking_budget = Some(200);
        let small = app.summary_chat_request(snapshot_of(&app), Some(1..3), None);
        assert_eq!(
            small.reasoning_budget_tokens,
            Some(200),
            "a smaller budget wins"
        );
        app.config.context.summary_thinking = false;
        let off = app.summary_chat_request(snapshot_of(&app), Some(1..3), None);
        assert_eq!(
            off.chat_template_kwargs,
            Some(serde_json::json!({ "enable_thinking": false }))
        );
    }

    fn snapshot_of(app: &App) -> &[Message] {
        compact::complete_prefix(&app.conversation)
    }

    #[tokio::test]
    async fn hard_threshold_summarises_the_cached_prompt_instead_of_activating() {
        let mut app = app_with_staged_segment().await;
        app.preempt_maintenance();
        let original = app.conversation.clone();
        // One staged segment cannot bring the context under the soft threshold.
        app.config.context.compact_at_tokens = 5000;
        push(&mut app, "user", 100);
        app.request_next();
        let job = app.compaction.as_ref().expect("full compaction started");
        assert_eq!(job.reason, CompactReason::Threshold);
        assert!(
            app.conversation.starts_with(&original),
            "history unchanged, so the summary request reuses the cached prompt"
        );
        finish_summary(&mut app, Ok("Everything so far."));
        assert_eq!(app.ledger.staged(), 0);
        let carried = app
            .conversation
            .iter()
            .find(|m| compact::is_summary(m))
            .unwrap();
        let text = carried.content.as_deref().unwrap();
        assert!(
            text.contains("Everything so far.")
                && text.contains("[part 1]\nThe first turn is complete."),
            "staged detail is carried into the full summary: {text}"
        );
        assert!(app.ledger.records.values().any(|r| {
            r.state == crate::compression_ledger::State::Superseded
                && r.summary.as_deref() == Some("The first turn is complete.")
        }));
        assert!(app.waiting_for_response);
    }

    #[tokio::test]
    async fn hard_threshold_activates_staged_summaries_that_suffice() {
        let mut app = app_with_staged_segment().await;
        app.preempt_maintenance();
        let estimate = app.estimate_prompt_tokens();
        app.config.context.compact_at_tokens = estimate - 100;
        app.config.context.soft_compact_at_tokens = estimate - 100;
        app.request_next();
        assert!(app.compaction.is_none(), "no full compaction needed");
        assert_eq!(app.ledger.staged(), 0);
        assert!(app.conversation.iter().any(compact::is_summary));
        assert!(app.estimate_prompt_tokens() < estimate - 100);
        assert!(app.waiting_for_response);
        // The header shows the smaller context at once, as an estimate.
        assert!(matches!(app.context_used, Some((n, true)) if n < estimate - 100));
        let status = app.compression_status();
        assert!(status.recovered > 0 && status.staged == 0, "{status:?}");
        assert!(status.last.is_some_and(|l| l.segment && l.after < l.before));
    }

    #[tokio::test]
    async fn rejected_segment_is_retried_then_skipped_without_waiting_for_a_turn() {
        let mut app = app_with_staged_segment().await;
        app.maybe_idle_compact();
        let first = ticket_id(&app).expect("idle work continues after staging");
        finish_summary(&mut app, Ok(&"word ".repeat(1000)));
        assert!(app.compaction.is_none());
        app.maybe_idle_compact();
        assert_eq!(
            ticket_id(&app),
            Some(first),
            "retried in the same idle period"
        );
        app.finish_compaction(
            app.compact_seq,
            CompactOutcome {
                result: Err("summary ended without a normal stop".into()),
                usage: None,
                incomplete: true,
                partial: None,
            },
        );
        app.maybe_idle_compact();
        let next = ticket_id(&app).expect("moves on to the next segment");
        assert_ne!(next, first);
        // A link error waits for the conversation to change instead of spinning.
        app.finish_compaction(
            app.compact_seq,
            CompactOutcome {
                result: Err("failed to connect to server".into()),
                usage: None,
                incomplete: false,
                partial: None,
            },
        );
        app.maybe_idle_compact();
        assert!(app.compaction.is_none());
        assert_eq!(app.ledger.staged(), 1);
    }

    #[tokio::test]
    async fn archived_and_staged_segments_round_trip_with_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = long_app();
        let store = || crate::resume::ChatStore::new(dir.path(), dir.path());
        app.chat_store = Some(store());
        app.config.context.soft_compact_at_tokens = 2000;
        app.maybe_idle_compact();
        finish_summary(&mut app, Ok("Historical summary."));
        let source = app.ledger.records[&1].source_hash.clone();
        app.save_chat();
        app.chat_store = None;
        let mut saved = store();
        app.restore_chat(saved.load_last().unwrap().unwrap());
        assert_eq!(app.ledger.records[&1].source_hash, source);
        app.chat_store = Some(saved);
        app.activate_staged();
        app.save_chat();
        app.chat_store = None;
        app.restore_chat(store().load_last().unwrap().unwrap());
        assert_eq!(app.ledger.records[&1].source_hash, source);
        assert!(!app.ledger.archive.is_empty());
        assert_eq!(app.ledger.staged(), 0);
        assert!(app.conversation.iter().any(compact::is_summary));
    }

    /// Opt-in, single-slot Strata test. Uses only synthetic conversation data.
    #[tokio::test]
    #[ignore = "requires the configured Strata server on localhost:8080"]
    async fn live_strata_stage_preempt_and_activate() {
        use std::time::Duration;
        let path = dirs::config_dir().unwrap().join("chatus/config.toml");
        let mut cfg = AppConfig::load(&path).unwrap();
        let server = cfg
            .servers
            .values()
            .find(|s| s.url == "http://127.0.0.1:8080/v1")
            .unwrap()
            .clone();
        let client = ApiClient::new(server.clone());
        cfg.defaults.model = client
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        cfg.context.soft_compact_at_tokens = 1000;
        cfg.context.compact_at_tokens = 80_000;
        cfg.context.warm_after_idle_compact = false;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, McpConfig::default(), tx, None).unwrap();
        app.api_client = client;
        app.conversation.clear();
        for i in 0..10 {
            app.conversation.push(compact::user(format!("Record {i}. Preserve the deployment code ORCHID and port 7319. {}",
                "Each rehearsal used the same staging environment and produced the expected response. ".repeat(51))));
            let mut m = compact::user(format!(
                "Verified ORCHID on port 7319. {}",
                "The deployment checklist records a successful rehearsal and a clean rollback. "
                    .repeat(51)
            ));
            m.role = "assistant".into();
            app.conversation.push(m);
        }
        let before = app.conversation.clone();
        let timeout = Duration::from_secs(180);
        let http = reqwest::Client::new();
        let metrics = || async {
            let mut req = http
                .get("http://127.0.0.1:8080/metrics")
                .timeout(Duration::from_secs(4));
            if let Some(key) = &server.api_key {
                req = req.bearer_auth(key);
            }
            req.send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };
        let reuse = |m: &serde_json::Value| {
            let r = &m["requests"][0];
            (
                r["reused"].as_u64().unwrap_or(0),
                r["prompt_tokens"].as_u64().unwrap_or(0),
            )
        };
        // Idle work starts only once the server holds the context: after a
        // reply, or after this warm-up (as after an idle activation).
        app.maybe_idle_compact();
        assert!(app.compaction.is_none());
        app.warm_cache();
        let Some(AppEvent::CacheWarmed {
            id,
            kind,
            secs,
            prompt_tokens,
            error,
        }) = tokio::time::timeout(timeout, rx.recv()).await.unwrap()
        else {
            panic!("expected warm-up")
        };
        assert_eq!(error, None);
        app.on_cache_warmed(id, kind, secs, prompt_tokens, error);
        app.maybe_idle_compact();
        let Some(AppEvent::CompactDone { id }) =
            tokio::time::timeout(timeout, rx.recv()).await.unwrap()
        else {
            panic!("expected completed summary")
        };
        app.collect_compaction(id);
        assert_eq!(app.ledger.staged(), 1, "{:?}", app.ledger.log);
        let record = app
            .ledger
            .records
            .values()
            .find(|r| r.summary.is_some())
            .unwrap();
        let summary = record.summary.as_ref().unwrap();
        assert!(
            summary.contains("ORCHID") && summary.contains("7319"),
            "{summary}"
        );
        let (reused, prompt) = reuse(&metrics().await);
        println!(
            "model={} source={} summary={} estimated tokens; retained both reference facts; \
             first segment reused {reused} of {prompt} prompt tokens",
            app.active_model, record.original_tokens, record.compressed_tokens
        );
        assert!(
            reused * 2 > prompt,
            "segment requests must extend the cached conversation: {reused}/{prompt}"
        );
        app.maybe_idle_compact();
        tokio::time::timeout(timeout, async {
            loop {
                let m = metrics().await;
                if m["live"]["generated"].as_u64().unwrap_or(0) > 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("server never reported active decode");
        let started = Instant::now();
        app.preempt_maintenance();
        let m = tokio::time::timeout(timeout, async {
            loop {
                let m = metrics().await;
                if m["live"]["state"] == "idle" {
                    break m;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("server did not release the request");
        let finish = m["requests"][0]["finish"].as_str().unwrap_or("");
        let (reused, prompt) = reuse(&m);
        println!(
            "disconnect to server-reported idle: {:.0} ms; server finish={finish}; \
             second segment reused {reused} of {prompt} prompt tokens",
            started.elapsed().as_secs_f64() * 1000.
        );
        assert!(
            reused * 2 > prompt,
            "segment requests must extend the cached conversation: {reused}/{prompt}"
        );
        assert!(
            matches!(finish, "cancel" | "disconnect"),
            "unexpected termination: {finish}"
        );
        assert_eq!(app.conversation, before);
        assert_eq!(app.ledger.staged(), 1);
        app.activate_staged();
        assert!(app.conversation.len() < before.len());
        assert!(
            app.ledger
                .validate_saved(&app.conversation, &app.conversation.identity)
                .is_ok()
        );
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
        let turn = app.build_request(app.conversation.to_vec(), None);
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
