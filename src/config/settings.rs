use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone)]
pub struct AppConfig {
    #[serde(default)]
    pub servers: HashMap<String, ServerConfig>,
    #[serde(default)]
    pub defaults: DefaultsConfig,
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    #[allow(dead_code)] // `[background] poll_interval` is no longer used
    pub background: BackgroundConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub research: ResearchConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub live: LiveConfig,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub thinking: ThinkingConfig,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub seamless: SeamlessConfig,
    /// Streams of events from other programs (`[[events]]`): a market monitor
    /// that tells the chat when a coin moves, for example.
    #[serde(default)]
    pub events: Vec<EventSourceConfig>,
}

/// One `[[events]]` entry: a program that tells the chat when something
/// happens. It serves `GET /events` (one JSON object per line); see
/// `crate::events` for the lines. The address and the token come from an
/// mcp.json server (`mcp`), or from `url` and `token_file`.
#[derive(Debug, Deserialize, Clone)]
pub struct EventSourceConfig {
    /// What the messages call it: `[Event · market · WARNING · 14:02] ...`.
    pub name: String,
    /// Take the address and headers of this server in mcp.json (its path is
    /// replaced by `/events`): the token stays in one place.
    #[serde(default)]
    pub mcp: String,
    /// Or: the address of the program, without `/events`.
    #[serde(default)]
    pub url: String,
    /// With `url`: a file with the bearer token.
    #[serde(default)]
    pub token_file: String,
    /// Events below this severity are ignored: INFO, WARNING, ACTION_REQUIRED, CRITICAL.
    #[serde(default = "default_event_severity")]
    pub min_severity: String,
    /// Events older than this are skipped, for example those that came while
    /// chatus was not running.
    #[serde(default = "default_event_age")]
    pub max_age_minutes: u64,
    /// Replaces the line that ends each event message.
    #[serde(default)]
    pub note: String,
    /// Events at or above this severity stop the reply the model is writing
    /// (never a tool that runs) and are read at once; "off": they wait for its
    /// next request. The thinking it lost is at most what it wrote so far.
    #[serde(default = "default_event_interrupt")]
    pub interrupt: String,
    /// Thinking tokens for the first reply to an event: react fast, think
    /// more only if acting (0: as the thinking level says).
    #[serde(default = "default_event_thinking")]
    pub react_thinking: u32,
    #[serde(default = "default_true")]
    pub on: bool,
}

fn default_event_severity() -> String {
    "INFO".into()
}

fn default_event_age() -> u64 {
    30
}

fn default_event_interrupt() -> String {
    "WARNING".into()
}

fn default_event_thinking() -> u32 {
    1500
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    pub name: String,
    pub url: String,
    pub api_key: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct DefaultsConfig {
    #[serde(default = "default_server")]
    pub server: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_show_thinking")]
    pub show_thinking: bool,
    /// Start with the prompt view on (system messages and tools in the log).
    #[serde(default)]
    pub show_prompt: bool,
    /// Scroll the chat log with the mouse wheel. While on, select text with
    /// Shift+drag (Option+drag in iTerm2); /mouse toggles it.
    #[serde(default = "default_true")]
    pub mouse_scroll: bool,
    /// Put the current time ("[Wed 2026-12-09 10:51 UTC]") in front of each
    /// user message, so the model always knows it. Off by default.
    #[serde(default)]
    pub timestamp_messages: bool,
    /// Thinking level at start: default, off, low, medium, high, max.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Thinking token budget at start (strata/llama.cpp).
    #[serde(default)]
    pub reasoning_budget_tokens: Option<u32>,
    /// Run every tool without asking, as `--yolo` does; `--ask` turns it off
    /// for one run. Off by default.
    #[serde(default)]
    pub yolo: bool,
}

fn default_server() -> String {
    "local".into()
}
fn default_model() -> String {
    "llama3:8b".into()
}
fn default_show_thinking() -> bool {
    true
}
fn default_true() -> bool {
    true
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            server: default_server(),
            model: default_model(),
            show_thinking: default_show_thinking(),
            show_prompt: false,
            mouse_scroll: true,
            timestamp_messages: false,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            yolo: false,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ThemeConfig {
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default)]
    pub colors: HashMap<String, String>,
}

fn default_preset() -> String {
    "auto".into()
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: default_preset(),
            colors: HashMap::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct MemoryConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default = "default_embedding_server")]
    pub embedding_server: String,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    /// How well a memory must fit a message to be added to it: similarity,
    /// plus 0.3 if it has all the message's words. Right for bge-small.
    #[serde(default = "default_min_score")]
    pub min_score: f32,
    /// The same for passages of earlier conversations.
    #[serde(default = "default_min_score_chunks")]
    pub min_score_chunks: f32,
    /// Put before a message (not before saved texts) to embed it, if the
    /// embedding model asks for that.
    #[serde(default)]
    pub embedding_query_prefix: String,
    #[serde(default = "default_decay_half_life")]
    pub decay_half_life_days: u32,
    #[serde(default = "default_extraction_on_clear")]
    pub extraction_on_clear: bool,
    /// Archive chunk size in whitespace-separated words.
    #[serde(default = "default_chunk_words")]
    pub chunk_words: usize,
    /// Words shared between consecutive archive chunks.
    #[serde(default = "default_chunk_overlap")]
    pub chunk_overlap: usize,
    /// Max characters per text sent to the embedding model (0 = no limit).
    /// Set it for models with a small token limit: words undercount real
    /// tokens (code ~0.6 tokens/char), e.g. 800 for bge-small (512 tokens).
    /// Archive chunks are cut to fit (no text lost); a longer single input
    /// (query, saved memory) is truncated for its vector only.
    #[serde(default)]
    pub embed_max_chars: usize,
    /// Global (cross-project) memory DB. Default: <config dir>/chatus/memory.db.
    #[serde(default)]
    pub global_db: Option<std::path::PathBuf>,
    /// Seconds /exit and /quit wait for end-of-session extraction to finish.
    #[serde(default = "default_extraction_timeout")]
    pub extraction_timeout_secs: u64,
    /// Minutes between memory extractions during a session (0 = only when
    /// it ends). A continuous loop never ends its session, so without these
    /// nothing it learned was saved until /exit.
    #[serde(default = "default_extract_every_minutes")]
    pub extract_every_minutes: u64,
    /// Days archived conversation passages stay in the DB (0 = keep). Older
    /// ones are written to the memory log, then deleted with their vectors.
    #[serde(default = "default_archive_keep_days")]
    pub archive_keep_days: u64,
    /// Days a saved memory may go unused before it is removed the same way
    /// (0 = keep).
    #[serde(default)]
    pub memory_keep_days: u64,
    /// Compressed backups kept of each memory DB (0 = none).
    #[serde(default = "default_backup_keep")]
    pub backup_keep: usize,
    /// Hours between backups.
    #[serde(default = "default_backup_every_hours")]
    pub backup_every_hours: u64,
    /// Keep a copy of the notes as files for people to read, in
    /// `memory-tree/` next to each memory DB, written by a background thread
    /// of the lowest priority as the notes change. Editing the files changes
    /// nothing.
    #[serde(default = "default_true")]
    pub mirror: bool,
}

fn default_extract_every_minutes() -> u64 {
    180
}
fn default_archive_keep_days() -> u64 {
    180
}
fn default_backup_keep() -> usize {
    7
}
fn default_backup_every_hours() -> u64 {
    24
}
fn default_embedding_server() -> String {
    "local".into()
}
fn default_top_n() -> usize {
    3
}
fn default_min_score() -> f32 {
    0.57
}
fn default_min_score_chunks() -> f32 {
    0.74
}
fn default_decay_half_life() -> u32 {
    90
}
fn default_extraction_on_clear() -> bool {
    true
}
fn default_chunk_words() -> usize {
    500
}
fn default_chunk_overlap() -> usize {
    50
}
fn default_extraction_timeout() -> u64 {
    10
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            embedding_model: String::new(),
            embedding_server: default_embedding_server(),
            top_n: default_top_n(),
            min_score: default_min_score(),
            min_score_chunks: default_min_score_chunks(),
            embedding_query_prefix: String::new(),
            decay_half_life_days: default_decay_half_life(),
            extraction_on_clear: default_extraction_on_clear(),
            chunk_words: default_chunk_words(),
            chunk_overlap: default_chunk_overlap(),
            embed_max_chars: 0,
            global_db: None,
            extraction_timeout_secs: default_extraction_timeout(),
            extract_every_minutes: default_extract_every_minutes(),
            archive_keep_days: default_archive_keep_days(),
            memory_keep_days: 0,
            backup_keep: default_backup_keep(),
            backup_every_hours: default_backup_every_hours(),
            mirror: true,
        }
    }
}

/// `[tools]`: which tools are sent in full with every request and which are
/// only listed by name (the model reads them with `tool_info` and calls
/// them through `use_tool`). The tool list is part of the cached prompt
/// prefix, so deferring keeps it short without ever changing it.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ToolsConfig {
    /// Built-in tools to defer.
    pub deferred: Vec<String>,
    /// Defer MCP tools too (per server: `"alwaysLoadTools": true` in
    /// mcp.json keeps that server's tools in full).
    pub defer_mcp: bool,
    /// The `subagent` tool: "auto" (off when the server runs one request
    /// at a time, as its /props `total_slots` says), "on" or "off".
    pub subagents: String,
    /// Run Claude Code and Codex tasks (agents-mcp `claude_task`,
    /// `codex_task` and their `_reply`s) in the background when the model
    /// calls them directly, as if through bg_run: the chat goes on and the
    /// result starts a turn of its own.
    pub delegate_background: bool,
    /// CPU threads `shell` commands and stdio MCP servers may run on, with
    /// all they start (background commands; Claude Code, Codex and their
    /// scripts), as taskset writes them: "0-3,12-15". Empty: all.
    pub shell_cpus: String,
    /// Nice value of `shell` commands, 1-19. 0: as chatus itself. It counts
    /// among programs of the same cgroup, so not against an engine that runs
    /// as a system service: `shell_cpus` is for that.
    pub shell_nice: i32,
    /// Nice value of stdio MCP servers and all they start. Unset: as
    /// `shell_nice`.
    pub mcp_nice: Option<i32>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            // bg_run and its status/cancel stay in full: the model should
            // reach for them first for anything long.
            deferred: ["subagent", "research"].map(String::from).to_vec(),
            defer_mcp: true,
            subagents: "auto".into(),
            delegate_background: true,
            shell_cpus: String::new(),
            shell_nice: 0,
            mcp_nice: None,
        }
    }
}

/// `[skills]`: SKILL.md folders (see `crate::skills` for where they live).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct SkillsConfig {
    /// Tell the model which skills exist (name, description, path) and how
    /// to add one. Off: skills only run when you type /name.
    pub list_in_prompt: bool,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            list_in_prompt: true,
        }
    }
}

/// `[web]`: the built-in `web_search` and `web_fetch` tools.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct WebConfig {
    /// Offer web_search / web_fetch to the model.
    pub enabled: bool,
    /// Search backends, tried in order until one returns results:
    /// "searxng", "exa", "tavily", "brave". Keyed backends without a key
    /// (config or EXA_API_KEY / TAVILY_API_KEY / BRAVE_API_KEY) are skipped.
    pub search_backends: Vec<String>,
    pub searxng_url: String,
    pub exa_api_key: Option<String>,
    pub tavily_api_key: Option<String>,
    pub brave_api_key: Option<String>,
    /// Default number of search results (the model may ask for 1..=20).
    pub max_results: usize,
    /// Characters per web_fetch chunk; the model pages with `start`.
    pub fetch_chunk_chars: usize,
    /// Download cap per page.
    pub fetch_max_bytes: usize,
    /// HTTP timeout for searches and fetches.
    pub timeout_secs: u64,
    /// Fetched pages are cached this long (paging re-reads the cache).
    pub cache_ttl_secs: u64,
    /// Second try for pages that extract to almost nothing (JS-only sites)
    /// or PDFs: "none" or "jina" (r.jina.ai; the URL is sent to Jina).
    pub fetch_fallback: String,
    pub jina_api_key: Option<String>,
    pub user_agent: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            search_backends: vec![
                "searxng".into(),
                "exa".into(),
                "tavily".into(),
                "brave".into(),
            ],
            searxng_url: "http://127.0.0.1:8888".into(),
            exa_api_key: None,
            tavily_api_key: None,
            brave_api_key: None,
            max_results: 8,
            fetch_chunk_chars: 20_000,
            fetch_max_bytes: 5_000_000,
            timeout_secs: 20,
            cache_ttl_secs: 3600,
            fetch_fallback: "none".into(),
            jina_api_key: None,
            user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"
                .into(),
        }
    }
}

/// `[research]`: the `research` tool, which hands a question to an external
/// agent CLI (Claude Code, Codex) that searches and reads the web itself and
/// returns a report.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ResearchConfig {
    /// Backends in order of preference: "claude", "codex". The first one whose
    /// binary is found is the default; the model may pick another listed one.
    /// Empty = no research tool.
    pub backends: Vec<String>,
    pub claude_command: String,
    pub claude_model: Option<String>,
    pub codex_command: String,
    pub codex_model: Option<String>,
    pub timeout_secs: u64,
    /// Calls allowed per chatus session (each one uses your subscription).
    pub max_calls_per_session: usize,
}

impl Default for ResearchConfig {
    fn default() -> Self {
        Self {
            backends: vec!["claude".into(), "codex".into()],
            claude_command: "claude".into(),
            claude_model: None,
            codex_command: "codex".into(),
            codex_model: None,
            timeout_secs: 600,
            max_calls_per_session: 10,
        }
    }
}

/// Context compaction: replace older conversation with a model-written
/// summary, keeping the system prompt and a verbatim tail of recent messages.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ContextConfig {
    /// Compact automatically at the threshold during tool waits or before a request.
    pub auto_compact: bool,
    /// Threshold as a fraction of the model's context window.
    pub compact_threshold: f64,
    pub soft_compact_threshold: f64,
    pub soft_compact_at_tokens: u64,
    /// Absolute threshold in tokens; overrides `compact_threshold` when > 0.
    /// Useful when the window is much larger than what is fast to prefill.
    pub compact_at_tokens: u64,
    /// Approximate tokens of the most recent messages kept verbatim.
    pub keep_recent_tokens: u64,
    /// Compact after this many seconds without activity (0 = never)...
    pub idle_compact_secs: u64,
    /// ...but only if the context holds at least this many tokens.
    pub idle_compact_min_tokens: u64,
    /// After an idle compaction, send the new context once (1 output token)
    /// so the server's prompt cache holds it before the next real turn.
    pub warm_after_idle_compact: bool,
    /// At startup and after /clear, prefill the system messages + tool list
    /// in the background so the first reply only reads the new message.
    pub warm_on_start: bool,
    /// Largest tool output (estimated tokens) put into the conversation; a
    /// longer one keeps its head and tail and is saved to a file the model
    /// can page through. Also capped to a quarter of the compaction
    /// threshold. 0 = no cap.
    pub max_tool_output_tokens: u64,
    /// `[context.tool_output]`: the same limit for single tools, by name
    /// (`read_file`, or an MCP tool's own name such as `watch_list`).
    pub tool_output: HashMap<String, u64>,
    /// Automatic (threshold/idle) compaction only runs if the part to be
    /// summarised is at least this large; smaller gains are not worth a
    /// summary request. /compact ignores it. Idle work also activates staged
    /// summaries only once they free this much: activation makes the server
    /// read the rest of the conversation again.
    pub compact_min_tokens: u64,
    /// Output cap for the summary request (includes reasoning tokens).
    pub summary_max_tokens: u32,
    /// false sends chat_template_kwargs.enable_thinking=false for summaries
    /// (full and idle segments). Leave it on with prompt-caching servers: on
    /// Qwen-style templates the flag changes the rendered prompt, so the whole
    /// context is prefilled again (measured on strata: 0 tokens reused vs
    /// 3113/3127 with it on). Idle segments then think at most
    /// 512 tokens (`reasoning_budget_tokens`).
    pub summary_thinking: bool,
    /// Thinking sent back to the model:
    /// - "all": every reply's;
    /// - "turn": only since the latest user message, as Qwen templates do
    ///   with preserve_thinking=false. Each new message then makes the
    ///   server read the previous turn again: cheap for short turns, a read
    ///   of the whole context after a long one (trading: 25-70 s);
    /// - "compact": the old thinking goes when that costs (almost) nothing:
    ///   with every compaction, which changes the prompt anyway, and when
    ///   what the server would read again is at most `thinking_reread_tokens`.
    pub keep_thinking: String,
    /// Only the thinking of this many most recent replies is sent, also
    /// inside a turn that is still running (long tool loops). 0: no limit.
    /// Takes the place of `keep_thinking`: they stay across new messages too.
    /// 0: off, `keep_thinking` decides. Each step makes the server read again
    /// from the reply that lost its thinking.
    pub keep_thoughts: usize,
    /// With "compact": the most the server may read again to drop old thinking
    /// (about 1,100 tokens a second).
    pub thinking_reread_tokens: u64,
    /// With "turn" or "compact": when a reply ends and nothing else is
    /// going on, drop the finished turn's thinking at once and have the
    /// server read the conversation as the next message will send it, in
    /// the idle time, instead of while that message waits. The model sees
    /// exactly what it would have seen; only the waiting moves. A new
    /// message or event stops the reading, and the server keeps what it
    /// read.
    #[serde(default = "default_true")]
    pub warm_after_turn: bool,
}

/// `[history]`: how much of a chat stays on screen and in its save, and
/// the compressed transcript log that keeps the rest. Built for chats that
/// run for months.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct HistoryConfig {
    /// Chat entries kept on screen and in the saved chat; older ones move
    /// to the transcript log. 0 = keep all (not for long runs).
    pub scrollback: usize,
    /// Write entries that leave the screen, and compression history the
    /// ledger lets go, to `<state dir>/chatus/logs/<folder>/*.jsonl.zst`.
    pub log: bool,
    /// Start a new log file once the current one is this large (MiB,
    /// compressed).
    pub log_rotate_mb: u64,
    /// Delete log files older than this many days (0 = by size only).
    pub log_keep_days: u64,
    /// Keep at most this much log per folder (MiB, compressed; 0 = by age
    /// only). The oldest files go first.
    pub log_max_mb: u64,
    /// Delete saved tool outputs, fetched pages and research files older
    /// than this many days (0 = keep).
    pub cache_keep_days: u64,
    /// Saved chats kept per folder for --continue (the open one included).
    pub chats_keep: usize,
    /// Delete closed chats unchanged for this many days (0 = by count and
    /// size only).
    pub chats_keep_days: u64,
    /// Keep at most this much saved chat per folder (MiB on disk; 0 = no
    /// limit). The oldest closed chats go first; the open one always stays.
    pub chats_max_mb: u64,
}

/// `[seamless]`: a server that compacts the conversation itself (strata).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct SeamlessConfig {
    /// Save each of the server's compactions (its memory of the chat) as a
    /// checkpoint file; `/checkpoint` lists them and starts a chat from one.
    pub checkpoints: bool,
    /// Checkpoints kept per project folder; the oldest go first.
    pub keep_checkpoints: usize,
    /// The server's records file (strata `records.json`), read when the
    /// server does not hand out its compactions (`GET /v1/seamless/base/KEY`).
    /// Only for a server on this machine; empty = not read.
    pub records_file: String,
}

impl Default for SeamlessConfig {
    fn default() -> Self {
        Self {
            checkpoints: true,
            keep_checkpoints: 200,
            records_file: String::new(),
        }
    }
}

/// `[thinking]`: cutting thinking that goes in circles (see `loop_guard`).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ThinkingConfig {
    /// Cut a reply whose thinking repeats the same lines over and over, and
    /// ask the model to act.
    pub loop_guard: bool,
    /// Cut thinking longer than this many characters in one reply the same
    /// way (about 4 per token; 0 = no limit). The server's own limit
    /// (`/think budget`) ends thinking more gently where it is supported.
    pub max_chars: usize,
    /// Cuts in one turn before it is stopped instead.
    pub max_cuts: u32,
    /// The levels the model thinks at, e.g. ["low", "medium", "high"], for a
    /// server that does not report them in /v1/models (`reasoning_efforts`,
    /// `thinking_off`). Empty: as the server says, else every level. A level
    /// the model lacks is sent as the nearest one it has; side jobs that want
    /// no thinking get the lowest when "off" is not listed.
    pub levels: Vec<String>,
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self {
            loop_guard: true,
            max_chars: 50_000,
            max_cuts: 2,
            levels: Vec::new(),
        }
    }
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            scrollback: 1000,
            log: true,
            log_rotate_mb: 16,
            log_keep_days: 180,
            log_max_mb: 2048,
            cache_keep_days: 30,
            chats_keep: 20,
            chats_keep_days: 90,
            chats_max_mb: 4096,
        }
    }
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            auto_compact: true,
            compact_threshold: 0.8,
            soft_compact_threshold: 0.35,
            soft_compact_at_tokens: 0,
            compact_at_tokens: 0,
            keep_recent_tokens: 8192,
            idle_compact_secs: 0,
            idle_compact_min_tokens: 32000,
            warm_after_idle_compact: true,
            warm_on_start: true,
            compact_min_tokens: 4000,
            max_tool_output_tokens: 4000,
            tool_output: HashMap::new(),
            summary_max_tokens: 8192,
            summary_thinking: true,
            keep_thinking: "all".into(),
            keep_thoughts: 2,
            thinking_reread_tokens: 6000,
            warm_after_turn: true,
        }
    }
}

impl ContextConfig {
    pub fn soft_tokens(&self, limit: Option<u64>) -> Option<u64> {
        if self.soft_compact_at_tokens > 0 {
            Some(self.soft_compact_at_tokens.min(limit.unwrap_or(u64::MAX)))
        } else {
            limit.map(|n| (n as f64 * self.soft_compact_threshold.clamp(0.0, 1.0)) as u64)
        }
    }
    /// Token count that triggers auto-compaction, if one can be determined.
    pub fn threshold_tokens(&self, context_limit: Option<u64>) -> Option<u64> {
        if self.compact_at_tokens > 0 {
            return Some(match context_limit {
                Some(l) => self.compact_at_tokens.min(l),
                None => self.compact_at_tokens,
            });
        }
        let f = self.compact_threshold.clamp(0.05, 1.0);
        context_limit.map(|l| (l as f64 * f) as u64)
    }
}

/// `[schedule]`: continuous operation (the loop in SCHEDULE.md).
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct ScheduleConfig {
    /// After turns without a tool call, wait longer before the next cycle
    /// (doubling, up to this): "off" (the default) or a span such as "2m"
    /// or "30m".
    pub idle_backoff: String,
}

impl ScheduleConfig {
    /// The backoff's cap, None when off; an error for a value that is
    /// neither.
    pub fn idle_backoff(&self) -> Result<Option<std::time::Duration>, String> {
        match self.idle_backoff.trim().to_ascii_lowercase().as_str() {
            "" | "off" | "no" | "false" | "0" | "0s" | "0m" => Ok(None),
            s => crate::schedule::parse_span(s).map(Some),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct BackgroundConfig {
    /// No longer used: running tasks are shown in the header instead of a
    /// model turn every `poll_interval` seconds. Kept so old configs load.
    #[allow(dead_code)]
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,
}

fn default_poll_interval() -> u64 {
    30
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            poll_interval: default_poll_interval(),
        }
    }
}

impl AppConfig {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        if path.exists() {
            use anyhow::Context;
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            toml::from_str(&contents).with_context(|| format!("{} has a mistake", path.display()))
        } else {
            Ok(Self::default())
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut servers = HashMap::new();
        servers.insert(
            "local".into(),
            ServerConfig {
                name: "Local Ollama".into(),
                url: "http://localhost:11434/v1".into(),
                api_key: None,
            },
        );
        Self {
            servers,
            defaults: DefaultsConfig::default(),
            theme: ThemeConfig::default(),
            memory: MemoryConfig::default(),
            background: BackgroundConfig::default(),
            context: ContextConfig::default(),
            web: WebConfig::default(),
            skills: SkillsConfig::default(),
            research: ResearchConfig::default(),
            tools: ToolsConfig::default(),
            history: HistoryConfig::default(),
            thinking: ThinkingConfig::default(),
            schedule: ScheduleConfig::default(),
            seamless: SeamlessConfig::default(),
            events: Vec::new(),
            live: LiveConfig::default(),
        }
    }
}

/// Live voice (branch `ikuri`): the speech service hears the room all the time.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct LiveConfig {
    /// Open the microphone at the start.
    pub on: bool,
    /// The speech service: voice and ears.
    pub url: String,
    /// Greet the room at the start of a new chat.
    pub greet: bool,
    /// Replaces the text that tells the model how speech arrives (`voice::NOTE`).
    pub note: String,
    /// Most thinking tokens for a reaction while people are still talking (0: as the thinking level says).
    pub quick_thinking: u32,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            on: true,
            url: "http://127.0.0.1:8097".into(),
            greet: true,
            note: String::new(),
            quick_thinking: 200,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_backoff_is_off_unless_given_a_span() {
        let cap = |v: &str| {
            ScheduleConfig {
                idle_backoff: v.into(),
            }
            .idle_backoff()
        };
        assert_eq!(cap(""), Ok(None));
        assert_eq!(cap("off"), Ok(None));
        assert_eq!(cap("2m"), Ok(Some(std::time::Duration::from_secs(120))));
        assert_eq!(
            cap("30 minutes"),
            Ok(Some(std::time::Duration::from_secs(1800)))
        );
        assert!(cap("soon").is_err());
        let c: AppConfig = toml::from_str("[schedule]\nidle_backoff = \"5m\"\n").unwrap();
        assert_eq!(
            c.schedule.idle_backoff(),
            Ok(Some(std::time::Duration::from_secs(300)))
        );
        let c: AppConfig = toml::from_str("").unwrap();
        assert_eq!(c.schedule.idle_backoff(), Ok(None));
    }

    #[test]
    fn parse_full_config() {
        let toml_str = r##"
[servers.local]
name = "Local Ollama"
url = "http://localhost:11434/v1"

[servers.remote]
name = "GPU Box"
url = "http://gpu-box:8080/v1"
api_key = "sk-secret"

[defaults]
server = "local"
model = "llama3:8b"

[theme]
preset = "dark"

[theme.colors]
accent = "#818cf8"
"##;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.servers.len(), 2);
        assert_eq!(
            config.servers["remote"].api_key.as_deref(),
            Some("sk-secret")
        );
        assert_eq!(config.defaults.server, "local");
        assert_eq!(config.theme.preset, "dark");
        assert_eq!(config.theme.colors["accent"], "#818cf8");
    }

    #[test]
    fn default_config_has_local_server() {
        let config = AppConfig::default();
        assert!(config.servers.contains_key("local"));
        assert_eq!(config.defaults.server, "local");
        assert_eq!(config.defaults.model, "llama3:8b");
    }

    #[test]
    fn empty_toml_uses_defaults() {
        let config: AppConfig = toml::from_str("").unwrap();
        assert!(config.servers.is_empty());
        assert_eq!(config.defaults.server, "local");
        assert!(!config.defaults.yolo);
    }

    #[test]
    fn yolo_can_be_the_default() {
        let config: AppConfig = toml::from_str("[defaults]\nyolo = true\n").unwrap();
        assert!(config.defaults.yolo);
    }

    #[test]
    fn load_nonexistent_path_returns_default() {
        let path = std::path::Path::new("/tmp/chatus-test-config-nonexistent.toml");
        let config = AppConfig::load(path).unwrap();
        assert!(config.servers.contains_key("local"));
        assert_eq!(config.defaults.model, "llama3:8b");
    }

    #[test]
    fn load_valid_file() {
        let dir = std::env::temp_dir().join("chatus-test-settings-load");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
[servers.myserver]
name = "My Server"
url = "http://example.com:8080/v1"

[defaults]
server = "myserver"
model = "codellama:7b"

[theme]
preset = "light"
"#,
        )
        .unwrap();

        let config = AppConfig::load(&path).unwrap();
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers["myserver"].name, "My Server");
        assert_eq!(config.defaults.server, "myserver");
        assert_eq!(config.defaults.model, "codellama:7b");
        assert_eq!(config.theme.preset, "light");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn default_config_theme_is_auto() {
        let config = AppConfig::default();
        assert_eq!(config.theme.preset, "auto");
        assert!(config.theme.colors.is_empty());
    }

    #[test]
    fn server_config_api_key_is_optional() {
        let config = AppConfig::default();
        let local = &config.servers["local"];
        assert!(local.api_key.is_none());
        assert_eq!(local.url, "http://localhost:11434/v1");
    }

    #[test]
    fn default_memory_config_is_disabled() {
        let config = AppConfig::default();
        assert!(!config.memory.enabled);
        assert_eq!(config.memory.top_n, 3);
        assert_eq!(config.memory.decay_half_life_days, 90);
        assert!(config.memory.extraction_on_clear);
        assert!(config.memory.embedding_model.is_empty());
    }

    #[test]
    fn parse_memory_section() {
        let toml_str = r#"
[memory]
enabled = true
embedding_model = "nomic-embed-text"
embedding_server = "local"
top_n = 5
decay_half_life_days = 30
extraction_on_clear = false
"#;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        assert!(config.memory.enabled);
        assert_eq!(config.memory.embedding_model, "nomic-embed-text");
        assert_eq!(config.memory.top_n, 5);
        assert!(!config.memory.extraction_on_clear);
    }

    #[test]
    fn default_background_config() {
        let config = AppConfig::default();
        assert_eq!(config.background.poll_interval, 30);
    }

    #[test]
    fn parse_background_section() {
        let toml_str = r#"
[background]
poll_interval = 60
"#;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.background.poll_interval, 60);
    }
}
