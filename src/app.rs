use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{Mutex, mpsc};

use crate::api::client::{ApiClient, StreamEvent};
use crate::api::types::*;
use crate::app_skills::skills_user_dir;
use crate::app_tools::{Caller, Scope};
use crate::config::mcp_config::McpConfig;
use crate::config::settings::AppConfig;
use crate::config::theme::Theme;
use crate::event::AppEvent;
use crate::mcp::McpServer;
use crate::skills::{self, SkillSet};
use crate::tools::ToolRegistry;
use crate::tools::background::{BackgroundTaskManager, BgCancelTool, BgRunTool, BgStatusTool};
use crate::tools::filesystem::{
    EditFileTool, GrepTool, ListFilesTool, ReadFileTool, WriteFileTool,
};
use crate::tools::permissions::PermissionManager;
use crate::tools::policy::Decision;
use crate::tools::shell::ShellTool;

/// Trim surrounding whitespace while keeping the first content line's indent.
pub(crate) fn trim_message(text: &str) -> &str {
    let text = text.trim_end();
    let leading = &text[..text.len() - text.trim_start().len()];
    &text[leading.rfind('\n').map_or(0, |i| i + 1)..]
}

/// Sends events that belong to one turn.
#[derive(Clone)]
struct TurnTx {
    turn: u64,
    tx: mpsc::UnboundedSender<AppEvent>,
}

impl TurnTx {
    fn send(&self, event: AppEvent) {
        let _ = self.tx.send(AppEvent::Turn {
            turn: self.turn,
            event: Box::new(event),
        });
    }
}

pub struct App {
    pub messages: Vec<ChatEntry>,
    pub conversation: crate::compression_ledger::History,
    pub input_buffer: String,
    /// Cursor in `input_buffer` as a byte offset (clamped on every use, so
    /// direct writes to the buffer cannot make it invalid).
    pub input_cursor: usize,
    /// Up/Down recall of submitted inputs; main() attaches the history file.
    pub history: crate::history::InputHistory,
    pub streaming_buffer: String,
    pub active_model: String,
    pub active_server_name: String,
    pub tool_count: usize,
    pub pending_permission: Option<PendingPermission>,
    /// The command menu (see `menu`): put away while going through earlier
    /// messages; the highlighted line.
    pub menu_closed: bool,
    pub menu_sel: usize,
    pub yolo: bool,
    pub should_quit: bool,
    /// Sessions whose memories /exit or /quit left to extract: main() hands
    /// them to a detached `chatus --extract-session` process and exits.
    pub exit_extract: Vec<i64>,
    /// Extraction started by /clear, running in the background.
    pub clear_task: Option<ExtractTask>,
    /// Sessions handed to `clear_task` (chained): at quit, unfinished ones
    /// go to the background process instead.
    pub clearing: Vec<i64>,
    pub show_thinking: bool,
    /// Prompt view: system messages, tools and hidden message parts in the log.
    pub show_prompt: bool,
    /// First chat-log line shown; None = follow new output at the bottom.
    pub scroll_top: Option<usize>,
    /// Set by the renderer: the largest useful scroll_top and the log height.
    pub chat_max_scroll: std::cell::Cell<usize>,
    /// Laid-out chat entries, kept between frames.
    pub render_cache: std::cell::RefCell<crate::ui::chat::RenderCache>,
    /// Entries moved from the screen to the transcript log.
    pub scrollback_dropped: u64,
    /// Where they go (None: not kept, as in tests or with `[history] log = false`).
    pub transcript: Option<crate::transcript::Transcript>,
    /// A transcript write failed; said once.
    pub transcript_failed: bool,
    /// The ledger revision last pruned.
    pub ledger_pruned_at: Option<u64>,
    pub last_housekeeping: Option<std::time::Instant>,
    pub chat_view_height: std::cell::Cell<usize>,
    /// Mouse capture on (wheel scrolls the log); /mouse toggles it.
    pub mouse_scroll: bool,

    pub config: AppConfig,
    pub theme: Theme,
    pub api_client: ApiClient,
    pub tool_registry: ToolRegistry,
    pub permissions: PermissionManager,
    pub skills: SkillSet,
    /// Skills added/changed/removed since the list in the prompt was made;
    /// told to the model with the next tool result or user message.
    pub skills_notice: Option<String>,
    pub mcp_servers: HashMap<String, Arc<Mutex<McpServer>>>,
    pub mcp_tool_defs: Vec<ToolDefinition>,
    pub mcp_tool_map: HashMap<String, (String, String)>,
    /// MCP servers with `trust: true` (their tools run without asking).
    pub mcp_trusted: std::collections::HashSet<String>,
    /// SCHEDULE.md entries and timing (None in tests / when not set up).
    pub scheduler: Option<crate::schedule::Scheduler>,
    /// Due `queue` messages waiting for an idle moment.
    pub schedule_queue: Vec<crate::schedule::Entry>,
    /// Due `interrupt` messages for the next request.
    pub schedule_inject: Vec<crate::schedule::Entry>,
    /// Streams of events from other programs (`[[events]]`).
    pub events: crate::app_events::EventsState,
    /// The continuous operation loop (`when: continuous` in SCHEDULE.md).
    pub auto: crate::autonomy::Autonomy,
    /// A warm-up request is in flight.
    pub warming: bool,
    /// The request of this turn in progress, stage by stage (the header).
    pub live: Option<crate::live::Live>,
    /// The cache warm-up in progress.
    pub warm_live: Option<crate::live::Live>,
    /// The last finished request or warm-up: where its time went.
    pub last_live: Option<crate::live::Summary>,
    /// The server's background compaction (`GET /v1/seamless`).
    pub seamless: crate::seamless_view::SeamlessView,
    /// The prefix changed while a warm-up was in flight.
    pub warm_again: bool,
    /// MCP tools from servers with `alwaysLoadTools: true` (never deferred).
    pub mcp_always_loaded: std::collections::HashSet<String>,
    pub event_tx: mpsc::UnboundedSender<AppEvent>,
    pub pending_tool_calls: Vec<ToolCall>,
    pub assembling_tool_calls: HashMap<u32, ToolCall>,
    pub running_tool: Option<(String, std::time::Instant)>,
    pub tool_output_buffer: String,
    /// Lines in `tool_output_buffer` (counted as chunks arrive).
    pub tool_output_lines: usize,
    pub thinking_buffer: String,
    pub in_thinking: bool,
    pub waiting_for_response: bool,
    /// The model is writing a reply (set when it is asked, cleared when the
    /// reply is complete or stopped): no tool runs.
    pub streaming_reply: bool,
    /// The model is working: from a request until a reply without tool calls.
    /// See `busy`.
    pub turn_busy: bool,
    /// Bumped when the work in progress is stopped; see `AppEvent::Turn`.
    pub turn: u64,
    /// The running request, tools and subagents of this turn.
    pub turn_tasks: tokio::task::JoinSet<()>,
    /// Messages entered while busy, sent when the turn ends.
    pub queued_input: Vec<String>,
    /// Typed with Alt+Enter while the model works: goes into the very next
    /// request (after the current tool results) instead of waiting.
    pub steer_input: Vec<String>,
    /// Live voice: what is heard (see `crate::app_live`).
    pub voice: crate::voice::Live,
    /// The /btw panel, if open.
    pub btw: Option<crate::app_btw::Btw>,
    pub btw_seq: u64,
    /// Prompts waiting behind `pending_permission` (parallel subagents).
    pub permission_queue: std::collections::VecDeque<PendingPermission>,
    /// When the current permission prompt appeared, and the last text typed.
    pub permission_since: std::time::Instant,
    pub last_typed: Option<std::time::Instant>,
    pub anim_frame: u8,
    pub todo_items: Vec<TodoItem>,
    pub server_healthy: Option<bool>,
    pub last_token_usage: Option<Usage>,
    /// Speed of the last main request that reported one; kept while the
    /// next one runs.
    pub last_speed: Option<crate::api::types::Speed>,
    /// The last summary that staged or compacted something.
    pub last_compression: Option<crate::app_context::LastCompression>,
    /// Context window of the active model and the endpoint that reported it.
    pub context_limit: Option<(u64, &'static str)>,
    /// Tokens the conversation occupies after the last reply (its prompt +
    /// completion), and whether that is a chars/4 estimate.
    pub context_used: Option<(u64, bool)>,
    /// `conversation.len()` when `context_used` was last measured; messages
    /// after it are estimated.
    pub usage_conv_len: usize,
    pub compaction: Option<crate::app_context::Compaction>,
    pub(crate) compact_seq: u64,
    pub(crate) request_seq: u64,
    pub(crate) context_revision: u64,
    pub(crate) ledger: crate::compression_ledger::Ledger,
    pub(crate) legacy_staged: Vec<crate::app_context::Segment>,
    pub(crate) legacy_archive: Vec<crate::app_context::Segment>,
    pub(crate) idle_checked: Option<(u64, u64, u64, usize, Option<u64>, bool)>,
    /// What `maybe_settle_thinking` last looked at: (request, context revision, conversation generation).
    pub(crate) settle_checked: Option<(u64, u64, u64)>,
    pub(crate) warm_task: Option<tokio::task::JoinHandle<()>>,
    pub(crate) warm_seq: u64,
    /// Context revision of the conversation warm-up in flight.
    pub(crate) warm_revision: u64,
    /// Messages the last conversation warm-up sent.
    pub(crate) warm_len: usize,
    /// Context revision the server last read in full in this process (a
    /// finished reply or conversation warm-up). Idle summaries extend that
    /// cached prompt; before it, each would read the whole conversation cold
    /// and leave nothing the next turn can reuse (measured on strata).
    pub(crate) served_revision: Option<u64>,
    /// Set by a compaction, cleared by the next model reply: no automatic
    /// compaction twice in a row.
    pub compacted_since_reply: bool,
    /// A request refused for its size was retried; cleared by the next reply.
    pub(crate) overflow_retried: bool,
    /// The request in flight does not fit the window: it was left to the server to compact.
    pub(crate) oversize_sent: bool,
    /// The server that compacts the conversation refused it: when it is
    /// sent again, unchanged (see `app_seamless`).
    pub(crate) seamless_retry: Option<crate::app_seamless::Retry>,
    /// The compaction last saved or being saved as a checkpoint.
    pub(crate) checkpoint_key: Option<String>,
    /// Why checkpoints cannot be had from this server (not asked again).
    pub(crate) checkpoint_off: Option<String>,
    /// A failed checkpoint was told already this session.
    pub(crate) checkpoint_warned: bool,
    /// The lost base a checkpoint was looked for (`carry_over`): not again.
    pub(crate) carry_tried: Option<String>,
    /// Waits for the server to answer again after it went away
    /// (`relearn_when_back`).
    pub(crate) backend_watch: Option<tokio::task::JoinHandle<()>>,
    /// Ends the running tool early when it only waits (`only_waits`) and an
    /// urgent event comes.
    pub(crate) wait_cancel: Option<tokio::sync::oneshot::Sender<()>>,
    /// Estimated size right after the last compaction.
    pub last_compact_after: Option<u64>,
    /// Text of the last compaction summary (`/context summary`).
    pub last_summary: Option<String>,
    /// Where full copies of truncated tool outputs are saved; main() sets it
    /// (None in tests: nothing is written).
    pub tool_output_dir: Option<std::path::PathBuf>,
    /// Thinking level sent as reasoning_effort, and the optional budget.
    pub thinking_level: crate::thinking::Level,
    pub thinking_budget: Option<u32>,
    /// SYSTEM.md in use (conversation[0] holds its text; empty when None).
    pub system_prompt_path: Option<PathBuf>,
    /// `ultrathink` in the current user turn: max level until the next one.
    pub turn_ultrathink: bool,
    /// Streaming reasoning (from the reasoning field) is open in the buffer.
    pub reasoning_open: bool,
    /// Reasoning text of the reply being streamed.
    pub reasoning_buffer: String,
    /// Watches the thinking of the reply being streamed for loops.
    pub loop_guard: crate::loop_guard::LoopGuard,
    /// Replies cut for their thinking in a row, none completing between.
    pub loop_cuts: u32,
    /// The reply being streamed is inside an inline `<think>`.
    pub inline_think: bool,
    /// The request in flight, to cut it alone.
    pub stream_task: Option<tokio::task::AbortHandle>,
    /// The server's progress in reading the prompt of the request in flight;
    /// shown instead of "Thinking" until the first token.
    pub prompt_progress: Option<crate::api::types::PromptProgress>,
    /// The conversation's wire form, by message ID (`crate::api::wire`).
    pub wire_cache: crate::api::wire::WireCache,
    /// When the current request went out, for the waiting line's timer.
    pub request_sent: Option<std::time::Instant>,
    /// Seconds the server has held this request to compact the conversation.
    pub server_wait: Option<u64>,
    /// Last key press or model/tool activity, for idle compaction.
    pub last_activity: std::time::Instant,
    pub streaming_token_count: u32,
    pub subagent_states: Vec<crate::subagent::SubagentState>,
    pub subagents_pending: usize,
    pub consecutive_errors: u32,
    pub subagent_call_id: Option<String>,
    pub bg_tasks: BackgroundTaskManager,
    #[allow(dead_code)]
    pub(crate) project_dir: PathBuf,
    pub memory: Option<Arc<crate::memory::MemoryService>>,
    pub memory_session_id: Option<i64>,
    /// The session of a continued chat, taken up with its next message.
    pub resume_session: Option<i64>,
    /// Where the chat is saved for --continue; main() sets it (None in tests).
    pub chat_store: Option<crate::resume::ChatStore>,
    pub memory_disabled_reason: Option<String>,
    /// Memory extraction during the session, while idle (see
    /// `maybe_memory_checkpoint`), and when the next one is due.
    pub memory_checkpoint: Option<tokio::task::JoinHandle<()>>,
    /// Requests the server runs at once, if it says (/props total_slots).
    pub server_slots: Option<u32>,
    pub next_checkpoint: std::time::Instant,
}

/// Theme color roles for `ChatEntry::Styled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Tint {
    Fg,
    Muted,
    Accent,
    Ok,
    Denied,
    Tool,
    User,
    Thinking,
    Border,
    /// The blue of messages that wait to be sent, and of events.
    Queued,
}

#[derive(Debug, Clone, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChatEntry {
    /// Pre-styled lines of (text, color) spans, e.g. the /context grid.
    Styled(Vec<Vec<(String, Tint)>>),
    User(String),
    Assistant(String),
    Thinking {
        content: String,
        collapsed: bool,
    },
    /// A subagent's reasoning, streamed as it arrives.
    SubagentThinking {
        index: usize,
        content: String,
    },
    ToolCall {
        name: String,
        command: String,
        status: String,
    },
    ToolOutput(String),
    System(String),
    /// Sent to the model but not normally shown (recalled memories, skill
    /// notes, full tool results); visible in the prompt view.
    Hidden(String),
    SubagentOutput {
        index: usize,
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub tool_name: String,
    /// Shown in the prompt.
    pub command: String,
    pub tool_call_id: String,
    pub arguments: String,
    /// What "save always" stores (see tools::policy::rule_key).
    pub key: String,
    pub caller: Caller,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

/// Memory extraction running in the background.
pub type ExtractTask = tokio::task::JoinHandle<std::result::Result<(), String>>;

impl App {
    pub fn new(
        config: AppConfig,
        _mcp_config: McpConfig,
        event_tx: mpsc::UnboundedSender<AppEvent>,
        memory: Option<Arc<crate::memory::MemoryService>>,
    ) -> Result<Self> {
        let theme = Theme::from_config(&config.theme.preset, &config.theme.colors);
        let project_dir = std::env::current_dir()?;

        let server_key = &config.defaults.server;
        let server_config = config.servers.get(server_key).cloned().unwrap_or_else(|| {
            crate::config::settings::ServerConfig {
                name: "Local Ollama".into(),
                url: "http://localhost:11434/v1".into(),
                api_key: None,
            }
        });
        let server_name = server_config.name.clone();
        let api_client = ApiClient::new(server_config);

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register(Box::new(ShellTool));
        tool_registry.register(Box::new(ReadFileTool));
        tool_registry.register(Box::new(WriteFileTool));
        tool_registry.register(Box::new(EditFileTool));
        tool_registry.register(Box::new(ListFilesTool));
        tool_registry.register(Box::new(GrepTool));
        tool_registry.register(Box::new(BgRunTool));
        tool_registry.register(Box::new(BgStatusTool));
        tool_registry.register(Box::new(BgCancelTool));
        let tool_count = tool_registry.tool_count() + 2 + crate::web::definitions().len(); // + todo + subagent + web

        // Tests must not touch the user's saved rules.
        let rules_file = if cfg!(test) {
            None
        } else {
            crate::tools::permissions::default_file()
        };
        let permissions = PermissionManager::load(rules_file, &project_dir);

        let skills = SkillSet::load(skills::search_dirs(
            dirs::home_dir().as_deref(),
            &dirs::config_dir().unwrap_or_else(|| PathBuf::from("~/.config")),
            &project_dir,
        ));

        let mut conversation = Vec::new();

        // Base system prompt: <project>/SYSTEM.md, else
        // ~/.config/chatus/SYSTEM.md, else none (the model starts clean).
        let config_root = dirs::config_dir().unwrap_or_else(|| PathBuf::from("~/.config"));
        // conversation[0] is always this slot: with no SYSTEM.md it is empty
        // (the model gets no instructions), but it gives every conversation
        // the same first message, which the prompt-cache warm-up needs
        // (strata rejects a request with no messages).
        let loaded = crate::system_prompt::load(&project_dir, &config_root);
        let system_prompt_path = loaded.as_ref().map(|l| l.path.clone());
        conversation.push(Message {
            role: "system".into(),
            content: Some(loaded.map(|l| l.text).unwrap_or_default()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        // Load repository rules from standard files, in priority order.
        // Each file's content is injected as a system message so the model
        // follows the project's conventions.
        let rule_files = [
            project_dir.join("CLAUDE.md"),
            project_dir.join("AGENTS.md"),
            project_dir.join(".chatus/context.md"),
        ];
        for path in &rule_files {
            if path.exists()
                && let Ok(content) = std::fs::read_to_string(path)
                && !content.trim().is_empty()
            {
                conversation.push(Message {
                    role: "system".into(),
                    content: Some(content),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }
        }

        // Load Cursor MDC rules from .cursor/rules/*.mdc
        let mdc_rules = load_mdc_rules(&project_dir);
        if !mdc_rules.is_empty() {
            let combined = mdc_rules.join("\n\n---\n\n");
            conversation.push(Message {
                role: "system".into(),
                content: Some(combined),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
        // The skills list is the last system message (see refresh_skills_section).
        if config.skills.list_in_prompt {
            conversation.push(Message {
                role: "system".into(),
                content: Some(skills::prompt_section(
                    &skills,
                    &project_dir,
                    &skills_user_dir(),
                )),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }

        let thinking_level = config
            .defaults
            .reasoning_effort
            .as_deref()
            .and_then(crate::thinking::Level::parse)
            .unwrap_or(crate::thinking::Level::Default);
        let thinking_budget = config.defaults.reasoning_budget_tokens;
        crate::thinking::set_available(crate::thinking::Levels::from_words(
            &config.thinking.levels,
            None,
        ));
        crate::api::client::set_keep_thoughts(config.context.keep_thoughts);
        let checkpoint_every = config.memory.extract_every_minutes;
        let mut startup_notes = Vec::new();
        let idle_backoff = config.schedule.idle_backoff().unwrap_or_else(|e| {
            startup_notes.push(ChatEntry::System(format!(
                "[schedule] idle_backoff {e}: no backoff (\"off\", or a span such as \"2m\")"
            )));
            None
        });
        Ok(Self {
            messages: startup_notes,
            conversation: conversation.into(),
            input_buffer: String::new(),
            input_cursor: 0,
            history: crate::history::InputHistory::new(crate::history::DEFAULT_MAX_ENTRIES),
            streaming_buffer: String::new(),
            active_model: config.defaults.model.clone(),
            active_server_name: server_name,
            tool_count,
            pending_permission: None,
            menu_closed: false,
            menu_sel: 0,
            yolo: false,
            should_quit: false,
            exit_extract: Vec::new(),
            clear_task: None,
            clearing: Vec::new(),
            show_thinking: config.defaults.show_thinking,
            show_prompt: config.defaults.show_prompt,
            scroll_top: None,
            chat_max_scroll: Default::default(),
            render_cache: Default::default(),
            scrollback_dropped: 0,
            transcript: None,
            transcript_failed: false,
            ledger_pruned_at: None,
            last_housekeeping: None,
            chat_view_height: Default::default(),
            mouse_scroll: config.defaults.mouse_scroll,
            config,
            theme,
            api_client,
            tool_registry,
            permissions,
            skills,
            skills_notice: None,
            mcp_servers: HashMap::new(),
            mcp_tool_defs: Vec::new(),
            mcp_tool_map: HashMap::new(),
            mcp_trusted: Default::default(),
            scheduler: None,
            schedule_queue: Vec::new(),
            schedule_inject: Vec::new(),
            events: Default::default(),
            auto: crate::autonomy::Autonomy::with_idle_backoff(idle_backoff),
            warming: false,
            live: None,
            warm_live: None,
            last_live: None,
            seamless: Default::default(),
            warm_again: false,
            mcp_always_loaded: Default::default(),
            event_tx,
            pending_tool_calls: Vec::new(),
            assembling_tool_calls: HashMap::new(),
            running_tool: None,
            tool_output_buffer: String::new(),
            tool_output_lines: 0,
            thinking_buffer: String::new(),
            in_thinking: false,
            waiting_for_response: false,
            streaming_reply: false,
            turn_busy: false,
            turn: 0,
            turn_tasks: tokio::task::JoinSet::new(),
            queued_input: Vec::new(),
            steer_input: Vec::new(),
            voice: Default::default(),
            btw: None,
            btw_seq: 0,
            permission_queue: std::collections::VecDeque::new(),
            permission_since: std::time::Instant::now(),
            last_typed: None,
            anim_frame: 0,
            todo_items: Vec::new(),
            server_healthy: None,
            last_token_usage: None,
            last_speed: None,
            last_compression: None,
            context_limit: None,
            context_used: None,
            usage_conv_len: 0,
            compaction: None,
            compact_seq: 0,
            request_seq: 0,
            context_revision: 0,
            ledger: Default::default(),
            legacy_staged: Vec::new(),
            legacy_archive: Vec::new(),
            idle_checked: None,
            settle_checked: None,
            warm_task: None,
            warm_seq: 0,
            warm_revision: 0,
            warm_len: 0,
            served_revision: None,
            compacted_since_reply: false,
            overflow_retried: false,
            oversize_sent: false,
            seamless_retry: None,
            checkpoint_key: None,
            checkpoint_off: None,
            checkpoint_warned: false,
            carry_tried: None,
            backend_watch: None,
            wait_cancel: None,
            last_compact_after: None,
            last_summary: None,
            thinking_level,
            thinking_budget,
            system_prompt_path,
            turn_ultrathink: false,
            tool_output_dir: None,
            reasoning_open: false,
            reasoning_buffer: String::new(),
            loop_guard: Default::default(),
            loop_cuts: 0,
            inline_think: false,
            stream_task: None,
            prompt_progress: None,
            request_sent: None,
            wire_cache: Default::default(),
            server_wait: None,
            last_activity: std::time::Instant::now(),
            subagent_states: Vec::new(),
            subagents_pending: 0,
            streaming_token_count: 0,
            consecutive_errors: 0,
            subagent_call_id: None,
            bg_tasks: BackgroundTaskManager::new(),
            project_dir,
            memory,
            memory_session_id: None,
            resume_session: None,
            chat_store: None,
            memory_disabled_reason: None,
            memory_checkpoint: None,
            server_slots: None,
            next_checkpoint: std::time::Instant::now()
                + std::time::Duration::from_secs(checkpoint_every * 60),
        })
    }

    async fn build_memory_block(
        svc: std::sync::Arc<crate::memory::MemoryService>,
        query: String,
        conversation: String,
    ) -> Option<String> {
        let items = svc.recall(&query, &conversation).await.ok()?;
        if items.is_empty() {
            return None;
        }
        let paths = svc.paths_of(&items).await;
        let hint = svc.branch_hint().await;
        let mut s = String::from(
            "<memory>\nNotes recalled from earlier sessions (they may not be relevant to this \
             message; if two disagree, trust the later date; the memory tool browses, \
             searches and saves notes",
        );
        if !hint.is_empty() {
            s.push_str(&format!("; branches: {hint}"));
        }
        s.push_str("):\n");
        for (it, path) in items.into_iter().zip(paths) {
            let scope = match it.scope {
                crate::memory::Scope::Global => "global",
                crate::memory::Scope::Project => "project",
            };
            let kind = it.kind.map(|k| k.as_str()).unwrap_or("chunk");
            // Dated, so that of two that disagree the newer one can win.
            let date = chrono::DateTime::from_timestamp(it.date, 0).unwrap_or_default();
            let date = date.with_timezone(&chrono::Local).format("%Y-%m-%d");
            match path {
                Some(p) => s.push_str(&format!(
                    "- [{p} {scope}#{} {date}] {}\n",
                    it.id, it.content
                )),
                None => s.push_str(&format!("- [{scope}/{kind} {date}] {}\n", it.content)),
            }
        }
        s.push_str("</memory>\n");
        Some(s)
    }

    /// Up arrow: replace the input with the previous history entry.
    pub fn history_prev(&mut self) {
        if let Some(e) = self.history.prev(&self.input_buffer) {
            self.menu_closed = true;
            let e = e.to_string();
            self.set_input(e);
        }
    }

    /// Down arrow: next history entry, or back to what was being typed.
    pub fn history_next(&mut self) {
        if let Some(e) = self.history.newer() {
            self.menu_closed = true;
            let e = e.to_string();
            self.set_input(e);
        }
    }

    /// Up arrow: previous line of a multi-line input, else history.
    pub fn arrow_up(&mut self) {
        if !crate::line_edit::move_line(&self.input_buffer, &mut self.input_cursor, true) {
            self.history_prev();
        }
    }

    /// Down arrow: next line of a multi-line input, else history.
    pub fn arrow_down(&mut self) {
        if !crate::line_edit::move_line(&self.input_buffer, &mut self.input_cursor, false) {
            self.history_next();
        }
    }

    /// Bracketed paste: insert at the cursor, newlines kept.
    pub fn paste(&mut self, text: &str) {
        let text = crate::line_edit::clean_paste(text);
        self.last_typed = Some(std::time::Instant::now());
        self.menu_closed = false;
        self.menu_sel = 0;
        crate::line_edit::insert_str(&mut self.input_buffer, &mut self.input_cursor, &text);
    }

    /// Look up the active model's context window in the background; the
    /// answer arrives as AppEvent::ContextLimit.
    pub fn refresh_context_limit(&mut self) {
        self.context_limit = None;
        self.last_speed = None; // another model or server
        let client = ApiClient::new(self.api_client.server().clone());
        let tx = self.event_tx.clone();
        let server = self.active_server_name.clone();
        let model = self.active_model.clone();
        // Unit tests drive App without a runtime; there is nothing to ask then.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            crate::api::client::set_server_seamless(false);
            let ((limit, info), slots, seamless) = tokio::join!(
                client.context_limit(&model),
                client.total_slots(),
                crate::api::client::probe_seamless(&client)
            );
            crate::api::client::set_server_seamless(seamless);
            let _ = tx.send(AppEvent::ContextLimit {
                server,
                model,
                limit,
                slots,
                info,
            });
        });
    }

    /// Text for /usage.
    pub fn usage_report(&self) -> String {
        use crate::api::context::grouped;
        let mut out = format!(
            "Context usage — server {}, model {}\n",
            self.active_server_name, self.active_model
        );
        match self.context_limit {
            Some((n, src)) => out.push_str(&format!(
                "  Context window: {} tokens (from {src})\n",
                grouped(n)
            )),
            None => out.push_str("  Context window: unknown (not reported by /models or /props)\n"),
        }
        let Some((used, est)) = self.context_used else {
            out.push_str("  In use:         nothing yet — no reply in this conversation");
            return out;
        };
        let approx = if est { "≈" } else { "" };
        out.push_str(&format!(
            "  In use:         {approx}{} tokens",
            grouped(used)
        ));
        if let Some((limit, _)) = self.context_limit {
            out.push_str(&format!(
                " ({:.1}%)\n  Free:           {approx}{} tokens\n",
                used as f64 * 100.0 / limit as f64,
                grouped(limit.saturating_sub(used))
            ));
        } else {
            out.push('\n');
        }
        if crate::api::client::seamless_on() {
            out.push_str(&format!(
                "  Server compaction: on (the server compacts in the background; last reply: {})\n",
                crate::api::client::last_seamless().unwrap_or_else(|| "none yet".into())
            ));
            if let Some((sent, all)) = crate::api::client::last_sent() {
                out.push_str(&format!(
                    "  Last request:   {sent} of {all} messages sent{}\n",
                    if sent < all {
                        " (the server holds the rest compacted)"
                    } else {
                        ""
                    }
                ));
            }
        }
        if let Some(ref u) = self.last_token_usage {
            out.push_str(&format!(
                "  Last turn:      {approx}{} prompt + {} reply",
                grouped(u.prompt_tokens.into()),
                grouped(u.completion_tokens.into())
            ));
            if let Some(c) = u.cached_tokens() {
                out.push_str(&format!(" ({} prompt tokens cached)", grouped(c.into())));
            }
            out.push('\n');
        }
        if est {
            out.push_str("  (server sent no usage stats; estimated at 4 chars per token)\n");
        }
        if let Some(s) = self.last_speed {
            out.push_str(&format!("  Last speed:     {}\n", speed_report(&s)));
        }
        out.push_str(&format!("  Messages:       {}", self.conversation.len()));
        out
    }

    /// Replace the input line, cursor at the end.
    pub fn set_input(&mut self, text: String) {
        self.input_cursor = text.len();
        self.input_buffer = text;
    }

    pub fn edit_input(&mut self, op: crate::line_edit::EditOp) {
        self.last_typed = Some(std::time::Instant::now());
        self.menu_closed = false;
        self.menu_sel = 0;
        crate::line_edit::apply(&mut self.input_buffer, &mut self.input_cursor, op);
    }

    /// Cursor position as a valid byte offset into `input_buffer`.
    pub fn input_cursor_pos(&self) -> usize {
        crate::line_edit::clamp(&self.input_buffer, self.input_cursor)
    }

    pub fn submit_message(&mut self) {
        let input = trim_message(&self.input_buffer);
        if input.is_empty() {
            return;
        }
        let command = input.trim_start();
        let input = if command.starts_with('/') {
            command.to_string()
        } else {
            input.to_string()
        };
        self.input_buffer.clear();
        self.scroll_top = None;
        self.input_cursor = 0;
        self.history.push(&input);

        if input.starts_with('/') {
            self.handle_slash_command(&input);
            return;
        }
        if self.busy() || self.compaction_blocks_input() {
            // Shown pinned below the chat until sent (ui::chat).
            self.queued_input.push(input);
            return;
        }
        self.send_user_text(input.clone(), ChatEntry::User(input));
    }

    /// Send `input` as a user turn (typed or scheduled): memory session and
    /// recall, ultrathink, archiving, then the request. `shown` is what the
    /// chat displays.
    pub fn send_user_text(&mut self, input: String, shown: ChatEntry) {
        self.preempt_maintenance();
        self.last_activity = std::time::Instant::now();
        let origin = self.auto.next_origin.take();
        self.auto
            .turn_started(origin.unwrap_or(crate::autonomy::Origin::Human));
        if self.memory_session_id.is_none()
            && let Some(ref svc) = self.memory
        {
            // Inline, not spawned: the id must exist before this very message is
            // archived below. Spawning it (and learning the id later from a
            // MemoryStatus event) meant the first user message of every session
            // was never archived. It is one SQLite insert, so blocking is fine.
            let svc = svc.clone();
            let server = Some(self.active_server_name.clone());
            let model = Some(self.active_model.clone());
            let resumed = self.resume_session.take();
            let begun = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    svc.resume_or_begin_session(resumed, server, model),
                ))
            });
            match begun {
                Ok(Ok(id)) => self.memory_session_id = Some(id),
                Ok(Err(e)) => {
                    let _ = self.event_tx.send(crate::event::AppEvent::MemoryStatus {
                        disabled: true,
                        reason: format!("begin_session: {e}"),
                    });
                }
                Err(_) => {
                    let _ = self.event_tx.send(crate::event::AppEvent::MemoryStatus {
                        disabled: true,
                        reason: "begin_session: timed out".into(),
                    });
                }
            }
        }

        self.voice.quick = input.ends_with(crate::voice::MORE);
        self.turn_ultrathink = crate::thinking::wants_ultrathink(&input);
        if self.turn_ultrathink && self.thinking_level != crate::thinking::Level::Max {
            self.messages.push(ChatEntry::System(
                "ultrathink: max thinking for this turn (a level change re-reads the context once)."
                    .into(),
            ));
        }

        // Retrieved memories go in front of the user's text, inside the user
        // turn: as a separate system message they could end up first in the
        // conversation, above the tool list, and change the prompt's cached
        // start every session.
        let mut recalled: Option<String> = None;
        if let Some(ref svc) = self.memory {
            let svc_cloned = svc.clone();
            let q = input.clone();
            let texts = self.conversation.iter().filter(|m| m.role != "system");
            let texts: Vec<&str> = texts.filter_map(|m| m.content.as_deref()).collect();
            let conversation = texts.join("\n");
            // Blocking inline: recall is a hot-path operation that must complete
            // before start_streaming injects the system prompt. We use a short
            // timeout so a hung embeddings endpoint does not brick input.
            let block_opt = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async move {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        App::build_memory_block(svc_cloned, q, conversation),
                    )
                    .await
                    .ok()
                    .flatten()
                })
            });
            recalled = block_opt;
        }

        self.messages.push(shown);
        // Spoken words are in the model's context already: what else is sent goes after them.
        let live = std::mem::take(&mut self.voice.sending);
        let mut content = match recalled {
            Some(block) if live => format!("{input}\n\n{}", block.trim_end()),
            Some(block) => format!("{}\n\n{input}", block.trim_end()),
            None => input.clone(),
        };
        self.skills_poll_with(false);
        if let Some(note) = self.skills_notice.take() {
            content = if live {
                format!("{content}\n\n{note}")
            } else {
                format!("{note}\n\n{content}")
            };
        }
        let extra = if live {
            content.strip_prefix(input.as_str())
        } else {
            content.strip_suffix(input.as_str())
        };
        if let Some(extra) = extra
            && !extra.trim().is_empty()
        {
            self.messages.push(ChatEntry::Hidden(format!(
                "also sent with this message:\n{}",
                extra.trim()
            )));
        }
        let content = if live { content } else { self.stamp(content) };
        self.conversation.push(Message {
            role: "user".into(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        // Archive user turn immediately
        if let (Some(svc), Some(sid)) = (&self.memory, self.memory_session_id) {
            let svc = svc.clone();
            let content = input.clone();
            // Into the chat, not stderr: that would write over the screen.
            let tx = self.event_tx.clone();
            tokio::spawn(async move {
                if let Err(e) = svc.archive_turn(sid, "user", content).await {
                    let _ = tx.send(crate::event::AppEvent::Error(format!(
                        "memory: archiving your message failed: {e}"
                    )));
                }
            });
        }

        self.last_token_usage = None;
        self.request_next();
    }

    pub(crate) fn handle_slash_command(&mut self, input: &str) {
        // Try memory commands first. None means "not ours, fall through".
        if let Some(parsed) = crate::memory::parse_command(input) {
            match parsed {
                Ok(cmd) => self.dispatch_memory_command(cmd),
                Err(msg) => {
                    let name = input.split_whitespace().next().unwrap_or("");
                    self.messages.push(crate::app::ChatEntry::System(format!(
                        "{name}: {msg}. {}",
                        crate::app_commands::usage(name)
                    )));
                }
            }
            return;
        }

        let parts: Vec<&str> = input.splitn(2, ' ').collect();
        let cmd = parts[0];
        let arg = parts.get(1).map(|s| s.trim());

        if self.run_app_command(cmd, arg) {
            return;
        }

        // These add to the conversation, which must not change in the middle
        // of a reply or between a tool call and its result.
        let is_skill = self.skills.skills.contains_key(cmd.trim_start_matches('/'));
        if (cmd == "/init" || is_skill) && !self.idle() {
            self.messages.push(ChatEntry::System(format!(
                "Busy: wait for the model to finish (or /stop it), then {cmd}."
            )));
            return;
        }

        match cmd {
            "/exit" | "/quit" => {
                // An extraction from an earlier /clear may still be running:
                // it ends with this process, so its sessions go along too.
                if let Some(t) = self.clear_task.take()
                    && !t.is_finished()
                {
                    t.abort();
                    self.exit_extract.append(&mut self.clearing);
                }
                if self.memory.is_some()
                    && let Some(sid) = self.memory_session_id
                {
                    self.exit_extract.push(sid);
                }
                self.should_quit = true;
            }
            "/clear" => {
                self.stop_turn();
                // All of the old chat on disk before the new one starts.
                self.flush_chat();
                self.save_chat();
                self.flush_chat();
                self.queued_input.clear();
                self.steer_input.clear();
                self.events.pending.clear(); // they were about the old conversation
                self.btw = None; // it was about the old conversation
                let mut extracting = false;
                // The extraction below covers what it was reading.
                if let Some(t) = self.memory_checkpoint.take() {
                    t.abort();
                }
                if let (Some(svc), Some(sid)) = (&self.memory, self.memory_session_id)
                    && self.config.memory.extraction_on_clear
                {
                    // In the background: it is a model call, so minutes on a slow
                    // local model. If it fails, the session stays open and is
                    // retried at a later start.
                    let svc = svc.clone();
                    let api = self.api_client.clone();
                    let model = self.active_model.clone();
                    let tx = self.event_tx.clone();
                    let secs = self.config.memory.extraction_timeout_secs.max(30);
                    let pending = self.clear_task.take();
                    if pending.as_ref().is_none_or(|t| t.is_finished()) {
                        self.clearing.clear();
                    }
                    self.clearing.push(sid);
                    self.clear_task = Some(tokio::spawn(async move {
                        if let Some(t) = pending {
                            let _ = t.await;
                        }
                        let result = match tokio::time::timeout(
                            std::time::Duration::from_secs(secs),
                            svc.extract_session(&api, sid, model),
                        )
                        .await
                        {
                            Ok(r) => r.map_err(|e| e.to_string()),
                            Err(_) => Err(format!("timed out after {secs}s")),
                        };
                        let message = match &result {
                            Ok(()) => "Memories saved.".to_string(),
                            Err(e) => format!("Memories not saved: {e}"),
                        };
                        let _ = tx.send(crate::event::AppEvent::MemoryExtractionDone { message });
                        result
                    }));
                    extracting = true;
                }
                self.memory_session_id = None;
                self.resume_session = None;
                if let Some(s) = &mut self.chat_store {
                    s.new_chat();
                }
                self.wire_cache.forget();
                self.bg_tasks.clear_all();
                self.messages.clear();
                // Back to the leading system messages; later ones (background
                // results, skills) belong to the conversation.
                self.conversation
                    .truncate(crate::compact::head_len(&self.conversation));
                self.consecutive_errors = 0;
                self.context_used = None;
                self.last_token_usage = None;
                self.usage_conv_len = 0;
                self.last_compact_after = None;
                self.last_summary = None;
                self.last_compression = None;
                self.compacted_since_reply = false;
                self.context_revision += 1;
                self.ledger = Default::default();
                self.legacy_staged.clear();
                self.legacy_archive.clear();
                self.idle_checked = None;
                self.messages
                    .push(ChatEntry::System("Conversation cleared.".into()));
                self.skills.reload_if_changed();
                self.refresh_skills_section();
                if extracting {
                    // the prompt cache is warmed when it is done (it would be
                    // pushed out by the extraction request otherwise)
                    self.messages.push(ChatEntry::System(
                        "Saving memories in the background...".into(),
                    ));
                } else {
                    self.warm_prefix();
                }
            }
            "/events" => {
                let text = self.events_report();
                self.messages.push(ChatEntry::System(text));
            }
            "/schedule" => {
                let text = self.handle_schedule_command(arg);
                if !text.is_empty() {
                    self.messages.push(ChatEntry::System(text));
                }
            }
            "/system" => {
                let text = self.handle_system_command(arg);
                self.messages.push(ChatEntry::System(text));
            }
            "/context" if arg == Some("log") => {
                self.messages.push(ChatEntry::System(format!(
                    "{}\n{}",
                    self.ledger_report(),
                    self.ledger
                        .log
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n")
                )));
            }
            "/context" if arg == Some("summary") => {
                let text = match self.last_summary {
                    Some(ref s) => format!("Last compaction summary:\n\n{s}"),
                    None => "No compaction has happened in this session.".into(),
                };
                self.messages.push(ChatEntry::System(text));
            }
            "/context" if arg.is_some_and(|a| !a.is_empty()) => {
                let text = crate::app_commands::unknown_sub(cmd, arg.unwrap_or(""));
                self.messages.push(ChatEntry::System(text));
            }
            "/context" => {
                let report = self.context_report();
                self.messages.push(ChatEntry::Styled(report));
            }
            "/history" => {
                let text = self.history_report();
                self.messages.push(ChatEntry::System(text));
            }
            "/compact" => {
                self.start_compaction(
                    crate::app_context::CompactReason::Manual,
                    arg.map(str::to_string),
                    false,
                );
            }
            "/think" | "/effort" => {
                self.handle_think_command(arg);
            }
            "/checkpoint" | "/checkpoints" => {
                self.handle_checkpoint_command(arg);
            }
            "/usage" => {
                let text = self.usage_report();
                self.messages.push(ChatEntry::System(text));
            }
            "/model" => {
                if let Some(model) = arg {
                    self.change_context_backend();
                    self.active_model = model.to_string();
                    self.refresh_context_limit();
                    self.messages
                        .push(ChatEntry::System(format!("Switched to model: {model}")));
                    self.warm_prefix();
                } else {
                    self.messages.push(ChatEntry::System(format!(
                        "Current model: {}. Fetching available models...",
                        self.active_model
                    )));
                    let tx = self.event_tx.clone();
                    let server = self.api_client.server().clone();
                    let client = ApiClient::new(server);
                    tokio::spawn(async move {
                        match client.list_models().await {
                            Ok(models) => {
                                let _ = tx.send(AppEvent::ModelsLoaded(models));
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(AppEvent::Error(format!("Failed to list models: {e:#}")));
                            }
                        }
                    });
                }
            }
            "/server" => {
                if let Some(name) = arg {
                    if let Some(server) = self.config.servers.get(name).cloned() {
                        self.change_context_backend();
                        self.api_client.set_server(server.clone());
                        self.active_server_name = server.name.clone();
                        self.server_healthy = None;
                        self.refresh_context_limit();
                        self.messages.push(ChatEntry::System(format!(
                            "Switched to server: {}",
                            server.name
                        )));
                    } else {
                        let available: Vec<&str> =
                            self.config.servers.keys().map(|s| s.as_str()).collect();
                        self.messages.push(ChatEntry::System(format!(
                            "Unknown server '{name}'. Available: {} ([servers] in {})",
                            available.join(", "),
                            crate::config::shown("config.toml")
                        )));
                    }
                } else {
                    let list: Vec<String> = self
                        .config
                        .servers
                        .iter()
                        .map(|(k, v)| format!("  {k} — {}", v.name))
                        .collect();
                    self.messages
                        .push(ChatEntry::System(format!("Servers:\n{}", list.join("\n"))));
                }
            }
            "/tools" => {
                let names = |defs: Vec<ToolDefinition>| {
                    defs.into_iter()
                        .map(|d| d.function.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut lines = vec![format!(
                    "Built-in: {}",
                    names(self.tool_registry.definitions())
                )];
                let web = crate::web::definitions();
                if !web.is_empty() {
                    lines.push(format!("Web: {}", names(web)));
                    let s = crate::web::setup();
                    lines.push(format!(
                        "  search backends: {} · fetch fallback: {}",
                        s.web.search_backends.join(" → "),
                        s.web.fetch_fallback
                    ));
                    if !s.research_backends.is_empty() {
                        lines.push(format!(
                            "  research backends: {} (asks permission; {} calls/session max)",
                            s.research_backends.join(", "),
                            s.research.max_calls_per_session
                        ));
                    }
                }
                if !self.mcp_tool_defs.is_empty() {
                    lines.push(format!("MCP: {}", names(self.mcp_tool_defs.clone())));
                }
                lines.push("Todo: todo · Subagents: subagent".into());
                let deferred = self.catalog(Scope::Main).deferred_names();
                if !deferred.is_empty() {
                    lines.push(format!(
                        "Deferred (listed by name; the model reads them with tool_info and calls \
                         them via use_tool): {}",
                        deferred.join(", ")
                    ));
                }
                lines.extend(self.tools_size_report(&deferred));
                self.messages.push(ChatEntry::System(lines.join("\n")));
            }
            "/skills" => {
                let text = self.skills_report();
                self.messages.push(ChatEntry::System(text));
            }
            "/init" => {
                let agents_path = self.project_dir.join("AGENTS.md");
                if agents_path.exists() {
                    self.messages.push(ChatEntry::System(format!(
                        "{} already exists. Edit it, or ask the model to.",
                        agents_path.display()
                    )));
                } else {
                    self.messages.push(ChatEntry::System(
                        "Generating AGENTS.md for this project...".into(),
                    ));
                    self.messages.push(ChatEntry::User("Examine this project's structure, languages, and conventions. Then create an AGENTS.md file in the project root that describes:\n\n1. What this project is and its purpose\n2. Key architecture decisions and patterns\n3. Coding conventions (naming, style, error handling)\n4. How to build, test, and run the project\n5. Important files and directories\n6. Any rules an AI agent should follow when working on this codebase\n\nUse the list_files and read_file tools to understand the project, then write_file to create AGENTS.md. Be specific to this project — no generic boilerplate.".into()));
                    self.conversation.push(Message {
                        role: "user".into(),
                        content: Some("Examine this project's structure, languages, and conventions. Then create an AGENTS.md file in the project root that describes:\n\n1. What this project is and its purpose\n2. Key architecture decisions and patterns\n3. Coding conventions (naming, style, error handling)\n4. How to build, test, and run the project\n5. Important files and directories\n6. Any rules an AI agent should follow when working on this codebase\n\nUse the list_files and read_file tools to understand the project, then write_file to create AGENTS.md. Be specific to this project — no generic boilerplate.".into()),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    self.request_next();
                }
            }
            "/prompt" => {
                self.toggle_prompt_view();
            }
            "/mouse" => {
                self.toggle_mouse_scroll();
            }
            "/thinking" => {
                self.show_thinking = !self.show_thinking;
                let status = if self.show_thinking {
                    "visible"
                } else {
                    "hidden"
                };
                self.messages
                    .push(ChatEntry::System(format!("Thinking display: {status}")));
            }
            other => {
                let skill_name = other.strip_prefix('/').unwrap_or(other);
                if let Some(skill) = self
                    .skills
                    .skills
                    .get(skill_name)
                    .filter(|s| s.user_invocable)
                {
                    self.conversation.push(Message {
                        role: "system".into(),
                        content: Some(skill.content.clone()),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    self.messages.push(ChatEntry::System(format!(
                        "Skill '{}' activated.",
                        skill.name
                    )));
                    self.messages.push(ChatEntry::Hidden(format!(
                        "system message:\n{}",
                        skill.content
                    )));
                } else {
                    self.messages.push(ChatEntry::System(format!(
                        "Unknown command: {other}. Type / for a list."
                    )));
                }
            }
        }
    }

    fn dispatch_memory_command(&mut self, cmd: crate::memory::Command) {
        use crate::memory::{Command, Scope, save_ack};
        let Some(ref svc) = self.memory else {
            self.messages.push(crate::app::ChatEntry::System(format!(
                "Memory is off: {}",
                self.memory_disabled_reason
                    .clone()
                    .unwrap_or_else(|| format!(
                        "[memory] enabled = true in {} turns it on, from the next start",
                        crate::config::shown("config.toml")
                    ))
            )));
            return;
        };
        let svc = svc.clone();
        let tx = self.event_tx.clone();
        match cmd {
            Command::Remember {
                content,
                scope,
                kind,
            } => {
                tokio::spawn(async move {
                    match svc.save(content, kind, scope).await {
                        Ok(id) => {
                            let _ =
                                tx.send(crate::event::AppEvent::Notice(save_ack(id, scope, kind)));
                        }
                        Err(e) => {
                            let _ = tx.send(crate::event::AppEvent::Error(format!(
                                "the memory was not saved: {e}"
                            )));
                        }
                    }
                });
            }
            Command::RememberThis { scope, kind } => {
                // Find the last assistant turn from current conversation.
                let last_asst = self
                    .conversation
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .and_then(|m| m.content.clone());
                let Some(content) = last_asst else {
                    self.messages.push(crate::app::ChatEntry::System(
                        "There is no reply yet to remember.".into(),
                    ));
                    return;
                };
                tokio::spawn(async move {
                    match svc.save(content, kind, scope).await {
                        Ok(id) => {
                            let _ =
                                tx.send(crate::event::AppEvent::Notice(save_ack(id, scope, kind)));
                        }
                        Err(e) => {
                            let _ = tx.send(crate::event::AppEvent::Error(format!(
                                "the memory was not saved: {e}"
                            )));
                        }
                    }
                });
            }
            Command::Forget { id, scope } => {
                tokio::spawn(async move {
                    match svc.forget(id, scope).await {
                        Ok(true) => {
                            let _ =
                                tx.send(crate::event::AppEvent::Notice(format!("forgot #{id}")));
                        }
                        Ok(false) => {
                            let _ = tx.send(crate::event::AppEvent::Notice(format!(
                                "There is no {} memory #{id}. /memory lists them{}.",
                                if scope == Scope::Global {
                                    "global"
                                } else {
                                    "project"
                                },
                                if scope == Scope::Global {
                                    ""
                                } else {
                                    "; a global one needs /forget --global"
                                }
                            )));
                        }
                        Err(e) => {
                            let _ = tx.send(crate::event::AppEvent::Error(format!(
                                "memory #{id} was not deleted: {e}"
                            )));
                        }
                    }
                });
            }
            Command::List { scope } => {
                let scopes: Vec<Scope> = match scope {
                    Some(s) => vec![s],
                    None => vec![Scope::Global, Scope::Project],
                };
                tokio::spawn(async move {
                    for s in scopes {
                        match svc.list(s, 50).await {
                            Ok(ms) => {
                                let label = match s {
                                    Scope::Global => "global",
                                    Scope::Project => "project",
                                };
                                let header = format!("{label} memory ({} newest)", ms.len());
                                let _ = tx.send(crate::event::AppEvent::Notice(header));
                                for m in ms {
                                    let _ = tx.send(crate::event::AppEvent::Notice(format!(
                                        "#{} [{}] {}",
                                        m.id,
                                        m.kind.as_str(),
                                        m.content
                                    )));
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(crate::event::AppEvent::Error(format!(
                                    "memories were not listed: {e}"
                                )));
                            }
                        }
                    }
                });
            }
            Command::Export => {
                tokio::spawn(async move {
                    match svc.export_now().await {
                        Ok(v) => {
                            for (dir, files, written) in v {
                                let _ = tx.send(crate::event::AppEvent::Notice(format!(
                                    "{}: {files} files, {written} written",
                                    dir.display()
                                )));
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(crate::event::AppEvent::Error(format!(
                                "memories were not exported: {e}"
                            )));
                        }
                    }
                });
            }
            Command::Organize => {
                let api = self.api_client.clone();
                let model = self.active_model.clone();
                let _ = tx.send(crate::event::AppEvent::Notice(
                    "Filing notes under topic branches (the model is asked in batches; \
                     this can take a few minutes)."
                        .into(),
                ));
                tokio::spawn(async move {
                    let (mut notes, mut branches) = (0, 0);
                    let mut idle_passes = 0;
                    for _ in 0..30 {
                        match svc.organize(&api, model.clone()).await {
                            Ok(f) => {
                                notes += f.notes;
                                branches += f.branches;
                                if f.offered == 0 || f.unsorted == 0 {
                                    break;
                                }
                                // nothing filed twice running: the rest is left to later
                                idle_passes = if f.notes == 0 { idle_passes + 1 } else { 0 };
                                if idle_passes >= 2 {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(crate::event::AppEvent::Error(format!(
                                    "memories were not filed: {e}"
                                )));
                                break;
                            }
                        }
                    }
                    let _ = tx.send(crate::event::AppEvent::Notice(format!(
                        "Filed {notes} notes, made {branches} branches (/memory export writes the files; \
                         the memory tool's toc shows the tree)."
                    )));
                });
            }
            Command::Disable => {
                self.memory = None;
                self.memory_disabled_reason =
                    Some("/memory disable, until chatus is restarted".into());
                self.messages.push(crate::app::ChatEntry::System(
                    "Memory is off until chatus is restarted.".into(),
                ));
            }
        }
    }

    pub fn toggle_thinking(&mut self) {
        self.show_thinking = !self.show_thinking;
    }

    /// The model is working or waits for an answer from the user.
    pub fn busy(&self) -> bool {
        self.turn_busy
            || self.waiting_for_response
            || !self.pending_tool_calls.is_empty()
            || self.pending_permission.is_some()
            || self.subagents_pending > 0
    }

    /// Nothing is going on: a new request may be sent.
    pub fn idle(&self) -> bool {
        !self.busy() && !self.compaction_blocks_input()
    }

    fn turn_tx(&self) -> TurnTx {
        TurnTx {
            turn: self.turn,
            tx: self.event_tx.clone(),
        }
    }

    /// Stop the work in progress, if any, and leave the conversation valid.
    /// What was already shown of the reply is kept.
    pub fn stop_turn(&mut self) {
        self.end_live(crate::live::Outcome::Stopped);
        self.preempt_maintenance();
        self.discard_compaction();
        self.turn += 1;
        self.turn_tasks.abort_all();
        while self.turn_tasks.try_join_next().is_some() {}
        // A half-received tool call must not run.
        self.assembling_tool_calls.clear();
        let len = self.conversation.len();
        if !self.streaming_buffer.is_empty() {
            self.finalize_response();
            let blank = |m: &Message| m.content.as_deref().is_none_or(|c| c.trim().is_empty());
            if self.conversation.len() > len && self.conversation.last().is_some_and(blank) {
                self.conversation.pop(); // only thinking
                self.usage_conv_len = len;
            }
        }
        self.reasoning_buffer.clear();
        self.reasoning_open = false;
        self.waiting_for_response = false;
        self.streaming_reply = false;
        self.events.quick = None;
        self.turn_busy = false;
        self.pending_tool_calls.clear();
        self.seamless_retry = None;
        self.pending_permission = None;
        self.permission_queue.clear();
        self.running_tool = None;
        self.wait_cancel = None;
        self.tool_output_buffer.clear();
        self.tool_output_lines = 0;
        self.subagent_states.clear();
        self.subagents_pending = 0;
        self.subagent_call_id = None;
        for m in &mut self.messages {
            if let ChatEntry::ToolCall { status, .. } = m
                && status == "pending"
            {
                *status = "denied".into();
            }
        }
        self.answer_open_tool_calls("Stopped by the user; no result.");
    }

    /// Every tool call in the conversation needs a result.
    pub(crate) fn answer_open_tool_calls(&mut self, text: &str) {
        let Some(at) = self
            .conversation
            .iter()
            .rposition(|m| m.role == "assistant" && m.tool_calls.is_some())
        else {
            return;
        };
        let mut end = at + 1;
        while self.conversation.get(end).is_some_and(|m| m.role == "tool") {
            end += 1;
        }
        let calls = self.conversation[at].tool_calls.clone().unwrap_or_default();
        for tc in calls {
            let answered = self.conversation[at + 1..end]
                .iter()
                .any(|m| m.tool_call_id.as_ref() == Some(&tc.id));
            if !answered {
                self.conversation.insert(
                    end,
                    Message {
                        role: "tool".into(),
                        content: Some(text.into()),
                        tool_calls: None,
                        tool_call_id: Some(tc.id),
                        reasoning_content: None,
                    },
                );
                end += 1;
            }
        }
    }

    /// Ctrl+C while busy.
    pub fn abort_streaming(&mut self) {
        self.stop_turn();
        self.unqueue_input();
        self.messages.push(ChatEntry::System("Stopped.".into()));
        self.auto_hold("the turn was stopped");
    }

    pub fn handle_stream_failed(&mut self, error: String) {
        self.end_live(crate::live::Outcome::Failed);
        if crate::api::client::backend_gone(&error) {
            self.relearn_when_back();
        }
        if error.contains(crate::api::wire::CARRY_OVER) && self.streaming_buffer.is_empty() {
            self.waiting_for_response = false;
            self.prompt_progress = None;
            self.server_wait = None;
            if !self.carry_over() {
                self.messages.push(ChatEntry::System(format!(
                    "The server does not hold this chat's compaction, and no checkpoint of this \
                     chat stands in for it: the whole history ({} messages) goes out, and the \
                     server summarises it from the start. On a long chat that takes hours; a \
                     new chat does not wait for it.",
                    self.conversation.len()
                )));
            }
            self.request_next();
            return;
        }
        // A server that compacts the conversation itself knows it by its
        // messages: whatever went wrong, it gets the same history again.
        let oversize = std::mem::take(&mut self.oversize_sent);
        let refused = crate::api::client::server_takes_oversize()
            && crate::compact::is_context_overflow(&error);
        if (oversize || refused) && self.streaming_buffer.is_empty() {
            if refused {
                self.learn_request_overflow(&error);
            }
            self.seamless_refused(&error);
            return;
        }
        // Our estimate said it fits, the server says not: with its count the
        // next request compacts or drops older detail first. Once a reply.
        if crate::compact::is_context_overflow(&error)
            && !self.overflow_retried
            && self.streaming_buffer.is_empty()
            && let Some(n) = self.learn_request_overflow(&error)
        {
            self.overflow_retried = true;
            self.waiting_for_response = false;
            self.prompt_progress = None;
            self.server_wait = None;
            self.messages.push(ChatEntry::System(format!(
                "The request did not fit the model's context ({} tokens): making room and \
                 sending it again.",
                crate::api::context::short(n),
            )));
            self.request_next();
            return;
        }
        self.auto.failed(&error);
        self.stop_turn();
        self.unqueue_input();
        self.messages
            .push(ChatEntry::System(format!("Error: {error}")));
        if let Some(hint) = self.effort_refused_hint(&error) {
            self.messages.push(ChatEntry::System(hint));
        }
    }

    /// Alt+Enter: while the model works, the message goes into its very next
    /// request; otherwise the same as Enter.
    pub fn send_now(&mut self) {
        let input = trim_message(&self.input_buffer);
        if input.is_empty()
            || input.trim_start().starts_with('/')
            || !self.busy()
            || self.compaction_blocks_input()
        {
            self.submit_message();
            return;
        }
        let input = input.to_string();
        self.input_buffer.clear();
        self.input_cursor = 0;
        self.scroll_top = None;
        self.history.push(&input);
        self.steer_input.push(input);
    }

    /// Interrupt the current foreground turn and submit pending chat text in one request.
    pub fn send_queue_now(&mut self) {
        let draft = trim_message(&self.input_buffer);
        if self.queued_input.is_empty() && self.steer_input.is_empty() {
            if draft.is_empty() {
                return;
            }
            if self.idle() || draft.trim_start().starts_with('/') {
                self.submit_message();
                return;
            }
        }
        let mut messages = std::mem::take(&mut self.steer_input);
        messages.append(&mut self.queued_input);
        // Slash commands use their own dispatcher. Leave one in the editor
        // when sending an existing queue rather than passing it to the model.
        if !draft.is_empty() && !draft.trim_start().starts_with('/') {
            self.history.push(draft);
            messages.push(draft.to_string());
            self.input_buffer.clear();
            self.input_cursor = 0;
        }
        if !self.idle() {
            let was_compacting = self.compaction.is_some();
            self.stop_turn();
            if was_compacting {
                self.compacted_since_reply = true;
            }
            self.messages.push(ChatEntry::System(
                "Interrupted to send queued input.".into(),
            ));
        }
        self.scroll_top = None;
        let text = messages.join("\n\n");
        self.send_user_text(text.clone(), ChatEntry::User(text));
    }

    /// A user turn's text: with the current time in front when
    /// `[defaults] timestamp_messages` is on.
    pub fn stamp(&self, text: String) -> String {
        if self.config.defaults.timestamp_messages {
            crate::system_prompt::stamped(&text)
        } else {
            text
        }
    }

    /// Queued messages go into the model's next request instead of waiting
    /// for the turn to end, as if sent with Alt+Enter.
    pub fn promote_queued(&mut self) {
        if self.busy() && !self.compaction_blocks_input() {
            self.steer_input.append(&mut self.queued_input);
        }
    }

    /// Before a request goes out (all tool results are in): add the
    /// Alt+Enter messages as user turns.
    pub fn inject_steer(&mut self) {
        for text in std::mem::take(&mut self.steer_input) {
            self.voice.quick = text.ends_with(crate::voice::MORE);
            self.messages.push(ChatEntry::User(text.clone()));
            self.conversation.push(Message {
                role: "user".into(),
                content: Some(self.stamp(text)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
    }

    /// Put queued messages back in the input line.
    pub fn unqueue_input(&mut self) {
        if self.queued_input.is_empty() && self.steer_input.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.steer_input);
        parts.append(&mut self.queued_input);
        if !self.input_buffer.trim().is_empty() {
            parts.push(std::mem::take(&mut self.input_buffer));
        }
        self.set_input(parts.join("\n"));
    }

    /// Called after every event: once idle, send what has been waiting.
    pub fn on_idle(&mut self) {
        self.auto_observe();
        if !self.idle() || self.should_quit {
            return;
        }
        if !self.steer_input.is_empty() {
            // The reply ended before a next request: send them now.
            let text = std::mem::take(&mut self.steer_input).join("\n\n");
            self.send_user_text(text.clone(), ChatEntry::User(text));
        } else if !self.queued_input.is_empty() {
            let text = std::mem::take(&mut self.queued_input).join("\n\n");
            self.send_user_text(text.clone(), ChatEntry::User(text));
        } else if self.push_background_results() {
            self.request_next();
        }
    }

    /// Add finished background tasks to the conversation; false if none.
    /// Also called before every request (`request_next`), so a result that
    /// comes in while the model is working reaches it at its next step.
    pub fn push_background_results(&mut self) -> bool {
        let completed = self.bg_tasks.drain_completed();
        let any = !completed.is_empty();
        for r in completed {
            let status = if r.success { "completed" } else { "failed" };
            let fitted = self.fit_tool_output_for(r.result.clone(), &r.label, Some(&r.tool_name));
            let content = crate::tools::handover::Done {
                label: &r.label,
                tool: &r.tool_name,
                status,
                elapsed: r.elapsed,
                meta: &r.meta,
                full: &r.result,
                fitted: &fitted,
                at: Some(crate::system_prompt::now_to_the_second()),
            }
            .message();
            self.conversation.push(Message {
                role: "system".into(),
                content: Some(content.clone()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
            self.messages
                .push(ChatEntry::System(display_head(&content, 30)));
        }
        any
    }

    /// A background task ended: keep its result for the model and write
    /// its handover record.
    pub fn background_done(&mut self, label: &str, result: String, success: bool) {
        let running = self
            .bg_tasks
            .get(label)
            .is_some_and(|t| t.status == crate::tools::background::BackgroundTaskStatus::Running);
        if !running {
            return; // cancelled meanwhile: its record says so already
        }
        let elapsed = self.bg_tasks.get(label).map(|t| t.started_at.elapsed());
        let status = if success { "completed" } else { "failed" };
        let _ = self.write_task_record(label, status, elapsed, Some(&result));
        self.bg_tasks.complete(label, result, success);
        // on_idle, or the next request, passes it on to the model.
    }

    /// (Re)write a task's handover record. Returns a note for the tool
    /// result: its path, or why it could not be written.
    /// A background task's output or progress report: kept for bg_status
    /// and the header, and in its record, written again at most once a
    /// minute while it runs (so `cat` shows where an agent is).
    pub fn background_output(&mut self, label: &str, chunk: String) {
        if let Some(log) = self.bg_tasks.get(label).and_then(|t| t.meta.log.clone())
            && let Err(e) = crate::tools::tasklog::append_log(&log, &chunk)
        {
            // Once: the task goes on without a log.
            self.messages.push(ChatEntry::System(format!(
                "Could not write {}: {e}",
                log.display()
            )));
            if let Some(t) = self.bg_tasks.tasks_mut().get_mut(label) {
                t.meta.log = None;
            }
        }
        self.bg_tasks.append_output(label, chunk);
        let due = self.bg_tasks.get(label).is_some_and(|t| {
            t.meta.record.is_some()
                && t.status == crate::tools::background::BackgroundTaskStatus::Running
                && t.meta
                    .recorded
                    .is_none_or(|w| w.elapsed() >= std::time::Duration::from_secs(60))
        });
        if due {
            if let Some(t) = self.bg_tasks.tasks_mut().get_mut(label) {
                t.meta.recorded = Some(std::time::Instant::now());
            }
            self.write_task_record(label, "running", None, None);
        }
    }

    pub fn write_task_record(
        &mut self,
        label: &str,
        status: &str,
        elapsed: Option<std::time::Duration>,
        result: Option<&str>,
    ) -> String {
        let Some(t) = self.bg_tasks.get(label) else {
            return String::new();
        };
        let Some(path) = t.meta.record.clone() else {
            return String::new();
        };
        // The index: when it starts and when it ends, not at each
        // progress rewrite (those set `recorded` first).
        if status != "running" || t.meta.recorded.is_none() {
            let e = crate::tools::background::entry_of(t, status, elapsed, result);
            if let Err(err) = crate::tools::tasklog::save(&self.project_dir, &e) {
                self.messages.push(ChatEntry::System(format!(
                    "Could not add {label} to {}: {err}",
                    crate::tools::tasklog::index_path(&self.project_dir).display()
                )));
            }
        }
        let written = crate::tools::handover::Record {
            label,
            tool: &t.tool_name,
            arguments: &t.arguments,
            meta: &t.meta,
            status,
            elapsed,
            result,
            progress: &t.output_chunks,
        }
        .write(&path);
        match written {
            Ok(()) => format!(" Record: {}", path.display()),
            Err(e) => {
                let note = format!("Could not write {}: {e}", path.display());
                self.messages.push(ChatEntry::System(note.clone()));
                if let Some(t) = self.bg_tasks.tasks_mut().get_mut(label) {
                    t.meta.record = None;
                }
                format!(" ({note})")
            }
        }
    }

    pub fn todo_tool_definitions(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: "todo".into(),
                description: "Task list shown to the user: items replaces the list, done marks \
                              an item complete (0-based index), clear empties it."
                    .into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "items": {"type": "array", "items": {"type": "string"}},
                        "done": {"type": "integer"},
                        "clear": {"type": "boolean"}
                    }
                }),
            },
        }]
    }

    pub fn current_task(&self) -> Option<usize> {
        self.todo_items.iter().position(|item| !item.done)
    }

    pub fn handle_todo_tool(&mut self, arguments: &str) -> String {
        #[derive(serde::Deserialize)]
        struct TodoArgs {
            items: Vec<String>,
        }
        match serde_json::from_str::<TodoArgs>(arguments) {
            Ok(args) => {
                let count = args.items.len();
                self.todo_items = args
                    .items
                    .into_iter()
                    .map(|text| TodoItem { text, done: false })
                    .collect();
                format!("Added {count} items")
            }
            Err(e) => format!("Invalid todo arguments: {e}"),
        }
    }

    pub fn handle_todo_complete(&mut self, arguments: &str) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        struct CompleteArgs {
            index: usize,
        }
        match serde_json::from_str::<CompleteArgs>(arguments) {
            Ok(args) => {
                if let Some(item) = self.todo_items.get_mut(args.index) {
                    item.done = true;
                    Ok(format!("Completed: {}", item.text))
                } else {
                    Err(format!(
                        "Invalid todo index: {} (there are {}, counted from 0)",
                        args.index,
                        self.todo_items.len()
                    ))
                }
            }
            Err(e) => Err(format!("Invalid todo_complete arguments: {e}")),
        }
    }

    pub fn handle_wipe_todo(&mut self) -> String {
        self.todo_items.clear();
        "Todo list cleared".into()
    }

    #[cfg(not(tarpaulin_include))]
    pub(crate) fn start_streaming(&mut self) {
        self.preempt_maintenance();
        self.request_seq += 1;
        let id = self.request_seq;
        self.oversize_sent = false;
        self.last_token_usage = None;
        self.waiting_for_response = true;
        self.streaming_reply = true;
        self.prompt_progress = None;
        self.request_sent = Some(std::time::Instant::now());
        self.auto.progress = std::time::Instant::now();
        self.server_wait = None;
        self.turn_busy = true;
        self.streaming_token_count = 0;
        self.loop_guard = crate::loop_guard::LoopGuard::new(
            self.config.thinking.max_chars,
            self.config.thinking.loop_guard,
        );
        self.inline_think = false;
        let built = std::time::Instant::now();
        let request = self.conversation_request(None);
        self.end_live(crate::live::Outcome::Stopped);
        self.live = Some(crate::live::Live::new(false, built.elapsed()));
        let tx = self.turn_tx();
        let client = ApiClient::new(self.api_client.server().clone());
        while self.turn_tasks.try_join_next().is_some() {}
        self.stream_task = Some(self.turn_tasks.spawn(async move {
            let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
            let forward = async {
                while let Some(event) = stream_rx.recv().await {
                    tx.send(AppEvent::Stream(id, event));
                }
            };
            let work = async { tokio::join!(client.chat_stream(request, stream_tx), forward) };
            let error = match crate::guard::caught(work).await {
                Ok((sent, ())) => sent.err().map(|e| format!("{e:#}")),
                Err(e) => Some(e),
            };
            if let Some(e) = error {
                tx.send(AppEvent::StreamFailed(id, e));
            }
        }));
    }

    /// The request of this turn is over: keep where its time went.
    pub(crate) fn end_live(&mut self, outcome: crate::live::Outcome) {
        if let Some(live) = self.live.take() {
            let completion = self
                .last_token_usage
                .as_ref()
                .map(|u| u64::from(u.completion_tokens));
            self.last_live = Some(live.finish(outcome, completion));
        }
    }

    /// What the header's live line learns from a stream event.
    pub(crate) fn live_signal(&self, event: &StreamEvent) -> Option<crate::live::Signal> {
        use crate::live::Signal;
        Some(match event {
            StreamEvent::Sent { sent, total } => Signal::Sent {
                sent: *sent,
                total: *total,
            },
            StreamEvent::Accepted => Signal::Accepted,
            StreamEvent::Beat => Signal::Beat,
            StreamEvent::ServerWait(s) => Signal::ServerWait(*s),
            StreamEvent::PromptProgress(pp) => Signal::Progress(*pp),
            StreamEvent::Reasoning(_) => Signal::Thinking,
            StreamEvent::Token(_) if self.inline_think => Signal::Thinking,
            StreamEvent::Token(_) => Signal::Answering,
            StreamEvent::ToolCallDelta(d) => {
                Signal::Calling(d.function.as_ref().and_then(|f| f.name.clone()))
            }
            StreamEvent::Usage(_) | StreamEvent::ServerContext(_) | StreamEvent::Done => {
                return None;
            }
        })
    }

    pub fn handle_stream_event(&mut self, event: StreamEvent) {
        if self.live.is_some()
            && !matches!(event, StreamEvent::Token(_))
            && let Some(signal) = self.live_signal(&event)
            && let Some(live) = self.live.as_mut()
        {
            live.feed(signal);
        }
        match event {
            StreamEvent::Reasoning(text) => {
                // Shown through the existing <think> handling; kept apart
                // for the conversation (see finalize_response).
                self.waiting_for_response = false;
                self.streaming_token_count += 1;
                if !self.reasoning_open {
                    self.streaming_buffer.push_str("<think>");
                    self.reasoning_open = true;
                }
                self.streaming_buffer.push_str(&text);
                self.reasoning_buffer.push_str(&text);
                if let Some(verdict) = self.loop_guard.feed(&text) {
                    self.cut_thinking(verdict);
                }
            }
            StreamEvent::Token(text) => {
                self.waiting_for_response = false;
                self.streaming_token_count += 1;
                self.close_reasoning();
                self.streaming_buffer.push_str(&text);
                let thinking = self.inline_thinking(&text);
                // after `inline_thinking`, which knows whether this is
                // inside <think>
                if let Some(live) = self.live.as_mut() {
                    live.feed(if self.inline_think || thinking {
                        crate::live::Signal::Thinking
                    } else {
                        crate::live::Signal::Answering
                    });
                }
                if thinking && let Some(verdict) = self.loop_guard.feed(&text) {
                    self.cut_thinking(verdict);
                }
            }
            StreamEvent::ToolCallDelta(delta) => {
                self.waiting_for_response = false;
                self.close_reasoning();
                let entry = self
                    .assembling_tool_calls
                    .entry(delta.index)
                    .or_insert_with(|| ToolCall {
                        id: String::new(),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: String::new(),
                            arguments: String::new(),
                        },
                    });
                if let Some(id) = delta.id {
                    entry.id = id;
                }
                if let Some(ref fc) = delta.function {
                    if let Some(ref name) = fc.name {
                        entry.function.name.push_str(name);
                    }
                    if let Some(ref args) = fc.arguments {
                        entry.function.arguments.push_str(args);
                    }
                }
            }
            StreamEvent::ServerWait(secs) => {
                if self.waiting_for_response {
                    self.server_wait = Some(secs);
                }
            }
            // only the header's line (above)
            StreamEvent::Sent { .. } | StreamEvent::Accepted | StreamEvent::Beat => {}
            StreamEvent::ServerContext(n) => self.learn_server_context(n),
            StreamEvent::PromptProgress(pp) => {
                if self.waiting_for_response {
                    self.server_wait = None;
                    self.prompt_progress = Some(pp);
                }
            }
            StreamEvent::Usage(usage) => {
                // Real numbers win over the chars/4 estimate, whichever order
                // Usage and Done arrive in (strata sends usage after Done).
                self.context_used = Some((
                    u64::from(usage.prompt_tokens + usage.completion_tokens),
                    false,
                ));
                if usage.speed.is_some() {
                    self.last_speed = usage.speed;
                }
                // strata sends the usage after the end
                if self.live.is_none()
                    && let Some(s) = self.last_live.as_mut().filter(|s| !s.warm)
                {
                    s.recount(u64::from(usage.completion_tokens));
                }
                self.last_token_usage = Some(usage);
            }
            StreamEvent::Done => {
                self.loop_cuts = 0;
                self.end_live(crate::live::Outcome::Done);
                self.finalize_response();
            }
        }
    }

    pub(crate) fn finalize_response(&mut self) {
        self.waiting_for_response = false;
        self.streaming_reply = false;
        self.events.quick = None; // the first reply to an event is over
        self.served_revision = Some(self.context_revision);
        // Reset thinking state in case stream ended mid-think
        self.in_thinking = false;
        self.thinking_buffer.clear();

        // If the server didn't provide usage stats (e.g. Ollama streaming),
        // build approximate usage from what we can observe.
        if self.last_token_usage.is_none() && self.streaming_token_count > 0 {
            // No count for this request: a reply cut short (Ctrl+C, queued
            // input, an event) or a server that sends none. The server's
            // last count still holds, with what came after it estimated on
            // top. Estimating the whole conversation instead called a 50k
            // prompt on a seamless server 23M tokens (its 28,000 local
            // messages), and the next request "larger than the context".
            // On a seamless server, without a count there is nothing to
            // estimate from (see `estimate_context`): leave it unknown.
            let counted = self.server_counted();
            if counted || !crate::api::client::seamless_on() {
                let prompt_estimate = self.estimate_prompt_tokens().min(u64::from(u32::MAX)) as u32;
                let completion = self.streaming_token_count;
                self.last_token_usage = Some(Usage {
                    prompt_tokens: prompt_estimate,
                    completion_tokens: completion,
                    total_tokens: prompt_estimate.saturating_add(completion),
                    prompt_tokens_details: None,
                    speed: None,
                });
                if !counted {
                    self.context_used =
                        Some((u64::from(prompt_estimate.saturating_add(completion)), true));
                }
            }
        } else if let Some(ref u) = self.last_token_usage {
            self.context_used = Some((u64::from(u.prompt_tokens + u.completion_tokens), false));
        }

        if self.reasoning_open {
            self.streaming_buffer.push_str("</think>");
            self.reasoning_open = false;
        }
        let mut reply_content: Option<String> = None;
        let mut reply_reasoning: Option<String> = None;
        if !self.streaming_buffer.is_empty() {
            let text = std::mem::take(&mut self.streaming_buffer);
            let assistant_content = self.show_streamed(&text);

            // Reasoning that arrived in its own field (strata, llama.cpp) goes
            // back in `reasoning_content`; inline <think> text stays in the
            // content as the server produced it.
            let reasoning = std::mem::take(&mut self.reasoning_buffer);
            let (content, archived) = if reasoning.is_empty() {
                (text.clone(), text)
            } else {
                let visible = trim_message(&assistant_content).to_string();
                (visible.clone(), visible)
            };
            reply_content = Some(content);
            reply_reasoning = (!reasoning.is_empty()).then_some(reasoning);
            self.archive_reply(archived);
        }
        self.finish_reply(reply_content, reply_reasoning);
    }

    /// Show a streamed reply: its `<think>` parts as thinking, the rest as
    /// the answer. Returns the answer.
    pub(crate) fn show_streamed(&mut self, text: &str) -> String {
        let mut remaining = text;
        let mut assistant_content = String::new();

        while !remaining.is_empty() {
            if let Some(think_start) = remaining.find("<think>") {
                // Content before <think> is assistant text
                let before = &remaining[..think_start];
                if !before.trim().is_empty() {
                    assistant_content.push_str(before);
                }

                remaining = &remaining[think_start + "<think>".len()..];

                if let Some(think_end) = remaining.find("</think>") {
                    let thinking = &remaining[..think_end];
                    if !thinking.trim().is_empty() {
                        self.messages.push(ChatEntry::Thinking {
                            content: trim_message(thinking).to_string(),
                            collapsed: false,
                        });
                    }
                    remaining = &remaining[think_end + "</think>".len()..];
                } else {
                    // Unclosed think tag — treat rest as thinking
                    if !remaining.trim().is_empty() {
                        self.messages.push(ChatEntry::Thinking {
                            content: trim_message(remaining).to_string(),
                            collapsed: false,
                        });
                    }
                    remaining = "";
                }
            } else {
                assistant_content.push_str(remaining);
                remaining = "";
            }
        }

        if !assistant_content.trim().is_empty() {
            self.messages.push(ChatEntry::Assistant(
                trim_message(&assistant_content).to_string(),
            ));
        }
        assistant_content
    }

    /// Archive the text of a reply in the memory DB.
    fn archive_reply(&mut self, archived: String) {
        if let (Some(svc), Some(sid)) = (&self.memory, self.memory_session_id) {
            let final_text = archived;
            if !final_text.trim().is_empty() {
                let svc = svc.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = svc.archive_turn(sid, "assistant", final_text).await {
                        let _ = tx.send(crate::event::AppEvent::Error(format!(
                            "memory: archiving the reply failed: {e}"
                        )));
                    }
                });
            }
        }
    }

    /// The rest of a reply: into the conversation, then its tool calls.
    fn finish_reply(&mut self, reply_content: Option<String>, reply_reasoning: Option<String>) {
        self.maybe_checkpoint();
        // One assistant message per reply: text, reasoning and tool calls.
        let mut reply_content = reply_content;
        let mut tool_calls: Vec<ToolCall> = if self.assembling_tool_calls.is_empty() {
            Vec::new()
        } else {
            let mut calls: Vec<(u32, ToolCall)> = self.assembling_tool_calls.drain().collect();
            calls.sort_by_key(|(idx, _)| *idx);
            calls.into_iter().map(|(_, tc)| tc).collect()
        };
        if tool_calls.is_empty()
            && let Some((text, calls)) = self.bare_tool_calls(reply_content.as_deref())
        {
            self.messages.push(ChatEntry::System(
                "The model called a deferred tool by its own name: running it through use_tool."
                    .into(),
            ));
            reply_content = Some(text);
            tool_calls = calls;
        }
        if !tool_calls.is_empty() {
            self.conversation.push(Message {
                role: "assistant".into(),
                content: reply_content.filter(|c| !c.trim().is_empty()),
                tool_calls: Some(tool_calls.clone()),
                tool_call_id: None,
                reasoning_content: reply_reasoning,
            });
        } else if reply_content.is_some() || reply_reasoning.is_some() {
            self.conversation.push(Message {
                role: "assistant".into(),
                content: reply_content,
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: reply_reasoning,
            });
        }

        // The usage of this reply covers the conversation up to here.
        self.usage_conv_len = self.conversation.len();
        self.compacted_since_reply = false;
        self.overflow_retried = false;
        self.seamless_retry = None;

        self.turn_busy = !tool_calls.is_empty();
        let waits = |t: &&ToolCall| t.function.name == crate::autonomy::NEXT_CYCLE;
        self.auto
            .count_tools(tool_calls.len() - tool_calls.iter().filter(waits).count());
        if !tool_calls.is_empty() {
            self.pending_tool_calls = tool_calls;
            self.process_next_tool_call();
        }
    }

    fn bare_tool_calls(&self, reply: Option<&str>) -> Option<(String, Vec<ToolCall>)> {
        let reply = reply.filter(|r| r.contains("<tool_call>"))?;
        let seq = self.request_seq;
        crate::tools::bare_call::read(
            &self.catalog(Scope::Main),
            reply,
            |name| self.mcp_tool_map.get(name).map(|(_, tool)| tool.clone()),
            |i| format!("call_bare_{seq}_{i}"),
        )
    }

    pub fn process_next_tool_call(&mut self) {
        let Some(mut tc) = self.pending_tool_calls.first().cloned() else {
            if self.turn_cannot_end() {
                return;
            }
            self.request_next();
            return;
        };
        let tx = self.turn_tx();
        match self.catalog(Scope::Main).unwrap_use_tool(&tc) {
            Ok(Some(inner)) => {
                tc = inner;
                self.pending_tool_calls[0] = tc.clone();
            }
            Ok(None) => {}
            Err(e) => {
                self.pending_tool_calls.remove(0);
                self.messages.push(ChatEntry::ToolCall {
                    name: crate::tools::catalog::USE_TOOL.into(),
                    command: crate::tools::policy::display("use_tool", &tc.function.arguments),
                    status: "invalid".into(),
                });
                tx.send(AppEvent::ToolResult {
                    tool_call_id: tc.id,
                    result: e,
                    success: false,
                });
                return;
            }
        }
        let (gate_tool, gate_args) = App::gate_target(&tc.function.name, &tc.function.arguments);
        let name = if gate_tool != tc.function.name {
            format!("{} → {gate_tool}", tc.function.name)
        } else {
            tc.function.name.clone()
        };
        let display = crate::tools::policy::display(&gate_tool, &gate_args);
        match self.decide(&gate_tool, &gate_args) {
            Decision::Allow => {
                self.messages.push(ChatEntry::ToolCall {
                    name,
                    command: display,
                    status: "allowed".into(),
                });
                self.execute_tool_call(tc);
            }
            Decision::Ask { key, display } => {
                self.messages.push(ChatEntry::ToolCall {
                    name,
                    command: display.clone(),
                    status: "pending".into(),
                });
                self.ask_permission(PendingPermission {
                    tool_name: tc.function.name.clone(),
                    command: display,
                    tool_call_id: tc.id.clone(),
                    arguments: tc.function.arguments.clone(),
                    key,
                    caller: Caller::Main,
                });
            }
            Decision::Deny(reason) => {
                self.pending_tool_calls.remove(0);
                tx.send(AppEvent::ToolResult {
                    tool_call_id: tc.id,
                    result: reason,
                    success: false,
                });
            }
        }
    }

    #[cfg(not(tarpaulin_include))]
    fn execute_tool_call(&mut self, tc: ToolCall) {
        self.pending_tool_calls.remove(0);
        // Claude Code / Codex tasks take minutes: run them as bg_run would.
        let tc = if self.runs_in_background(&tc.function.name) {
            self.as_background(tc)
        } else {
            tc
        };

        let tool_name = tc.function.name.clone();
        self.running_tool = Some((tool_name.clone(), std::time::Instant::now()));
        let arguments = tc.function.arguments.clone();
        let call_id = tc.id.clone();
        let tx = self.turn_tx();

        if let Some((result, success)) = self.run_state_tool(&tool_name, &arguments, Scope::Main) {
            tx.send(AppEvent::ToolResult {
                tool_call_id: call_id,
                result,
                success,
            });
            return;
        }

        match tool_name.as_str() {
            "bg_run" => {
                // Permission for the tool it starts was decided in
                // process_next_tool_call.
                let args = match crate::tools::background::BgRunTool::parse_args(&arguments) {
                    Ok(a) => a,
                    Err(e) => {
                        tx.send(AppEvent::ToolResult {
                            tool_call_id: call_id,
                            result: e,
                            success: false,
                        });
                        return;
                    }
                };
                let inner_tool = args.tool.clone();
                if inner_tool == "subagent" && !self.subagents_on() {
                    tx.send(AppEvent::ToolResult {
                        tool_call_id: call_id,
                        result: self.subagents_off_message(),
                        success: false,
                    });
                    return;
                }
                let inner_args_str = args.arguments.to_string();
                let label = args.label.clone();
                let started = chrono::Local::now();
                let record =
                    crate::tools::handover::record_path(&self.project_dir, &label, started);
                let mut tags: Vec<String> = Vec::new();
                for t in &args.tags {
                    let t = t.trim().trim_start_matches('#').to_string();
                    if !t.is_empty() && !tags.contains(&t) && tags.len() < 8 {
                        tags.push(t);
                    }
                }
                let meta = crate::tools::background::TaskMeta {
                    handover: args.handover.clone().filter(|h| !h.trim().is_empty()),
                    log: Some(crate::tools::tasklog::log_path(&record)),
                    record: Some(record),
                    started: Some(started),
                    recorded: None,
                    tags,
                    cycle: (self.auto.cycle > 0).then_some(self.auto.cycle),
                };
                let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<()>();
                let task = crate::tools::background::BackgroundTask {
                    label: label.clone(),
                    tool_name: inner_tool.clone(),
                    arguments: inner_args_str.clone(),
                    status: crate::tools::background::BackgroundTaskStatus::Running,
                    output_chunks: vec![],
                    result: None,
                    success: None,
                    started_at: std::time::Instant::now(),
                    finished_at: None,
                    abort_tx: Some(abort_tx),
                    acknowledged: false,
                    meta,
                };
                if let Err(e) = self.bg_tasks.insert(task) {
                    tx.send(AppEvent::ToolResult {
                        tool_call_id: call_id,
                        result: e,
                        success: false,
                    });
                    return;
                }
                let record = self.write_task_record(&label, "running", None, None);
                self.spawn_background_tool(
                    label.clone(),
                    inner_tool.clone(),
                    inner_args_str.clone(),
                    self.event_tx.clone(),
                    abort_rx,
                );
                tx.send(AppEvent::ToolResult {
                    tool_call_id: call_id,
                    result: format!(
                        "Background task '{label}' started ({inner_tool}: {}). Its result \
                         comes back on its own when it is done: do not wait or poll for it. \
                         bg_status shows progress.{record}",
                        crate::tools::policy::display(&inner_tool, &inner_args_str)
                    ),
                    success: true,
                });
                return;
            }
            "subagent" if !self.subagents_on() => {
                tx.send(AppEvent::ToolResult {
                    tool_call_id: call_id,
                    result: self.subagents_off_message(),
                    success: false,
                });
                return;
            }
            "subagent" => {
                match crate::subagent::parse_args(&arguments) {
                    Ok(args) => {
                        self.subagent_call_id = Some(call_id);
                        self.subagents_pending = args.agents.len();
                        self.subagent_states = args
                            .agents
                            .iter()
                            .enumerate()
                            .map(|(i, spec)| {
                                crate::subagent::SubagentState::new(
                                    i,
                                    spec.system.as_deref(),
                                    &spec.prompt,
                                )
                            })
                            .collect();
                        for i in 0..self.subagent_states.len() {
                            self.start_subagent_streaming(i);
                        }
                        for state in &self.subagent_states {
                            let prompt_preview = state
                                .conversation
                                .last()
                                .and_then(|m| m.content.as_deref())
                                .unwrap_or("");
                            self.messages.push(ChatEntry::SubagentOutput {
                                index: state.index,
                                text: format!("Started ({})", prompt_preview),
                            });
                        }
                    }
                    Err(e) => {
                        tx.send(AppEvent::ToolResult {
                            tool_call_id: call_id,
                            result: e,
                            success: false,
                        });
                    }
                }
                return;
            }
            _ => {}
        }

        self.spawn_tool_runner(tc, None);
    }

    #[cfg(not(tarpaulin_include))]
    fn spawn_tool_runner(&mut self, tc: ToolCall, agent: Option<usize>) {
        self.auto.progress = std::time::Instant::now();
        let env = self.exec_env();
        let tx = self.turn_tx();
        // A call that only waits may be ended by an urgent event.
        let cancel = (agent.is_none()
            && crate::app_events::only_waits(&tc.function.name, &tc.function.arguments))
        .then(|| {
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
            self.wait_cancel = Some(cancel_tx);
            cancel_rx
        });
        self.turn_tasks.spawn(async move {
            let name = &tc.function.name;
            let (output_tx, mut output_rx) = mpsc::unbounded_channel();
            let run = crate::tools::exec::run(
                name,
                &tc.function.arguments,
                &env,
                (name == "shell").then_some(output_tx),
            );
            let forward = async {
                while let Some(chunk) = output_rx.recv().await {
                    tx.send(AppEvent::ToolOutputChunk { agent, chunk });
                }
            };
            let work = async { tokio::join!(run, forward) };
            // Ending it drops the run: its processes are killed with it.
            let ((result, success), ()) = match cancel {
                Some(cancel_rx) => tokio::select! {
                    r = work => r,
                    Ok(()) = cancel_rx => ((crate::app_events::WAIT_ENDED.to_string(), true), ()),
                },
                None => work.await,
            };
            let event = match agent {
                Some(index) => AppEvent::SubagentToolResult {
                    index,
                    tool_call_id: tc.id,
                    result,
                    success,
                },
                None => AppEvent::ToolResult {
                    tool_call_id: tc.id,
                    result,
                    success,
                },
            };
            tx.send(event);
        });
    }

    #[cfg(not(tarpaulin_include))]
    fn spawn_background_tool(
        &self,
        label: String,
        tool_name: String,
        arguments: String,
        tx: mpsc::UnboundedSender<AppEvent>,
        abort_rx: tokio::sync::oneshot::Receiver<()>,
    ) {
        if tool_name == "subagent" {
            match crate::subagent::parse_args(&arguments) {
                Ok(args) => {
                    let ctx = crate::tools::background_subagent::Context {
                        server: self.api_client.server().clone(),
                        model: self.active_model.clone(),
                        catalog: Arc::new(self.catalog(Scope::Background)),
                        env: self.exec_env(),
                        decide: self.unattended_policy(),
                        output_limits: self.tool_output_limits(),
                        reasoning_effort: self.effective_thinking().wire().map(str::to_string),
                        reasoning_budget: self.thinking_budget,
                    };
                    tokio::spawn(crate::tools::background_subagent::run_background_subagents(
                        args.agents,
                        ctx,
                        tx,
                        label,
                        abort_rx,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::BackgroundTaskDone {
                        label,
                        result: e,
                        success: false,
                    });
                }
            }
            return;
        }
        if !crate::tools::exec::is_stateless(&tool_name) {
            let _ = tx.send(AppEvent::BackgroundTaskDone {
                label,
                result: format!("{tool_name} cannot run in the background"),
                success: false,
            });
            return;
        }
        let env = self.exec_env();
        tokio::spawn(async move {
            let (ltx, mut lrx) = mpsc::unbounded_channel::<String>();
            let tx2 = tx.clone();
            let label2 = label.clone();
            let forward = tokio::spawn(async move {
                while let Some(chunk) = lrx.recv().await {
                    let _ = tx2.send(AppEvent::BackgroundTaskOutput {
                        label: label2.clone(),
                        chunk,
                    });
                }
            });
            let live = (tool_name == "shell").then_some(ltx);
            // Cancelling drops the run future; child processes are killed
            // with it (kill_on_drop).
            let (result, success) = tokio::select! {
                r = crate::tools::exec::run_background(&tool_name, &arguments, &env, live) => r,
                _ = abort_rx => return, // cancelled: already recorded
            };
            let _ = forward.await;
            let _ = tx.send(AppEvent::BackgroundTaskDone {
                label,
                result,
                success,
            });
        });
    }

    /// The name of the tool call `id` of the conversation's last replies.
    fn tool_name_of(&self, id: &str) -> Option<String> {
        self.conversation
            .iter()
            .rev()
            .take(64)
            .filter_map(|m| m.tool_calls.as_ref())
            .flatten()
            .find(|c| c.id == id)
            .map(|c| c.function.name.clone())
    }

    pub fn handle_tool_result(&mut self, tool_call_id: String, result: String, success: bool) {
        let tool_name = self
            .running_tool
            .take()
            .map(|(name, _)| name)
            .or_else(|| self.tool_name_of(&tool_call_id));
        self.wait_cancel = None;
        // The live shell view is done; the result carries the full output.
        self.tool_output_buffer.clear();
        self.tool_output_lines = 0;
        let full_output = result.clone();

        let display = if success {
            full_output.clone()
        } else {
            format!("Error: {}", full_output)
        };
        // The chat shows 30 lines of it; keep only those so redraws stay cheap.
        self.messages
            .push(ChatEntry::ToolOutput(display_head(&display, 30)));

        // Track consecutive errors to break infinite retry loops
        if success {
            self.consecutive_errors = 0;
        } else {
            self.consecutive_errors += 1;
        }

        // Send the output to the model (capped: see fit_tool_output)
        let content = if success {
            full_output
        } else {
            format!("Error: {full_output}")
        };

        let mut content = self.fit_tool_output_for(content, &tool_call_id, tool_name.as_deref());

        // After repeated failures, nudge the model to change strategy
        if self.consecutive_errors >= 3 {
            content.push_str(&format!(
                "\n\n[SYSTEM: {} consecutive tool errors. \
                 Stop repeating the same approach — analyze the error messages \
                 and try a fundamentally different strategy.]",
                self.consecutive_errors
            ));
        }

        // A skill the model just wrote (or one changed on disk) is announced
        // right away, so it can use it in the same turn.
        self.skills_poll_with(false);
        if let Some(note) = self.skills_notice.take() {
            content.push_str(&format!("\n\n{note}"));
        }

        if content != display {
            self.messages.push(ChatEntry::Hidden(format!(
                "tool result as sent to the model ({} lines):\n{content}",
                content.lines().count()
            )));
        }

        self.conversation.push(Message {
            role: "tool".into(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
            reasoning_content: None,
        });
        // If no more pending foreground tools, drain completed background results
        if self.pending_tool_calls.is_empty() {
            self.push_background_results();
        }
        self.process_next_tool_call();
    }

    pub fn handle_subagent_stream(&mut self, index: usize, event: StreamEvent) {
        if index >= self.subagent_states.len() || self.subagent_states[index].done {
            return;
        }
        use crate::subagent::Phase;
        match event {
            StreamEvent::Reasoning(text) => {
                let state = &mut self.subagent_states[index];
                state.set_phase(Phase::Thinking);
                state.think_chars += text.len();
                match self.messages.last_mut() {
                    Some(ChatEntry::SubagentThinking { index: i, content }) if *i == index => {
                        content.push_str(&text)
                    }
                    _ => self.messages.push(ChatEntry::SubagentThinking {
                        index,
                        content: text.clone(),
                    }),
                }
                if let Some(verdict) = self.subagent_states[index].guard.feed(&text) {
                    self.cut_subagent_thinking(index, verdict);
                }
            }
            StreamEvent::Token(text) => {
                if text.is_empty() {
                    return; // a server's opening chunk: no empty agent line
                }
                let state = &mut self.subagent_states[index];
                state.set_phase(Phase::Writing);
                let started = !state.streaming_buffer.is_empty();
                state.streaming_buffer.push_str(&text);
                match self.messages.last_mut() {
                    Some(ChatEntry::SubagentOutput {
                        index: i,
                        text: shown,
                    }) if started && *i == index => shown.push_str(&text),
                    _ => self
                        .messages
                        .push(ChatEntry::SubagentOutput { index, text }),
                }
            }
            StreamEvent::ToolCallDelta(delta) => {
                let state = &mut self.subagent_states[index];
                state.set_phase(Phase::Writing);
                let entry = state
                    .assembling_tool_calls
                    .entry(delta.index)
                    .or_insert_with(|| ToolCall {
                        id: String::new(),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: String::new(),
                            arguments: String::new(),
                        },
                    });
                if let Some(id) = delta.id {
                    entry.id = id;
                }
                if let Some(ref fc) = delta.function {
                    if let Some(ref name) = fc.name {
                        entry.function.name.push_str(name);
                    }
                    if let Some(ref args) = fc.arguments {
                        entry.function.arguments.push_str(args);
                    }
                }
            }
            StreamEvent::ServerWait(_)
            | StreamEvent::Sent { .. }
            | StreamEvent::Accepted
            | StreamEvent::Beat
            | StreamEvent::ServerContext(_) => {}
            StreamEvent::PromptProgress(pp) => {
                let state = &mut self.subagent_states[index];
                if matches!(state.phase, Phase::Waiting | Phase::Reading(_)) {
                    state.set_phase(Phase::Reading(pp));
                }
            }
            StreamEvent::Usage(_) => {}
            StreamEvent::Done => {
                self.subagent_states[index].cuts = 0;
                self.finalize_subagent(index);
            }
        }
    }

    fn finalize_subagent(&mut self, index: usize) {
        let state = &mut self.subagent_states[index];
        let text = std::mem::take(&mut state.streaming_buffer);
        if !text.is_empty() {
            state.result_parts.push(text.clone());
        }
        let content = (!text.is_empty()).then_some(text);

        if !state.assembling_tool_calls.is_empty() {
            let mut calls: Vec<(u32, ToolCall)> = state.assembling_tool_calls.drain().collect();
            calls.sort_by_key(|(idx, _)| *idx);
            let tool_calls: Vec<ToolCall> = calls.into_iter().map(|(_, tc)| tc).collect();
            state.conversation.push(Message {
                role: "assistant".into(),
                content,
                tool_calls: Some(tool_calls.clone()),
                tool_call_id: None,
                reasoning_content: None,
            });
            state.pending_tool_calls = tool_calls;
            state.set_phase(crate::subagent::Phase::Tools);
            self.process_subagent_tool_call(index);
        } else {
            if content.is_some() {
                state.conversation.push(Message {
                    role: "assistant".into(),
                    content,
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }
            self.subagent_done(index);
        }
    }

    fn subagent_done(&mut self, index: usize) {
        self.subagent_states[index].done = true;
        self.subagent_states[index].set_phase(crate::subagent::Phase::Done);
        self.subagents_pending = self.subagents_pending.saturating_sub(1);
        self.check_all_subagents_done();
    }

    /// A subagent's request failed: that agent ends with the error.
    pub fn handle_subagent_failed(&mut self, index: usize, error: String) {
        let Some(state) = self.subagent_states.get_mut(index).filter(|s| !s.done) else {
            return;
        };
        let text = std::mem::take(&mut state.streaming_buffer);
        if !text.is_empty() {
            state.result_parts.push(text);
        }
        state.assembling_tool_calls.clear();
        let error = format!("[agent failed: {error}]");
        state.result_parts.push(error.clone());
        self.messages
            .push(ChatEntry::SubagentOutput { index, text: error });
        self.subagent_done(index);
    }

    fn check_all_subagents_done(&mut self) {
        if self.subagents_pending > 0 {
            return;
        }
        let mut combined = String::new();
        for state in &self.subagent_states {
            combined.push_str(&format!("[agent-{} result]\n", state.index));
            combined.push_str(&state.result_parts.join("\n"));
            combined.push_str("\n\n");
        }
        let combined = combined.trim().to_string();
        if let Some(call_id) = self.subagent_call_id.take() {
            self.turn_tx().send(AppEvent::ToolResult {
                tool_call_id: call_id,
                result: combined,
                success: true,
            });
        }
        // States remain accessible until the next subagent dispatch overwrites
        // them; cleared in execute_tool_call when a new subagent invocation
        // begins so that concurrent test assertions can still read done flags.
    }

    #[cfg(not(tarpaulin_include))]
    fn process_subagent_tool_call(&mut self, index: usize) {
        let Some(mut tc) = self.subagent_states[index]
            .pending_tool_calls
            .first()
            .cloned()
        else {
            // No more tool calls — continue streaming
            self.start_subagent_streaming(index);
            return;
        };
        match self.catalog(Scope::Subagent).unwrap_use_tool(&tc) {
            Ok(Some(inner)) => {
                tc = inner;
                self.subagent_states[index].pending_tool_calls[0] = tc.clone();
            }
            Ok(None) => {}
            Err(e) => {
                self.subagent_states[index].pending_tool_calls.remove(0);
                self.turn_tx().send(AppEvent::SubagentToolResult {
                    index,
                    tool_call_id: tc.id,
                    result: e,
                    success: false,
                });
                return;
            }
        }
        let tool_name = tc.function.name.clone();
        let display = crate::tools::policy::display(&tool_name, &tc.function.arguments);
        self.messages.push(ChatEntry::SubagentOutput {
            index,
            text: format!("⚙ {tool_name} {display}"),
        });
        match self.decide(&tool_name, &tc.function.arguments) {
            Decision::Allow => self.execute_subagent_tool_call(index, tc),
            Decision::Ask { key, display } => {
                self.messages.push(ChatEntry::ToolCall {
                    name: format!("[agent-{index}] {tool_name}"),
                    command: display.clone(),
                    status: "pending".into(),
                });
                self.ask_permission(PendingPermission {
                    tool_name,
                    command: display,
                    tool_call_id: tc.id.clone(),
                    arguments: tc.function.arguments.clone(),
                    key,
                    caller: Caller::Subagent(index),
                });
            }
            Decision::Deny(reason) => {
                self.subagent_states[index].pending_tool_calls.remove(0);
                self.turn_tx().send(AppEvent::SubagentToolResult {
                    index,
                    tool_call_id: tc.id,
                    result: reason,
                    success: false,
                });
            }
        }
    }

    #[cfg(not(tarpaulin_include))]
    fn execute_subagent_tool_call(&mut self, index: usize, tc: ToolCall) {
        self.subagent_states[index].pending_tool_calls.remove(0);

        let tool_name = tc.function.name.clone();
        let arguments = tc.function.arguments.clone();
        let call_id = tc.id.clone();
        let tx = self.turn_tx();

        if let Some((result, success)) =
            self.run_state_tool(&tool_name, &arguments, Scope::Subagent)
        {
            tx.send(AppEvent::SubagentToolResult {
                index,
                tool_call_id: call_id,
                result,
                success,
            });
            return;
        }
        if !crate::tools::exec::is_stateless(&tool_name) {
            tx.send(AppEvent::SubagentToolResult {
                index,
                tool_call_id: call_id,
                result: format!("{tool_name} is not available to subagents"),
                success: false,
            });
            return;
        }
        self.spawn_tool_runner(tc, Some(index));
    }

    pub fn handle_subagent_tool_result(
        &mut self,
        index: usize,
        tool_call_id: String,
        result: String,
        success: bool,
    ) {
        if index >= self.subagent_states.len() {
            return;
        }

        self.subagent_states[index].output_bytes = 0;
        self.subagent_states[index].output_tail.clear();
        let display = if success {
            result.clone()
        } else {
            format!("Error: {result}")
        };
        self.messages.push(ChatEntry::SubagentOutput {
            index,
            text: display,
        });

        let content = if success {
            result
        } else {
            format!("Error: {result}")
        };
        let content = self.fit_tool_output(content, &tool_call_id);
        let state = &mut self.subagent_states[index];
        state.conversation.push(Message {
            role: "tool".into(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
            reasoning_content: None,
        });

        self.process_subagent_tool_call(index);
    }

    #[cfg(not(tarpaulin_include))]
    pub(crate) fn start_subagent_streaming(&mut self, index: usize) {
        self.preempt_maintenance();
        let tool_defs = self.catalog(Scope::Subagent).request_tools();
        let state = &mut self.subagent_states[index];
        state.set_phase(crate::subagent::Phase::Waiting);
        state.think_chars = 0;
        state.guard = crate::loop_guard::LoopGuard::new(
            self.config.thinking.max_chars,
            self.config.thinking.loop_guard,
        );
        state.request += 1;
        let number = state.request;
        let state = &self.subagent_states[index];

        let request = ChatRequest {
            model: self.active_model.clone(),
            messages: state.conversation.clone(),
            stream: true,
            tools: if tool_defs.is_empty() {
                None
            } else {
                Some(tool_defs)
            },
            think: true,
            max_tokens: None,
            chat_template_kwargs: None,
            // Same thinking as the main chat: without it the server's own
            // default applies (strata: most of the context window).
            reasoning_effort: self.effective_thinking().wire().map(str::to_string),
            reasoning_budget_tokens: self.thinking_budget,
            wire: None,
        };

        let tx = self.turn_tx();
        let client = ApiClient::new(self.api_client.server().clone());
        let task = self.turn_tasks.spawn(async move {
            let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
            let forward = async {
                while let Some(event) = stream_rx.recv().await {
                    tx.send(AppEvent::SubagentStream {
                        index,
                        request: number,
                        event,
                    });
                }
            };
            let work = async { tokio::join!(client.chat_stream(request, stream_tx), forward) };
            let error = match crate::guard::caught(work).await {
                Ok((sent, ())) => sent.err().map(|e| format!("{e:#}")),
                Err(e) => Some(e),
            };
            if let Some(error) = error {
                tx.send(AppEvent::SubagentFailed {
                    index,
                    request: number,
                    error,
                });
            }
        });
        self.subagent_states[index].task = Some(task);
    }

    /// Ask the user now, or after the prompts already waiting.
    fn ask_permission(&mut self, p: PendingPermission) {
        if self.pending_permission.is_some() {
            self.permission_queue.push_back(p);
        } else {
            self.permission_since = std::time::Instant::now();
            self.pending_permission = Some(p);
        }
    }

    /// Show the next waiting prompt. One that a rule saved meanwhile covers
    /// is answered without asking.
    fn next_permission(&mut self) {
        while self.pending_permission.is_none()
            && let Some(p) = self.permission_queue.pop_front()
        {
            let (tool, args) = App::gate_target(&p.tool_name, &p.arguments);
            let allowed = matches!(self.decide(&tool, &args), Decision::Allow);
            self.ask_permission(p);
            if allowed {
                self.answer_permission(true, false);
            }
        }
    }

    /// A saved rule allows what the prompt asks about.
    pub fn prompt_is_covered(&self) -> bool {
        self.pending_permission.as_ref().is_some_and(|p| {
            let (tool, args) = App::gate_target(&p.tool_name, &p.arguments);
            matches!(self.decide(&tool, &args), Decision::Allow)
        })
    }

    pub fn report_rule_error(&mut self, r: Result<()>) {
        if let Err(e) = r {
            self.messages.push(ChatEntry::System(format!(
                "The rule counts for this session but was not saved: {e:#}"
            )));
        }
    }

    pub fn handle_permission_response(&mut self, allow: bool, save: bool) {
        self.answer_permission(allow, save);
        self.next_permission();
    }

    fn answer_permission(&mut self, allow: bool, save: bool) {
        let perm = match self.pending_permission.take() {
            Some(p) => p,
            None => return,
        };
        for m in &mut self.messages {
            if let ChatEntry::ToolCall {
                status, command, ..
            } = m
                && status == "pending"
                && *command == perm.command
            {
                *status = if allow { "allowed" } else { "denied" }.into();
                break;
            }
        }
        if allow && save {
            // Save the key the policy matches against (the command for
            // shell, "<tool> <args>" otherwise).
            let r = self.permissions.add_exact(&perm.key);
            self.report_rule_error(r);
        }
        let tc = ToolCall {
            id: perm.tool_call_id.clone(),
            call_type: "function".into(),
            function: FunctionCall {
                name: perm.tool_name,
                arguments: perm.arguments,
            },
        };
        match (perm.caller, allow) {
            (Caller::Main, true) => self.execute_tool_call(tc),
            (Caller::Main, false) => {
                if !self.pending_tool_calls.is_empty() {
                    self.pending_tool_calls.remove(0);
                }
                self.conversation.push(Message {
                    role: "tool".into(),
                    content: Some("Permission denied by user.".into()),
                    tool_calls: None,
                    tool_call_id: Some(perm.tool_call_id),
                    reasoning_content: None,
                });
                self.process_next_tool_call();
            }
            (Caller::Subagent(i), true) if i < self.subagent_states.len() => {
                self.execute_subagent_tool_call(i, tc)
            }
            (Caller::Subagent(i), _) if i < self.subagent_states.len() => {
                let state = &mut self.subagent_states[i];
                if !state.pending_tool_calls.is_empty() {
                    state.pending_tool_calls.remove(0);
                }
                state.conversation.push(Message {
                    role: "tool".into(),
                    content: Some("Permission denied by user.".into()),
                    tool_calls: None,
                    tool_call_id: Some(perm.tool_call_id),
                    reasoning_content: None,
                });
                self.messages.push(ChatEntry::SubagentOutput {
                    index: i,
                    text: "Permission denied by user.".into(),
                });
                self.process_subagent_tool_call(i);
            }
            (Caller::Subagent(_), _) => {}
        }
    }
}

/// Load Cursor MDC rule files from .cursor/rules/*.mdc.
///
/// Rules with `alwaysApply: true` are always included. Rules with globs
/// are included only if the project contains files matching those globs.
/// Rules with `alwaysApply: false` and no globs are skipped (they're
/// manual-trigger only in Cursor).
/// First `max` lines of `text`, plus a "... (N more lines)" line.
fn display_head(text: &str, max: usize) -> String {
    let mut it = text.lines();
    let head: Vec<&str> = it.by_ref().take(max).collect();
    let rest = it.count();
    let mut out = head.join("\n");
    if rest > 0 {
        out.push_str(&format!("\n... ({rest} more lines)"));
    }
    out
}

fn load_mdc_rules(project_dir: &std::path::Path) -> Vec<String> {
    let rules_dir = project_dir.join(".cursor/rules");
    if !rules_dir.exists() {
        return Vec::new();
    }

    let mut results = Vec::new();

    let entries = match std::fs::read_dir(&rules_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("mdc") {
            continue;
        }

        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };

        let (frontmatter, content) = match parse_mdc_frontmatter(&raw) {
            Some(pair) => pair,
            None => continue,
        };

        if content.trim().is_empty() {
            continue;
        }

        let always_apply = frontmatter
            .lines()
            .any(|l| l.trim().starts_with("alwaysApply:") && l.contains("true"));

        if always_apply {
            results.push(content);
            continue;
        }

        // Extract globs from frontmatter
        let globs = extract_mdc_globs(&frontmatter);
        if globs.is_empty() {
            // No globs and not alwaysApply — skip (manual-trigger only)
            continue;
        }

        // Check if any project files match the globs
        let has_match = globs.iter().any(|pattern| {
            let full_pattern = format!("{}/{}", project_dir.display(), pattern);
            glob::glob(&full_pattern)
                .map(|mut matches| matches.next().is_some())
                .unwrap_or(false)
        });

        if has_match {
            results.push(content);
        }
    }

    results
}

fn parse_mdc_frontmatter(text: &str) -> Option<(String, String)> {
    let text = text.trim_start();
    if !text.starts_with("---") {
        return Some((String::new(), text.to_string()));
    }
    let after_first = &text[3..];
    let end = after_first.find("---")?;
    let fm = after_first[..end].to_string();
    let content = after_first[end + 3..].to_string();
    Some((fm, content))
}

/// Extract glob patterns from MDC frontmatter.
/// Handles both inline (`globs: "*.rs"`) and list format:
/// ```yaml
/// globs:
///   - src/**/*.rs
///   - tests/*.rs
/// ```
fn extract_mdc_globs(frontmatter: &str) -> Vec<String> {
    let mut globs = Vec::new();
    let mut in_globs = false;

    for line in frontmatter.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("globs:") {
            let rest = trimmed.strip_prefix("globs:").unwrap().trim();
            if !rest.is_empty() {
                // Inline format: globs: *.rs or globs: "*.rs"
                // Could also be comma-separated
                for g in rest.split(',') {
                    let g = g.trim().trim_matches('"').trim_matches('\'').trim();
                    if !g.is_empty() {
                        globs.push(g.to_string());
                    }
                }
                in_globs = false;
            } else {
                // List format follows on next lines
                in_globs = true;
            }
            continue;
        }

        if in_globs {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let item = item.trim().trim_matches('"').trim_matches('\'');
                if !item.is_empty() {
                    globs.push(item.to_string());
                }
            } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                // Non-list line means globs section ended
                in_globs = false;
            }
        }
    }

    globs
}

/// "prefill 312 tokens at 590.0 t/s, generation 412 tokens at 41.3 t/s (...)".
fn speed_report(s: &crate::api::types::Speed) -> String {
    use crate::api::context::grouped;
    let rate = |r: Option<f64>| r.map_or("—".to_string(), |r| format!("{r:.1} t/s"));
    format!(
        "prefill {} tokens at {}, generation {} tokens at {} ({})",
        grouped(s.prefill_tokens),
        rate(s.prefill_rate),
        grouped(s.gen_tokens),
        rate(s.gen_rate),
        if s.measured {
            "timed by chatus, network and waiting included"
        } else {
            "the server's timings"
        }
    )
}
#[cfg(test)]
mod app_tests {
    use super::*;
    use crate::api::client::StreamEvent;
    use tokio::sync::mpsc;

    fn test_app() -> App {
        let (tx, _rx) = mpsc::unbounded_channel();
        let config = AppConfig::default();
        let mcp_config = McpConfig::default();
        App::new(config, mcp_config, tx, None).unwrap()
    }

    // --- subagents on a server that runs one request at a time ---

    fn subagent_def(app: &App) -> Option<ToolDefinition> {
        app.all_tool_definitions()
            .into_iter()
            .find(|d| d.function.name == "subagent")
            .or_else(|| {
                // deferred: listed by name; the full definition is in the catalog
                app.tool_definitions_for(Scope::Main)
                    .into_iter()
                    .find(|d| d.function.name == "subagent")
            })
    }

    /// The text a failing tool call gets back, run as the main chat runs it.
    fn call_result(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        name: &str,
        args: &str,
    ) -> String {
        let (result, success) = call_outcome(app, rx, name, args);
        assert!(!success);
        result
    }

    /// What a tool call gets back, run as the main chat runs it.
    fn call_outcome(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        name: &str,
        args: &str,
    ) -> (String, bool) {
        let tc = ToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        };
        app.pending_tool_calls.push(tc.clone());
        app.execute_tool_call(tc);
        while let Ok(ev) = rx.try_recv() {
            if let AppEvent::Turn { event, .. } = ev
                && let AppEvent::ToolResult {
                    result, success, ..
                } = *event
            {
                return (result, success);
            }
        }
        panic!("no tool result")
    }

    #[tokio::test]
    async fn claude_and_codex_tasks_run_in_the_background_when_called_directly() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        for t in ["claude_task", "claude_reply", "codex_task", "agents_status"] {
            let name = format!("mcp_agents_{t}");
            app.mcp_tool_map
                .insert(name.clone(), ("agents".into(), t.into()));
            app.mcp_tool_defs.push(crate::api::types::ToolDefinition {
                tool_type: "function".into(),
                function: crate::api::types::FunctionDefinition {
                    name,
                    description: "Hand a task over.".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            });
        }
        let project = tempfile::tempdir().unwrap();
        app.project_dir = project.path().to_path_buf();
        assert!(app.runs_in_background("mcp_agents_claude_reply"));
        assert!(!app.runs_in_background("mcp_agents_agents_status"));
        assert!(!app.runs_in_background("shell"));

        let started = |app: &mut App, rx: &mut _, tool: &str| {
            let (said, ok) = call_outcome(app, rx, tool, r#"{"prompt":"fix it"}"#);
            assert!(ok, "{said}");
            said
        };
        let said = started(&mut app, &mut rx, "mcp_agents_claude_task");
        assert!(
            said.starts_with("Background task 'claude-1' started (mcp_agents_claude_task")
                && said.contains("do not wait"),
            "{said}"
        );
        assert!(started(&mut app, &mut rx, "mcp_agents_claude_task").contains("'claude-2'"));
        assert!(started(&mut app, &mut rx, "mcp_agents_codex_task").contains("'codex-1'"));
        assert!(app.bg_tasks.has("claude-1") && app.bg_tasks.has("codex-1"));

        let desc = |app: &App, scope| {
            app.tool_definitions_for(scope)
                .into_iter()
                .find(|d| d.function.name == "mcp_agents_codex_task")
                .unwrap()
                .function
                .description
        };
        assert!(desc(&app, Scope::Main).contains("runs in the background"));
        assert_eq!(desc(&app, Scope::Subagent), "Hand a task over.");

        // Off: called directly, they run in the foreground as before.
        app.config.tools.delegate_background = false;
        assert!(!app.runs_in_background("mcp_agents_claude_task"));
        assert_eq!(desc(&app, Scope::Main), "Hand a task over.");
    }

    /// A task's tags, output and outcome are kept in the project's task
    /// index and log, so bg_status finds them in a later session too.
    #[tokio::test]
    async fn bg_status_finds_tasks_by_tag_and_words_across_sessions() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let project = tempfile::tempdir().unwrap();
        app.project_dir = project.path().to_path_buf();
        app.mcp_tool_map.insert(
            "mcp_agents_claude_task".into(),
            ("agents".into(), "claude_task".into()),
        );
        app.mcp_tool_defs.push(crate::api::types::ToolDefinition {
            tool_type: "function".into(),
            function: crate::api::types::FunctionDefinition {
                name: "mcp_agents_claude_task".into(),
                description: "Hand a task over.".into(),
                parameters: serde_json::json!({"type": "object", "properties": {"prompt": {}}}),
            },
        });
        let (said, ok) = call_outcome(
            &mut app,
            &mut rx,
            "mcp_agents_claude_task",
            r##"{"prompt":"scan the spread","handover":"compare with S076","tags":["s077","#btc-gbp"]}"##,
        );
        assert!(ok, "{said}");
        let t = app.bg_tasks.get("claude-1").unwrap();
        assert_eq!(
            t.arguments, r#"{"prompt":"scan the spread"}"#,
            "tags are not sent on"
        );
        assert_eq!(t.meta.tags, ["s077", "btc-gbp"]);
        app.bg_tasks.tasks_mut().get_mut("claude-1").unwrap().status =
            crate::tools::background::BackgroundTaskStatus::Running;
        let _ = app.bg_tasks.drain_completed();
        for i in 1..=50 {
            app.background_output(
                "claude-1",
                format!("Bash: day {i}{}", if i == 33 { " NaN found" } else { "" }),
            );
        }
        app.background_done(
            "claude-1",
            "Spread 4.1 bp.\n\n## Questions\n- which fee tier?\n\n[claude_task] {}".into(),
            true,
        );

        let ask = |app: &mut App, args: &str| {
            let a: crate::tools::background::BgStatusArgs = serde_json::from_str(args).unwrap();
            let p = app.project_dir.clone();
            app.bg_tasks.query(&p, &a)
        };
        let list = ask(&mut app, r#"{"tag":"S077"}"#);
        assert!(
            list.contains("[claude-1] completed, asks questions"),
            "{list}"
        );
        assert!(list.contains("#s077 #btc-gbp"), "{list}");
        assert!(ask(&mut app, r#"{"tag":"s078"}"#).starts_with("No task matches"));

        // A later session: nothing in memory, the index and log remain.
        app.bg_tasks = crate::tools::background::BackgroundTaskManager::new();
        let list = ask(&mut app, r#"{"query":"spread S076","status":"questions"}"#);
        assert!(list.contains("[claude-1]"), "{list}");
        let one = ask(&mut app, r#"{"label":"claude-1","grep":"nan"}"#);
        assert!(one.contains("Your note: compare with S076"), "{one}");
        assert!(one.contains("Status: completed after"), "{one}");
        assert!(one.contains("    33: Bash: day 33 NaN found"), "{one}");
        assert!(one.contains("Result (start): Spread 4.1 bp."), "{one}");
        let tail = ask(&mut app, r#"{"label":"claude-1","tail":2}"#);
        assert!(
            tail.contains("    49: Bash: day 49\n    50: Bash: day 50\n"),
            "{tail}"
        );

        // The next delegate is numbered after the history.
        let (said, _) = call_outcome(
            &mut app,
            &mut rx,
            "mcp_agents_claude_task",
            r#"{"prompt":"more"}"#,
        );
        assert!(said.contains("'claude-2'"), "{said}");
    }

    #[tokio::test]
    async fn a_background_result_comes_back_with_its_handover_and_record() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        let project = tempfile::tempdir().unwrap();
        app.project_dir = project.path().to_path_buf();
        app.mcp_tool_map.insert(
            "mcp_agents_claude_task".into(),
            ("agents".into(), "claude_task".into()),
        );
        app.mcp_tool_defs.push(crate::api::types::ToolDefinition {
            tool_type: "function".into(),
            function: crate::api::types::FunctionDefinition {
                name: "mcp_agents_claude_task".into(),
                description: "Hand a task over.".into(),
                parameters: serde_json::json!({"type": "object", "properties": {"prompt": {}}}),
            },
        });
        let def = app
            .tool_definitions_for(Scope::Main)
            .into_iter()
            .find(|d| d.function.name == "mcp_agents_claude_task")
            .unwrap();
        assert!(def.function.parameters["properties"]["handover"].is_object());

        let (said, ok) = call_outcome(
            &mut app,
            &mut rx,
            "mcp_agents_claude_task",
            r#"{"prompt":"fix it","handover":"then run the tests and commit"}"#,
        );
        assert!(ok, "{said}");
        let t = app.bg_tasks.get("claude-1").unwrap();
        assert_eq!(
            t.arguments, r#"{"prompt":"fix it"}"#,
            "the note is not sent on"
        );
        assert_eq!(
            t.meta.handover.as_deref(),
            Some("then run the tests and commit")
        );
        let record = t.meta.record.clone().unwrap();
        assert!(
            said.contains(&format!("Record: {}", record.display())),
            "{said}"
        );
        let text = std::fs::read_to_string(&record).unwrap();
        assert!(text.contains("- status: running"), "{text}");

        // The task's own run (agents not connected) may end first: replace it.
        app.bg_tasks.tasks_mut().get_mut("claude-1").unwrap().status =
            crate::tools::background::BackgroundTaskStatus::Running;
        let _ = app.bg_tasks.drain_completed();
        app.background_done(
            "claude-1",
            "Fixed.\n\n## Handover\n- changed: a.rs\n\n[claude_task] {}".into(),
            true,
        );
        let text = std::fs::read_to_string(&record).unwrap();
        assert!(text.contains("- status: completed") && text.contains("- changed: a.rs"));

        let before = app.conversation.len();
        assert!(app.push_background_results());
        let msg = app.conversation[before].content.clone().unwrap();
        assert!(
            msg.starts_with("[Background task 'claude-1' (mcp_agents_claude_task) completed after")
                && msg.contains("Your note when you started it: then run the tests and commit")
                && msg.contains(&record.display().to_string())
                && msg.contains("Result:\nFixed."),
            "{msg}"
        );
        assert!(!app.push_background_results(), "delivered once");
    }

    #[test]
    fn one_slot_servers_get_no_subagents_but_claude_and_codex_if_connected() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap();
        // Unknown, or several slots: as before.
        assert!(app.subagents_on() && app.subagents_note().is_none());
        app.server_slots = Some(4);
        assert!(app.subagents_on());
        assert!(
            subagent_def(&app)
                .unwrap()
                .function
                .description
                .starts_with("Spawn")
        );

        // One slot, nobody to delegate to: no subagent tool at all.
        app.server_slots = Some(1);
        assert!(!app.subagents_on());
        assert!(subagent_def(&app).is_none());
        assert!(app.subagents_note().unwrap().contains("not connected"));
        let said = call_result(
            &mut app,
            &mut rx,
            "subagent",
            r#"{"agents":[{"prompt":"x"}]}"#,
        );
        assert!(
            said.contains("one request at a time") && said.ends_with("one step at a time."),
            "{said}"
        );
        assert!(app.subagent_states.is_empty() && app.subagents_pending == 0);

        // agents-mcp connected: the tool stays, pointing there, to run in the background.
        for t in ["claude_task", "codex_task", "agents_status"] {
            app.mcp_tool_map
                .insert(format!("mcp_agents_{t}"), ("agents".into(), t.into()));
        }
        let d = subagent_def(&app).unwrap().function.description;
        assert!(
            d.contains("Claude Code (`mcp_agents_claude_task`) or Codex (`mcp_agents_codex_task`)"),
            "{d}"
        );
        assert!(
            d.contains("call `mcp_agents_agents_status` first")
                && d.contains("runs it in the background"),
            "{d}"
        );
        assert!(app.subagents_note().unwrap().contains("Claude Code"));
        app.config.tools.delegate_background = false;
        let d2 = subagent_def(&app).unwrap().function.description;
        assert!(d2.contains("Start it with bg_run"), "{d2}");
        app.config.tools.delegate_background = true;
        let said = call_result(
            &mut app,
            &mut rx,
            "bg_run",
            r#"{"label":"a","tool":"subagent","arguments":{"agents":[{"prompt":"x"}]}}"#,
        );
        assert_eq!(said, d);
        assert!(app.bg_tasks.summary().is_empty(), "nothing started");

        // The setting wins over what the server says.
        app.config.tools.subagents = "on".into();
        assert!(app.subagents_on());
        app.server_slots = Some(4);
        app.config.tools.subagents = "off".into();
        assert!(!app.subagents_on() && app.subagents_note().unwrap().contains("= \"off\""));
    }

    // --- submit_message ---

    #[test]
    fn submit_empty_input_does_nothing() {
        let mut app = test_app();
        app.input_buffer = "   ".into();
        app.submit_message();
        assert!(app.messages.is_empty());
        // Buffer is NOT cleared when input is all whitespace because the
        // early return happens after trimming but before clearing.
        // The trim check returns early, leaving the original buffer intact.
    }

    #[test]
    fn submit_truly_empty_input_does_nothing() {
        let mut app = test_app();
        app.input_buffer = "".into();
        app.submit_message();
        assert!(app.messages.is_empty());
    }

    #[tokio::test]
    async fn submitting_pasted_text_keeps_first_line_indentation() {
        let mut app = test_app();
        app.paste(" \n\tabcd efgh ijkl");
        app.submit_message();

        let text = "    abcd efgh ijkl";
        assert!(matches!(app.messages.first(), Some(ChatEntry::User(input)) if input == text));
        assert_eq!(app.history.entries(), [text]);
    }

    #[test]
    fn arrows_recall_submitted_inputs() {
        let mut app = test_app();
        app.input_buffer = "/help".into();
        app.submit_message();
        app.input_buffer = "/clear".into();
        app.submit_message();
        app.input_buffer = "draft".into();
        app.history_prev();
        assert_eq!(app.input_buffer, "/clear");
        app.history_prev();
        assert_eq!(app.input_buffer, "/help");
        app.history_next();
        app.history_next();
        assert_eq!(app.input_buffer, "draft");
    }

    #[test]
    fn submit_slash_command_routes_to_handler() {
        let mut app = test_app();
        app.input_buffer = "/help".into();
        app.submit_message();
        assert!(app.input_buffer.is_empty());
        // Should have a system message with help text
        assert!(
            matches!(app.messages.last(), Some(ChatEntry::System(s)) if s.contains("Commands:"))
        );
    }

    // --- handle_slash_command ---

    #[test]
    fn slash_help() {
        let mut app = test_app();
        app.handle_slash_command("/help");
        match &app.messages[0] {
            ChatEntry::System(s) => {
                assert!(s.contains("/model"));
                assert!(s.contains("/server"));
                assert!(s.contains("/tools"));
                assert!(s.contains("/exit"));
                assert!(s.contains("/clear"));
            }
            _ => panic!("Expected System message"),
        }
    }

    #[test]
    fn slash_exit() {
        let mut app = test_app();
        app.handle_slash_command("/exit");
        assert!(app.should_quit);
    }

    #[test]
    fn slash_quit() {
        let mut app = test_app();
        app.handle_slash_command("/quit");
        assert!(app.should_quit);
    }

    #[test]
    fn slash_clear() {
        let mut app = test_app();
        // Add some messages and conversation entries
        app.messages.push(ChatEntry::User("hello".into()));
        app.messages.push(ChatEntry::Assistant("hi".into()));
        app.conversation.push(Message {
            role: "system".into(),
            content: Some("system prompt".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        app.conversation.push(Message {
            role: "user".into(),
            content: Some("hello".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        app.handle_slash_command("/clear");

        // Messages should have only the "Conversation cleared." system message
        assert_eq!(app.messages.len(), 1);
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("cleared")));

        // Conversation should retain only system messages
        assert!(app.conversation.iter().all(|m| m.role == "system"));
    }

    #[test]
    fn slash_model_with_arg() {
        let mut app = test_app();
        app.handle_slash_command("/model codellama:13b");
        assert_eq!(app.active_model, "codellama:13b");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("codellama:13b")));
    }

    #[tokio::test]
    async fn slash_model_without_arg() {
        let mut app = test_app();
        app.handle_slash_command("/model");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Current model:")));
    }

    #[test]
    fn slash_server_with_known_name() {
        let mut app = test_app();
        app.handle_slash_command("/server local");
        assert_eq!(app.active_server_name, "Local Ollama");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Local Ollama")));
    }

    #[test]
    fn slash_server_with_unknown_name() {
        let mut app = test_app();
        app.handle_slash_command("/server nonexistent");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Unknown server")));
    }

    #[test]
    fn slash_server_without_arg() {
        let mut app = test_app();
        app.handle_slash_command("/server");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Servers:")));
    }

    #[test]
    fn server_switch_resets_health() {
        let mut app = test_app();
        app.server_healthy = Some(true);
        app.handle_slash_command("/server local");
        assert!(app.server_healthy.is_none());
    }

    #[test]
    #[ignore]
    fn print_tool_sizes() {
        let app = test_app();
        let mut total = 0;
        for d in app.all_tool_definitions() {
            let j = serde_json::to_string(&d).unwrap();
            let t = crate::compact::est_text_tokens(&j);
            total += t;
            println!(
                "{:>5} {:<14} desc={}",
                t,
                d.function.name,
                d.function.description.len()
            );
        }
        println!("{:>5} total", total);
    }
    #[test]
    fn slash_tools() {
        let mut app = test_app();
        app.handle_slash_command("/tools");
        assert!(
            matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Built-in: bg_cancel, bg_run") && s.contains("Web: web_search, web_fetch") && s.contains("Todo: todo"))
        );
    }

    #[test]
    fn slash_tools_with_mcp() {
        let mut app = test_app();
        app.mcp_tool_defs.push(ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: "mcp_test".into(),
                description: "test".into(),
                parameters: serde_json::json!({}),
            },
        });
        app.handle_slash_command("/tools");
        match &app.messages[0] {
            ChatEntry::System(s) => {
                assert!(s.contains("Built-in:"));
                assert!(s.contains("MCP: mcp_test"));
            }
            _ => panic!("Expected System message"),
        }
    }

    #[test]
    fn slash_skills_empty() {
        let mut app = test_app();
        app.skills.skills.clear();
        app.handle_slash_command("/skills");
        assert!(matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Skills:\n  none")));
    }

    #[test]
    fn slash_skills_with_entries() {
        let mut app = test_app();
        app.skills.skills.insert(
            "review".into(),
            crate::skills::Skill::inline("review", "Review code", "Review content"),
        );
        app.handle_slash_command("/skills");
        match &app.messages[0] {
            ChatEntry::System(s) => {
                assert!(s.contains("Skills:"));
                assert!(s.contains("/review"));
            }
            _ => panic!("Expected System message"),
        }
    }

    #[test]
    fn slash_unknown_command() {
        let mut app = test_app();
        app.handle_slash_command("/foobar");
        assert!(
            matches!(&app.messages[0], ChatEntry::System(s) if s.contains("Unknown command: /foobar"))
        );
    }

    #[test]
    fn slash_skill_activation() {
        let mut app = test_app();
        app.skills.skills.insert(
            "review".into(),
            crate::skills::Skill::inline("review", "Review code", "Review the code carefully."),
        );
        app.handle_slash_command("/review");

        // Skill content should be added to conversation as system message
        let last_conv = app.conversation.last().unwrap();
        assert_eq!(last_conv.role, "system");
        assert_eq!(
            last_conv.content.as_deref(),
            Some("Review the code carefully.")
        );

        // User should see activation message
        assert!(
            matches!(&app.messages[app.messages.len() - 2], ChatEntry::System(s) if s.contains("activated"))
        );
        // ...and the prompt view the text the model got.
        assert!(
            matches!(app.messages.last().unwrap(), ChatEntry::Hidden(s) if s.contains("Review the code carefully."))
        );
    }

    // --- server_healthy and last_token_usage defaults ---

    #[test]
    fn app_new_health_and_usage_defaults() {
        let app = test_app();
        assert!(app.server_healthy.is_none());
        assert!(app.last_token_usage.is_none());
    }

    #[test]
    fn usage_report_shows_window_and_percentage() {
        let mut app = test_app();
        assert!(app.usage_report().contains("nothing yet"));
        app.context_limit = Some((262_144, "/models"));
        app.last_token_usage = Some(crate::api::types::Usage {
            prompt_tokens: 12_000,
            completion_tokens: 500,
            total_tokens: 12_500,
            prompt_tokens_details: Some(crate::api::types::PromptTokensDetails {
                cached_tokens: Some(11_000),
            }),
            speed: None,
        });
        app.context_used = Some((12_500, false));
        app.last_speed = Some(crate::api::types::Speed {
            prefill_tokens: 1_000,
            prefill_rate: Some(650.0),
            gen_tokens: 500,
            gen_rate: None,
            measured: false,
        });
        let r = app.usage_report();
        assert!(
            r.contains("prefill 1,000 tokens at 650.0 t/s, generation 500 tokens at —"),
            "{r}"
        );
        assert!(r.contains("262,144 tokens (from /models)"), "{r}");
        assert!(r.contains("12,500 tokens (4.8%)"), "{r}");
        assert!(r.contains("Free:           249,644"), "{r}");
        assert!(r.contains("11,000 prompt tokens cached"), "{r}");
        app.handle_slash_command("/clear");
        assert!(app.usage_report().contains("nothing yet"));
    }

    #[test]
    fn handle_stream_usage_sets_last_token_usage() {
        let mut app = test_app();
        let usage = crate::api::types::Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            ..Default::default()
        };
        app.context_used = Some((7, true)); // estimate from an earlier Done
        let speed = crate::api::types::Speed {
            gen_rate: Some(40.0),
            ..Default::default()
        };
        app.handle_stream_event(StreamEvent::Usage(crate::api::types::Usage {
            speed: Some(speed),
            ..usage.clone()
        }));
        assert_eq!(app.last_speed, Some(speed));
        app.handle_stream_event(StreamEvent::Usage(usage));
        assert_eq!(app.last_speed, Some(speed), "kept until a new one");
        assert_eq!(app.context_used, Some((150, false)));
        let u = app.last_token_usage.as_ref().unwrap();
        assert_eq!(u.prompt_tokens, 100);
        assert_eq!(u.completion_tokens, 50);
        assert_eq!(u.total_tokens, 150);
    }

    // --- handle_stream_event ---

    #[test]
    fn a_reply_cut_short_keeps_the_servers_count() {
        let mut app = test_app();
        // A long local history (a seamless server compacts its own copy)...
        for i in 0..400 {
            app.conversation.push(Message {
                role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                content: Some("word ".repeat(500)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
        let whole = crate::compact::est_tokens_all(&app.conversation);
        assert!(whole > 50_000);
        // ...of which the server counted 5,000 tokens at its last reply.
        app.context_used = Some((5_000, false));
        app.usage_conv_len = app.conversation.len();
        // The next reply is interrupted before its count arrives.
        app.last_token_usage = None;
        app.handle_stream_event(StreamEvent::Token("partial answer".into()));
        app.stop_turn();
        assert_eq!(app.context_used, Some((5_000, false)), "the count stands");
        let est = app.estimate_prompt_tokens();
        assert!(
            (5_000..6_000).contains(&est),
            "{est}: the count, not the whole history"
        );
        let u = app.last_token_usage.as_ref().unwrap();
        assert!(u.prompt_tokens < 6_000, "{}", u.prompt_tokens);

        // With no count at all, everything is estimated, as before.
        let mut fresh = test_app();
        fresh.handle_stream_event(StreamEvent::Token("hi".into()));
        fresh.stop_turn();
        assert!(matches!(fresh.context_used, Some((_, true))));
    }

    #[test]
    fn stream_event_token_appends() {
        let mut app = test_app();
        app.handle_stream_event(StreamEvent::Token("Hello".into()));
        assert_eq!(app.streaming_buffer, "Hello");
        app.handle_stream_event(StreamEvent::Token(" World".into()));
        assert_eq!(app.streaming_buffer, "Hello World");
    }

    #[test]
    fn waiting_for_response_cleared_by_token() {
        let mut app = test_app();
        app.waiting_for_response = true;
        app.handle_stream_event(StreamEvent::Token("hi".into()));
        assert!(!app.waiting_for_response);
    }

    #[test]
    fn waiting_for_response_cleared_by_tool_call_delta() {
        let mut app = test_app();
        app.waiting_for_response = true;
        let delta = DeltaToolCall {
            index: 0,
            id: Some("call_1".into()),
            call_type: Some("function".into()),
            function: Some(DeltaFunctionCall {
                name: Some("shell".into()),
                arguments: Some("{}".into()),
            }),
        };
        app.handle_stream_event(StreamEvent::ToolCallDelta(delta));
        assert!(!app.waiting_for_response);
    }

    #[test]
    fn waiting_for_response_cleared_by_finalize() {
        let mut app = test_app();
        app.waiting_for_response = true;
        app.streaming_buffer = "answer".into();
        app.handle_stream_event(StreamEvent::Done);
        assert!(!app.waiting_for_response);
    }

    #[test]
    fn stream_event_tool_call_delta_assembles() {
        let mut app = test_app();
        let delta = DeltaToolCall {
            index: 0,
            id: Some("call_123".into()),
            call_type: Some("function".into()),
            function: Some(DeltaFunctionCall {
                name: Some("shell".into()),
                arguments: Some(r#"{"comm"#.into()),
            }),
        };
        app.handle_stream_event(StreamEvent::ToolCallDelta(delta));

        let delta2 = DeltaToolCall {
            index: 0,
            id: None,
            call_type: None,
            function: Some(DeltaFunctionCall {
                name: None,
                arguments: Some(r#"and":"ls"}"#.into()),
            }),
        };
        app.handle_stream_event(StreamEvent::ToolCallDelta(delta2));

        let assembled = &app.assembling_tool_calls[&0];
        assert_eq!(assembled.id, "call_123");
        assert_eq!(assembled.function.name, "shell");
        assert_eq!(assembled.function.arguments, r#"{"command":"ls"}"#);
    }

    // --- reasoning_content streams and thinking levels ---

    #[test]
    fn reasoning_field_is_shown_and_sent_back_separately() {
        let mut app = test_app();
        app.handle_stream_event(StreamEvent::Reasoning("Let me ".into()));
        app.handle_stream_event(StreamEvent::Reasoning("check.".into()));
        app.handle_stream_event(StreamEvent::Token("The answer is 4.".into()));
        app.handle_stream_event(StreamEvent::Done);
        assert!(app.messages.iter().any(
            |m| matches!(m, ChatEntry::Thinking { content, .. } if content == "Let me check.")
        ));
        assert!(
            app.messages
                .iter()
                .any(|m| matches!(m, ChatEntry::Assistant(t) if t == "The answer is 4."))
        );
        let last = app.conversation.last().unwrap();
        assert_eq!(last.content.as_deref(), Some("The answer is 4."));
        assert_eq!(last.reasoning_content.as_deref(), Some("Let me check."));
        assert!(app.reasoning_buffer.is_empty() && !app.reasoning_open);
    }

    #[tokio::test]
    async fn reasoning_then_tool_call_is_one_message() {
        let mut app = test_app();
        app.handle_stream_event(StreamEvent::Reasoning("need ls".into()));
        app.handle_stream_event(StreamEvent::ToolCallDelta(DeltaToolCall {
            index: 0,
            id: Some("c1".into()),
            call_type: Some("function".into()),
            function: Some(DeltaFunctionCall {
                name: Some("shell".into()),
                arguments: Some(r#"{"command":"ls"}"#.into()),
            }),
        }));
        let before = app.conversation.len();
        app.handle_stream_event(StreamEvent::Done);
        assert_eq!(
            app.conversation.len(),
            before + 1,
            "single assistant message"
        );
        let m = app.conversation.last().unwrap();
        assert_eq!(m.content, None);
        assert_eq!(m.reasoning_content.as_deref(), Some("need ls"));
        assert_eq!(m.tool_calls.as_ref().unwrap()[0].function.name, "shell");
        assert_eq!(app.usage_conv_len, app.conversation.len());
    }

    #[test]
    fn inline_think_tags_unchanged() {
        let mut app = test_app();
        app.handle_stream_event(StreamEvent::Token("<think>hm</think>Hi".into()));
        app.handle_stream_event(StreamEvent::Done);
        let m = app.conversation.last().unwrap();
        assert_eq!(m.content.as_deref(), Some("<think>hm</think>Hi"));
        assert_eq!(m.reasoning_content, None);
    }

    #[test]
    fn think_command_sets_level_and_budget() {
        use crate::thinking::Level;
        let mut app = test_app();
        assert_eq!(app.thinking_level, Level::Default);
        app.handle_slash_command("/think high");
        assert_eq!(app.thinking_level, Level::High);
        app.handle_slash_command("/think budget 2048");
        assert_eq!(app.thinking_budget, Some(2048));
        app.handle_slash_command("/think");
        assert!(
            matches!(app.messages.last(), Some(ChatEntry::System(s)) if s.starts_with("Thinking: high") && s.contains("2,048"))
        );
        app.handle_slash_command("/think budget off");
        assert_eq!(app.thinking_budget, None);
        app.cycle_thinking_level();
        assert_eq!(app.thinking_level, Level::Max);
        app.handle_slash_command("/think nonsense");
        assert_eq!(app.thinking_level, Level::Max);
        assert!(
            matches!(app.messages.last(), Some(ChatEntry::System(s)) if s.contains("unknown level"))
        );
    }

    #[test]
    fn thinking_default_from_config() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = AppConfig::default();
        config.defaults.reasoning_effort = Some("low".into());
        config.defaults.reasoning_budget_tokens = Some(1024);
        let app = App::new(config, McpConfig::default(), tx, None).unwrap();
        assert_eq!(app.thinking_level, crate::thinking::Level::Low);
        assert_eq!(app.thinking_budget, Some(1024));
    }

    #[tokio::test]
    async fn ultrathink_applies_to_one_turn() {
        use crate::thinking::Level;
        let mut app = test_app();
        app.thinking_level = Level::Low;
        app.input_buffer = "ultrathink: why is this slow?".into();
        app.submit_message();
        assert_eq!(app.effective_thinking(), Level::Max);
        app.stop_turn();
        app.input_buffer = "thanks".into();
        app.submit_message();
        assert_eq!(app.effective_thinking(), Level::Low);
    }

    // --- finalize_response ---

    #[test]
    fn finalize_simple_text() {
        let mut app = test_app();
        app.streaming_buffer = "Hello there!".into();
        app.finalize_response();

        assert!(app.streaming_buffer.is_empty());
        assert!(matches!(&app.messages[0], ChatEntry::Assistant(s) if s == "Hello there!"));
        // Should be added to conversation
        let last = app.conversation.last().unwrap();
        assert_eq!(last.role, "assistant");
    }

    #[test]
    fn finalize_with_think_tags() {
        let mut app = test_app();
        app.streaming_buffer = "<think>Let me reason about this.</think>Here is my answer.".into();
        app.finalize_response();

        // Should have a Thinking entry and an Assistant entry
        let mut has_thinking = false;
        let mut has_assistant = false;
        for entry in &app.messages {
            match entry {
                ChatEntry::Thinking { content, .. } => {
                    assert_eq!(content, "Let me reason about this.");
                    has_thinking = true;
                }
                ChatEntry::Assistant(s) => {
                    assert_eq!(s, "Here is my answer.");
                    has_assistant = true;
                }
                _ => {}
            }
        }
        assert!(has_thinking);
        assert!(has_assistant);
    }

    #[test]
    fn finalize_with_unclosed_think_tag() {
        let mut app = test_app();
        app.streaming_buffer = "<think>Still thinking...".into();
        app.finalize_response();

        assert!(
            matches!(&app.messages[0], ChatEntry::Thinking { content, .. } if content == "Still thinking...")
        );
    }

    #[test]
    fn finalize_empty_streaming_buffer() {
        let mut app = test_app();
        app.streaming_buffer.clear();
        let msg_count = app.messages.len();
        app.finalize_response();
        // No messages should be added
        assert_eq!(app.messages.len(), msg_count);
    }

    #[test]
    fn finalize_only_whitespace_think_tag() {
        let mut app = test_app();
        app.streaming_buffer = "<think>   </think>Actual answer.".into();
        app.finalize_response();

        // Whitespace-only thinking should not produce a Thinking entry
        for entry in &app.messages {
            assert!(!matches!(entry, ChatEntry::Thinking { .. }));
        }
        assert!(
            matches!(app.messages.last(), Some(ChatEntry::Assistant(s)) if s == "Actual answer.")
        );
    }

    #[test]
    fn finalize_text_before_and_after_think() {
        let mut app = test_app();
        app.streaming_buffer = "Prefix <think>reasoning</think> Suffix".into();
        app.finalize_response();

        let mut found_thinking = false;
        let mut found_assistant = false;
        for entry in &app.messages {
            match entry {
                ChatEntry::Thinking { content, .. } if content == "reasoning" => {
                    found_thinking = true
                }
                ChatEntry::Assistant(s) if s.contains("Prefix") && s.contains("Suffix") => {
                    found_assistant = true
                }
                _ => {}
            }
        }
        assert!(found_thinking);
        assert!(found_assistant);
    }

    #[test]
    fn finalize_resets_thinking_state() {
        let mut app = test_app();
        app.in_thinking = true;
        app.thinking_buffer = "leftover".into();
        app.streaming_buffer = "response".into();
        app.finalize_response();

        assert!(!app.in_thinking);
        assert!(app.thinking_buffer.is_empty());
    }

    // --- handle_tool_result ---

    #[tokio::test]
    async fn handle_tool_result_success() {
        let mut app = test_app();
        app.handle_tool_result("call_1".into(), "output text".into(), true);

        assert!(matches!(&app.messages[0], ChatEntry::ToolOutput(s) if s == "output text"));
        let conv_last = app.conversation.last().unwrap();
        assert_eq!(conv_last.role, "tool");
        assert_eq!(conv_last.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(conv_last.content.as_deref(), Some("output text"));
    }

    #[tokio::test]
    async fn handle_tool_result_failure() {
        let mut app = test_app();
        app.handle_tool_result("call_2".into(), "some error".into(), false);

        assert!(matches!(&app.messages[0], ChatEntry::ToolOutput(s) if s.contains("Error:")));
        let conv_last = app.conversation.last().unwrap();
        assert!(conv_last.content.as_deref().unwrap().contains("Error:"));
    }

    #[tokio::test]
    async fn handle_tool_result_uses_full_result_not_live_buffer() {
        let mut app = test_app();
        // The live view buffer is only for display while a command runs.
        app.tool_output_buffer = "partial".into();
        app.handle_tool_result("call_3".into(), "line1\nline2\n(exit code 1)".into(), false);
        assert!(app.tool_output_buffer.is_empty());
        let content = app.conversation.last().unwrap().content.clone().unwrap();
        assert!(
            content.contains("line1") && content.contains("(exit code 1)"),
            "{content}"
        );
        assert!(!content.contains("partial"));
    }

    #[tokio::test]
    async fn permission_response_deny() {
        let mut app = test_app();
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "rm -rf /".into(),
            status: "pending".into(),
        });
        app.pending_permission = Some(PendingPermission {
            tool_name: "shell".into(),
            command: "rm -rf /".into(),
            tool_call_id: "call_deny".into(),
            arguments: r#"{"command":"rm -rf /"}"#.into(),
            key: "rm -rf /".into(),
            caller: Caller::Main,
        });

        app.handle_permission_response(false, false);

        assert!(app.pending_permission.is_none());
        // The last ToolCall entry should be "denied" (messages may have more
        // entries appended by process_next_tool_call, so search backwards)
        let denied = app
            .messages
            .iter()
            .any(|m| matches!(m, ChatEntry::ToolCall { status, .. } if status == "denied"));
        assert!(denied);
        // Should have added a permission denied tool message
        let tool_msg = app.conversation.iter().find(|m| m.role == "tool").unwrap();
        assert!(
            tool_msg
                .content
                .as_deref()
                .unwrap()
                .contains("Permission denied")
        );
    }

    #[test]
    fn permission_response_no_pending() {
        let mut app = test_app();
        let msg_count = app.messages.len();
        app.handle_permission_response(true, false);
        // Should be a no-op
        assert_eq!(app.messages.len(), msg_count);
    }

    // --- init command ---

    #[tokio::test]
    async fn slash_init_agents_already_exists() {
        let mut app = test_app();
        // /init either reports "already exists" or starts generating.
        // In the test working dir (project root), AGENTS.md may or may not
        // exist. Either outcome is valid.
        app.handle_slash_command("/init");
        let has_relevant_msg = app.messages.iter().any(|m| {
            matches!(m,
                ChatEntry::System(s) if s.contains("AGENTS.md already exists") || s.contains("Generating"))
            || matches!(m, ChatEntry::User(s) if s.contains("Examine this project"))
        });
        assert!(has_relevant_msg);
    }

    // --- process_next_tool_call ---

    #[tokio::test]
    async fn process_next_tool_call_session_allowed() {
        let mut app = test_app();
        // read_file is in session_allow by default
        app.pending_tool_calls.push(ToolCall {
            id: "call_read".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path": "/nonexistent"}"#.into(),
            },
        });

        app.process_next_tool_call();

        // Should have been allowed (status "allowed") because read_file is in session_allow
        let has_allowed = app
            .messages
            .iter()
            .any(|m| matches!(m, ChatEntry::ToolCall { status, .. } if status == "allowed"));
        assert!(has_allowed);
    }

    #[test]
    fn process_next_tool_call_shell_needs_permission() {
        let mut app = test_app();
        app.pending_tool_calls.push(ToolCall {
            id: "call_shell".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command": "rm -rf /"}"#.into(),
            },
        });

        app.process_next_tool_call();

        // Should be pending permission
        assert!(app.pending_permission.is_some());
        let has_pending = app
            .messages
            .iter()
            .any(|m| matches!(m, ChatEntry::ToolCall { status, .. } if status == "pending"));
        assert!(has_pending);
    }

    #[tokio::test]
    async fn process_next_tool_call_yolo_bypasses_permission() {
        let mut app = test_app();
        app.yolo = true;
        app.pending_tool_calls.push(ToolCall {
            id: "call_yolo".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command": "echo yolo"}"#.into(),
            },
        });

        app.process_next_tool_call();

        // Should be auto-allowed
        let has_allowed = app
            .messages
            .iter()
            .any(|m| matches!(m, ChatEntry::ToolCall { status, .. } if status == "allowed"));
        assert!(has_allowed);
        assert!(app.pending_permission.is_none());
    }

    // --- finalize_response with tool calls ---

    #[tokio::test]
    async fn finalize_response_with_assembled_tool_calls() {
        let mut app = test_app();
        // Simulate assembled tool calls (as if streamed in via ToolCallDelta)
        app.assembling_tool_calls.insert(
            0,
            ToolCall {
                id: "call_assembled".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path": "/tmp/test"}"#.into(),
                },
            },
        );

        app.finalize_response();

        // Should have pushed the assistant message with tool_calls
        let assistant_msg = app
            .conversation
            .iter()
            .find(|m| m.role == "assistant" && m.tool_calls.is_some());
        assert!(assistant_msg.is_some());
        let tool_calls = assistant_msg.unwrap().tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].function.name, "read_file");
    }

    // --- StreamEvent::Done triggers finalize ---

    #[tokio::test]
    async fn stream_event_done_triggers_finalize() {
        let mut app = test_app();
        app.streaming_buffer = "final answer".into();
        app.handle_stream_event(StreamEvent::Done);

        // finalize_response should have been called
        assert!(app.streaming_buffer.is_empty());
        assert!(matches!(&app.messages[0], ChatEntry::Assistant(s) if s == "final answer"));
    }

    // --- handle_permission_response with save ---

    #[tokio::test]
    async fn permission_response_allow_with_save() {
        let mut app = test_app();
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "git status".into(),
            status: "pending".into(),
        });
        app.pending_tool_calls.push(ToolCall {
            id: "call_save".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"git status"}"#.into(),
            },
        });
        app.pending_permission = Some(PendingPermission {
            tool_name: "shell".into(),
            command: "git status".into(),
            tool_call_id: "call_save".into(),
            arguments: r#"{"command":"git status"}"#.into(),
            key: "git status".into(),
            caller: Caller::Main,
        });

        app.handle_permission_response(true, true);

        // The command should now be permanently allowed
        assert!(app.permissions.is_allowed("git status"));
    }

    // --- permission_response deny with pending_tool_calls ---

    #[tokio::test]
    async fn permission_response_deny_removes_from_pending() {
        let mut app = test_app();
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "rm -rf".into(),
            status: "pending".into(),
        });
        app.pending_tool_calls.push(ToolCall {
            id: "call_deny2".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"rm -rf"}"#.into(),
            },
        });
        app.pending_permission = Some(PendingPermission {
            tool_name: "shell".into(),
            command: "rm -rf".into(),
            tool_call_id: "call_deny2".into(),
            arguments: r#"{"command":"rm -rf"}"#.into(),
            key: "rm -rf".into(),
            caller: Caller::Main,
        });

        app.handle_permission_response(false, false);

        // pending_tool_calls should be empty now (the one entry was removed)
        assert!(app.pending_tool_calls.is_empty());
    }

    // --- submit_message regular (non-slash) ---

    #[tokio::test]
    async fn submit_regular_message() {
        let mut app = test_app();
        app.input_buffer = "Hello, how are you?".into();
        app.submit_message();

        assert!(app.input_buffer.is_empty());
        assert!(matches!(&app.messages[0], ChatEntry::User(s) if s == "Hello, how are you?"));
        let last_conv = app.conversation.last().unwrap();
        assert_eq!(last_conv.role, "user");
        assert_eq!(last_conv.content.as_deref(), Some("Hello, how are you?"));
    }

    // --- App::new with missing server config ---

    #[test]
    fn app_new_with_missing_server_config() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = AppConfig::default();
        // Remove the "local" server so the fallback kicks in
        config.servers.clear();
        config.defaults.server = "nonexistent".into();
        let mcp_config = McpConfig::default();
        let app = App::new(config, mcp_config, tx, None).unwrap();

        // Should fall back to default "Local Ollama"
        assert_eq!(app.active_server_name, "Local Ollama");
    }

    // --- App::new ---

    #[test]
    fn app_new_default_state() {
        let app = test_app();
        assert!(app.messages.is_empty());
        assert!(app.input_buffer.is_empty());
        assert!(app.streaming_buffer.is_empty());
        assert_eq!(app.active_model, "llama3:8b");
        assert_eq!(app.active_server_name, "Local Ollama");
        // 9 built-in + todo + subagent + web tools (research only if claude/codex is installed)
        assert_eq!(app.tool_count, 11 + crate::web::definitions().len());
        assert!(!app.should_quit);
        assert!(!app.yolo);
        assert!(app.pending_permission.is_none());
        assert!(app.pending_tool_calls.is_empty());
    }

    #[test]
    fn default_policy_allows_reads_and_project_writes_only() {
        let app = test_app();
        for t in ["read_file", "list_files", "grep", "todo", "web_fetch"] {
            assert_eq!(app.decide(t, "{}"), Decision::Allow, "{t}");
        }
        assert_eq!(
            app.decide("write_file", r#"{"path":"x.txt"}"#),
            Decision::Allow
        );
        assert!(matches!(
            app.decide("write_file", r#"{"path":"/etc/x"}"#),
            Decision::Ask { .. }
        ));
        assert!(matches!(
            app.decide("shell", r#"{"command":"ls"}"#),
            Decision::Ask { .. }
        ));
    }

    #[test]
    fn todo_items_start_empty() {
        let app = test_app();
        assert!(app.todo_items.is_empty());
    }

    #[test]
    fn todo_tool_definitions_are_present() {
        let app = test_app();
        let defs = app.todo_tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert_eq!(names, ["todo"]);
        let props = &defs[0].function.parameters["properties"];
        assert!(
            props["items"].is_object() && props["done"].is_object() && props["clear"].is_object()
        );
    }

    #[test]
    fn handle_todo_tool_sets_items() {
        let mut app = test_app();
        app.handle_todo_tool(r#"{"items":["first","second","third"]}"#);
        assert_eq!(app.todo_items.len(), 3);
        assert_eq!(app.todo_items[0].text, "first");
        assert_eq!(app.todo_items[1].text, "second");
        assert_eq!(app.todo_items[2].text, "third");
        assert!(app.todo_items.iter().all(|t| !t.done));
    }

    #[test]
    fn handle_todo_tool_replaces_existing() {
        let mut app = test_app();
        app.handle_todo_tool(r#"{"items":["old"]}"#);
        app.handle_todo_tool(r#"{"items":["new1","new2"]}"#);
        assert_eq!(app.todo_items.len(), 2);
        assert_eq!(app.todo_items[0].text, "new1");
    }

    #[test]
    fn handle_todo_complete_marks_done() {
        let mut app = test_app();
        app.handle_todo_tool(r#"{"items":["a","b","c"]}"#);
        let result = app.handle_todo_complete(r#"{"index":1}"#);
        assert!(app.todo_items[1].done);
        assert!(!app.todo_items[0].done);
        assert!(result.unwrap().contains("Completed"));
    }

    #[test]
    fn handle_todo_complete_out_of_bounds() {
        let mut app = test_app();
        app.handle_todo_tool(r#"{"items":["a"]}"#);
        let result = app.handle_todo_complete(r#"{"index":5}"#);
        assert!(result.unwrap_err().contains("Invalid"));
    }

    #[test]
    fn handle_todo_tool_invalid_json() {
        let mut app = test_app();
        let result = app.handle_todo_tool("not json");
        assert!(result.contains("Invalid todo arguments"));
        assert!(app.todo_items.is_empty());
    }

    #[test]
    fn handle_todo_complete_invalid_json() {
        let mut app = test_app();
        let result = app.handle_todo_complete(r#"{"index": "not a number"}"#);
        assert!(
            result
                .unwrap_err()
                .contains("Invalid todo_complete arguments")
        );
    }

    #[test]
    fn handle_wipe_todo_clears_list() {
        let mut app = test_app();
        app.handle_todo_tool(r#"{"items":["a","b"]}"#);
        app.handle_wipe_todo();
        assert!(app.todo_items.is_empty());
    }

    #[test]
    fn subagent_state_defaults() {
        let app = test_app();
        assert!(app.subagent_states.is_empty());
        assert_eq!(app.subagents_pending, 0);
        assert!(app.subagent_call_id.is_none());
    }

    #[test]
    fn handle_subagent_token_appends_to_buffer() {
        let mut app = test_app();
        app.subagent_states
            .push(crate::subagent::SubagentState::new(0, None, "test"));
        app.subagents_pending = 1;
        app.handle_subagent_stream(0, StreamEvent::Token("hello".into()));
        assert_eq!(app.subagent_states[0].streaming_buffer, "hello");
    }

    #[test]
    fn handle_subagent_token_adds_chat_entry() {
        let mut app = test_app();
        app.subagent_states
            .push(crate::subagent::SubagentState::new(0, None, "test"));
        app.subagents_pending = 1;
        app.handle_subagent_stream(0, StreamEvent::Token("hello".into()));
        assert!(matches!(
            app.messages.last(),
            Some(ChatEntry::SubagentOutput { index: 0, text }) if text == "hello"
        ));
    }

    #[tokio::test]
    async fn handle_subagent_tool_result_adds_to_conversation() {
        let mut app = test_app();
        let mut state = crate::subagent::SubagentState::new(0, None, "test");
        state.pending_tool_calls.push(ToolCall {
            id: "tc_1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        });
        app.subagent_states.push(state);
        app.subagents_pending = 1;
        app.subagent_call_id = Some("parent_call".into());

        app.handle_subagent_tool_result(0, "tc_1".into(), "file contents".into(), true);
        let last_msg = app.subagent_states[0].conversation.last().unwrap();
        assert_eq!(last_msg.role, "tool");
        assert_eq!(last_msg.content.as_deref(), Some("file contents"));
        assert_eq!(last_msg.tool_call_id.as_deref(), Some("tc_1"));
    }

    #[test]
    fn subagent_done_without_tools_marks_complete() {
        let mut app = test_app();
        app.subagent_states
            .push(crate::subagent::SubagentState::new(0, None, "test"));
        app.subagents_pending = 1;
        app.subagent_call_id = Some("call_1".into());
        app.subagent_states[0].streaming_buffer = "result text".into();
        app.handle_subagent_stream(0, StreamEvent::Done);
        assert!(app.subagent_states[0].done);
        assert_eq!(app.subagents_pending, 0);
    }

    // --- turn state ---

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    fn submit(app: &mut App, text: &str) {
        app.set_input(text.into());
        app.submit_message();
    }

    /// An app whose model just asked for a shell command that needs approval.
    fn app_at_prompt() -> App {
        let mut app = test_app();
        app.assembling_tool_calls
            .insert(0, call("c1", "shell", r#"{"command":"echo hi"}"#));
        app.finalize_response();
        assert!(app.pending_permission.is_some());
        app.permission_since -= std::time::Duration::from_secs(5);
        app
    }

    #[tokio::test]
    async fn message_while_busy_is_queued_then_sent() {
        let mut app = test_app();
        submit(&mut app, "one");
        let len = app.conversation.len();
        // The reply has started: still busy.
        app.handle_stream_event(StreamEvent::Token("answer".into()));
        assert!(app.busy());
        submit(&mut app, "two");
        app.on_idle();
        assert_eq!(app.conversation.len(), len);
        app.handle_stream_event(StreamEvent::Done);
        app.on_idle();
        let roles: Vec<&str> = app.conversation[len - 1..]
            .iter()
            .map(|m| m.role.as_str())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert!(app.queued_input.is_empty() && app.busy());
    }

    #[tokio::test]
    async fn send_now_goes_into_the_next_request_before_queued_text() {
        let mut app = test_app();
        submit(&mut app, "one");
        app.handle_stream_event(StreamEvent::Token("working".into()));
        submit(&mut app, "later");
        app.set_input("also check X".into());
        app.send_now();
        assert!(app.input_buffer.is_empty());
        assert_eq!(app.steer_input, ["also check X"]);
        // Before the next request (e.g. after tool results) it is added.
        let len = app.conversation.len();
        app.inject_steer();
        assert_eq!(app.conversation.len(), len + 1);
        assert_eq!(
            app.conversation[len].content.as_deref(),
            Some("also check X")
        );
        assert!(app.steer_input.is_empty());
        assert_eq!(app.queued_input, ["later"]);
    }

    #[tokio::test]
    async fn send_queue_interrupts_once_and_includes_the_draft_last() {
        let mut app = test_app();
        submit(&mut app, "initial");
        app.handle_stream_event(StreamEvent::Token("partial answer".into()));
        let turn = app.turn;
        app.send_queue_now();
        assert_eq!(turn, app.turn);
        submit(&mut app, "first");
        submit(&mut app, "second");
        app.set_input("draft".into());
        app.send_queue_now();
        assert_eq!(app.turn, turn + 1);
        assert!(app.queued_input.is_empty() && app.input_buffer.is_empty());
        let mut history = app.conversation.iter().rev();
        assert_eq!(
            history.next().unwrap().content.as_deref(),
            Some("first\n\nsecond\n\ndraft")
        );
        assert_eq!(
            history.next().unwrap().content.as_deref(),
            Some("partial answer")
        );
        assert!(app.busy());
    }

    #[tokio::test]
    async fn enter_on_an_empty_line_sends_the_queue_now() {
        let mut app = test_app();
        submit(&mut app, "one");
        app.handle_stream_event(StreamEvent::Token("working".into()));
        submit(&mut app, "later");
        assert_eq!(app.queued_input, ["later"]);
        // Right after typing it is taken for a double press: nothing moves.
        app.last_typed = Some(std::time::Instant::now());
        app.press_enter();
        assert_eq!(app.queued_input, ["later"]);
        app.last_typed = None;
        app.press_enter();
        assert!(app.queued_input.is_empty());
        assert_eq!(app.steer_input, ["later"]);
        let len = app.conversation.len();
        app.inject_steer();
        // No time stamp unless [defaults] timestamp_messages is on.
        assert_eq!(app.conversation[len].content.as_deref(), Some("later"));
        app.config.defaults.timestamp_messages = true;
        assert!(app.stamp("x".into()).ends_with(" UTC]\nx"));
    }

    #[tokio::test]
    async fn send_now_when_the_reply_ends_goes_before_the_queue() {
        let mut app = test_app();
        submit(&mut app, "one");
        app.handle_stream_event(StreamEvent::Token("answer".into()));
        submit(&mut app, "queued");
        app.set_input("now".into());
        app.send_now();
        app.handle_stream_event(StreamEvent::Done);
        app.on_idle();
        assert_eq!(
            app.conversation.last().unwrap().content.as_deref(),
            Some("now")
        );
        assert_eq!(app.queued_input, ["queued"]);
    }

    #[tokio::test]
    async fn send_now_when_idle_is_a_normal_send_and_stop_returns_both() {
        let mut app = test_app();
        app.set_input("hi".into());
        app.send_now();
        assert!(app.steer_input.is_empty() && app.busy());
        app.handle_stream_event(StreamEvent::Token("x".into()));
        submit(&mut app, "q");
        app.set_input("s".into());
        app.send_now();
        app.abort_streaming();
        assert_eq!(app.input_buffer, "s\nq");
    }

    #[tokio::test]
    async fn subagent_phases_follow_a_tool_round() {
        use crate::subagent::{Phase, SubagentState};
        let mut app = test_app();
        app.subagent_states = vec![SubagentState::new(0, None, "a")];
        app.subagents_pending = 1;
        app.subagent_call_id = Some("call".into());
        app.handle_subagent_stream(
            0,
            StreamEvent::PromptProgress(crate::api::types::PromptProgress {
                total: 100,
                cache: 0,
                processed: 50,
                time_ms: 10,
            }),
        );
        assert!(matches!(app.subagent_states[0].phase, Phase::Reading(_)));
        app.handle_subagent_stream(0, StreamEvent::Reasoning("hm".into()));
        // Progress after the reply started does not move it back.
        app.handle_subagent_stream(
            0,
            StreamEvent::PromptProgress(crate::api::types::PromptProgress {
                total: 100,
                cache: 0,
                processed: 60,
                time_ms: 10,
            }),
        );
        assert_eq!(app.subagent_states[0].phase, Phase::Thinking);
        app.handle_subagent_stream(0, StreamEvent::Token("done".into()));
        app.handle_subagent_stream(0, StreamEvent::Done);
        assert_eq!(app.subagent_states[0].phase, Phase::Done);
        assert_eq!(app.subagents_pending, 0);
    }

    #[test]
    fn stop_and_clear_drop_pending_side_work() {
        let mut app = test_app();
        app.subagent_states = vec![crate::subagent::SubagentState::new(0, None, "a")];
        app.stop_turn();
        assert!(
            app.subagent_states.is_empty(),
            "no status lines after a stop"
        );
    }

    #[tokio::test]
    async fn stop_discards_half_a_tool_call_and_returns_queued_text() {
        let mut app = test_app();
        submit(&mut app, "one");
        app.handle_stream_event(StreamEvent::Token("partial".into()));
        app.assembling_tool_calls
            .insert(0, call("c1", "write_file", r#"{"path":"x"#));
        submit(&mut app, "two");
        let turn = app.turn;
        app.abort_streaming();
        assert!(app.idle() && app.pending_tool_calls.is_empty());
        assert_ne!(app.turn, turn);
        assert_eq!(app.input_buffer, "two");
        let last = app.conversation.last().unwrap();
        assert_eq!(last.content.as_deref(), Some("partial"));
        assert!(last.tool_calls.is_none());
    }

    #[tokio::test]
    async fn stop_during_tools_answers_every_call() {
        let mut app = test_app();
        app.assembling_tool_calls
            .insert(0, call("c1", "shell", r#"{"command":"echo hi"}"#));
        app.assembling_tool_calls
            .insert(1, call("c2", "shell", r#"{"command":"echo ho"}"#));
        app.finalize_response();
        app.abort_streaming();
        assert!(app.idle());
        let ids: Vec<_> = app
            .conversation
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(ids, ["c1", "c2"]);
        // Nothing is added for calls that have a result.
        let len = app.conversation.len();
        app.stop_turn();
        assert_eq!(app.conversation.len(), len);
    }

    #[tokio::test]
    async fn failed_request_leaves_the_app_usable() {
        let mut app = test_app();
        submit(&mut app, "one");
        app.handle_stream_failed("500".into());
        assert!(app.idle());
        assert!(matches!(app.messages.last(), Some(ChatEntry::System(s)) if s == "Error: 500"));
        submit(&mut app, "two");
        assert!(app.busy() && app.queued_input.is_empty());
    }

    #[tokio::test]
    async fn clear_drops_work_in_progress() {
        let mut app = app_at_prompt();
        app.conversation.push(Message {
            role: "system".into(),
            content: Some("[Background task]".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        let turn = app.turn;
        submit(&mut app, "/clear");
        assert!(app.idle());
        assert_ne!(app.turn, turn);
        assert!(
            app.conversation
                .iter()
                .all(|m| m.role == "system" && m.content.as_deref() != Some("[Background task]"))
        );
        // Nothing to say: no request.
        app.on_idle();
        assert!(app.idle());
    }

    // --- permission prompt ---

    #[tokio::test]
    async fn enter_on_an_empty_line_always_allows() {
        let mut app = app_at_prompt();
        app.press_enter();
        assert!(app.pending_permission.is_none());
        assert!(app.permissions.is_allowed("echo hi"));
        assert!(!app.permissions.is_allowed("echo ho"));
    }

    #[tokio::test]
    async fn typing_does_not_answer_the_prompt() {
        use crate::line_edit::EditOp;
        let mut app = app_at_prompt();
        for c in "a s d".chars() {
            app.edit_input(EditOp::Insert(c));
        }
        app.press_enter(); // a message: queued
        app.press_enter(); // one Enter too many
        assert!(app.pending_permission.is_some());
        assert_eq!(app.queued_input, ["a s d"]);
        app.edit_input(EditOp::Insert('x'));
        app.edit_input(EditOp::Backspace);
        app.press_enter();
        app.paste("\n");
        assert!(app.pending_permission.is_some());
    }

    #[tokio::test]
    async fn prompt_that_just_appeared_takes_no_answer() {
        let mut app = app_at_prompt();
        app.permission_since = std::time::Instant::now();
        app.press_enter();
        assert!(app.pending_permission.is_some());
    }

    #[tokio::test]
    async fn prompt_is_answered_by_commands() {
        for (cmd, allowed, saved) in [
            ("/always", true, true),
            ("/allow", true, false),
            ("/deny", false, false),
            ("/always echo *", true, true),
            ("/stop", false, false),
        ] {
            let mut app = app_at_prompt();
            submit(&mut app, cmd);
            assert!(app.pending_permission.is_none(), "{cmd}");
            let denied = app.conversation.iter().any(|m| m.role == "tool");
            assert_eq!(!denied, allowed, "{cmd}");
            assert_eq!(app.permissions.is_allowed("echo hi"), saved, "{cmd}");
        }
        // a pattern for something else does not let this one through
        let mut app = app_at_prompt();
        submit(&mut app, "/always git *");
        assert!(app.pending_permission.is_some());
        submit(&mut test_app(), "/allow");
    }

    #[tokio::test]
    async fn slash_at_a_prompt_offers_the_answers_first() {
        let mut app = app_at_prompt();
        app.edit_input(crate::line_edit::EditOp::Insert('/'));
        let names: Vec<String> = app.menu().into_iter().map(|m| m.name).collect();
        assert_eq!(names[..3], ["/always", "/allow", "/deny"]);
    }

    // --- subagents ---

    fn app_with_agents(n: usize) -> App {
        let mut app = test_app();
        for i in 0..n {
            app.subagent_states
                .push(crate::subagent::SubagentState::new(i, None, "x"));
        }
        app.subagents_pending = n;
        app.subagent_call_id = Some("parent".into());
        app
    }

    #[tokio::test]
    async fn two_agents_asking_at_once_are_both_asked() {
        let mut app = app_with_agents(2);
        for i in 0..2 {
            let args = format!(r#"{{"command":"echo {i}"}}"#);
            app.subagent_states[i]
                .assembling_tool_calls
                .insert(0, call(&format!("c{i}"), "shell", &args));
            app.handle_subagent_stream(i, StreamEvent::Done);
        }
        assert_eq!(app.pending_permission.as_ref().unwrap().tool_call_id, "c0");
        app.handle_permission_response(false, false);
        assert_eq!(app.pending_permission.as_ref().unwrap().tool_call_id, "c1");
        app.handle_permission_response(false, false);
        assert!(app.pending_permission.is_none());
        for s in &app.subagent_states {
            assert_eq!(s.conversation.last().unwrap().role, "tool");
        }
    }

    #[tokio::test]
    async fn failed_agent_finishes() {
        let mut app = app_with_agents(1);
        app.handle_subagent_failed(0, "boom".into());
        assert_eq!(app.subagents_pending, 0);
        assert!(app.subagent_states[0].result_parts[0].contains("boom"));
    }

    #[test]
    fn no_agents_is_an_error() {
        assert!(crate::subagent::parse_args(r#"{"agents":[]}"#).is_err());
    }
}

#[cfg(test)]
mod mdc_tests {
    use super::*;

    #[test]
    fn parse_always_apply_mdc() {
        let text = "---\nalwaysApply: true\n---\n\n# Rust Standards\n\nUse edition 2024.";
        let (fm, content) = parse_mdc_frontmatter(text).unwrap();
        assert!(fm.contains("alwaysApply: true"));
        assert!(content.contains("Rust Standards"));
    }

    #[test]
    fn extract_list_globs() {
        let fm = "description: test\nglobs:\n  - src/**/*.rs\n  - tests/*.rs\nalwaysApply: false";
        let globs = extract_mdc_globs(fm);
        assert_eq!(globs, vec!["src/**/*.rs", "tests/*.rs"]);
    }

    #[test]
    fn extract_inline_globs() {
        let fm = "globs: \"*.ts\", \"*.tsx\"\nalwaysApply: false";
        let globs = extract_mdc_globs(fm);
        assert_eq!(globs, vec!["*.ts", "*.tsx"]);
    }

    #[test]
    fn no_globs_no_always_apply_skipped() {
        let fm = "description: manual rule\nalwaysApply: false";
        let globs = extract_mdc_globs(fm);
        assert!(globs.is_empty());
    }

    #[test]
    fn parse_mdc_no_frontmatter() {
        let text = "Just content, no frontmatter.";
        let (fm, content) = parse_mdc_frontmatter(text).unwrap();
        assert!(fm.is_empty());
        assert_eq!(content, text);
    }

    #[test]
    fn parse_mdc_unclosed_frontmatter() {
        let text = "---\nalwaysApply: true\nContent without closing.";
        let result = parse_mdc_frontmatter(text);
        // Unclosed frontmatter returns None
        assert!(result.is_none());
    }

    #[test]
    fn extract_mdc_globs_comment_in_list() {
        let fm = "globs:\n  - src/**/*.rs\n  # comment\n  - tests/*.rs";
        let globs = extract_mdc_globs(fm);
        assert_eq!(globs, vec!["src/**/*.rs", "tests/*.rs"]);
    }

    #[test]
    fn extract_mdc_globs_ends_on_non_list_line() {
        let fm = "globs:\n  - *.rs\ndescription: some rule";
        let globs = extract_mdc_globs(fm);
        assert_eq!(globs, vec!["*.rs"]);
    }

    #[test]
    fn extract_mdc_globs_single_inline_glob() {
        let fm = "globs: *.py\nalwaysApply: false";
        let globs = extract_mdc_globs(fm);
        assert_eq!(globs, vec!["*.py"]);
    }

    #[test]
    fn extract_mdc_globs_empty_inline() {
        let fm = "globs:\nalwaysApply: false";
        let globs = extract_mdc_globs(fm);
        // Empty globs line, no list follows (next line is a different key)
        assert!(globs.is_empty());
    }

    #[test]
    fn load_mdc_rules_nonexistent_dir() {
        let dir = std::path::PathBuf::from("/tmp/chatus-test-mdc-nonexistent-xyz");
        let rules = load_mdc_rules(&dir);
        assert!(rules.is_empty());
    }

    #[test]
    fn load_mdc_rules_always_apply() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-always");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        std::fs::write(
            rules_dir.join("style.mdc"),
            "---\nalwaysApply: true\n---\n\nUse consistent formatting.",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert_eq!(rules.len(), 1);
        assert!(rules[0].contains("Use consistent formatting."));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_mdc_rules_empty_content_skipped() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-empty");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        std::fs::write(
            rules_dir.join("empty.mdc"),
            "---\nalwaysApply: true\n---\n   ",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert!(rules.is_empty());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_mdc_rules_non_mdc_files_skipped() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-nonmdc");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        std::fs::write(rules_dir.join("readme.md"), "# Not an MDC file").unwrap();
        std::fs::write(
            rules_dir.join("actual.mdc"),
            "---\nalwaysApply: true\n---\n\nReal rule.",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert_eq!(rules.len(), 1);

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_mdc_rules_manual_trigger_skipped() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-manual");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        // No globs, not alwaysApply — this is manual-trigger only
        std::fs::write(
            rules_dir.join("manual.mdc"),
            "---\ndescription: manual\nalwaysApply: false\n---\n\nManual rule content.",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert!(rules.is_empty());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_mdc_rules_with_matching_glob() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-glob");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        // Create a file that matches the glob
        std::fs::write(dir.join("test.rs"), "fn main() {}").unwrap();

        std::fs::write(
            rules_dir.join("rust.mdc"),
            "---\nglobs: *.rs\nalwaysApply: false\n---\n\nRust style rules.",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert_eq!(rules.len(), 1);
        assert!(rules[0].contains("Rust style rules."));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_mdc_rules_with_non_matching_glob() {
        let dir = std::env::temp_dir().join("chatus-test-mdc-noglob");
        let rules_dir = dir.join(".cursor/rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&rules_dir).unwrap();

        // No .py files in this temp dir
        std::fs::write(
            rules_dir.join("python.mdc"),
            "---\nglobs: *.py\nalwaysApply: false\n---\n\nPython rules.",
        )
        .unwrap();

        let rules = load_mdc_rules(&dir);
        assert!(rules.is_empty());

        std::fs::remove_dir_all(dir).ok();
    }
}
