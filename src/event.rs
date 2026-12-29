use std::sync::Arc;

use crossterm::event::KeyEvent;
use tokio::sync::Mutex;

use crate::api::client::StreamEvent;
use crate::mcp::McpServer;

#[allow(dead_code, clippy::large_enum_variant)]
pub enum AppEvent {
    Key(KeyEvent),
    /// From the work of one turn (reply, tools, subagents): dropped if that
    /// turn was stopped or cleared meanwhile.
    Turn {
        turn: u64,
        event: Box<AppEvent>,
    },
    Stream(u64, StreamEvent),
    /// The reply could not be completed.
    StreamFailed(u64, String),
    SubagentFailed {
        index: usize,
        /// The request (`SubagentState::request`); a cut one's are dropped.
        request: u64,
        error: String,
    },
    ToolResult {
        tool_call_id: String,
        result: String,
        success: bool,
    },
    ToolOutputChunk {
        agent: Option<usize>,
        chunk: String,
    },
    McpConnected {
        server_name: String,
        entry: crate::config::mcp_config::McpServerEntry,
        server: Arc<Mutex<McpServer>>,
    },
    McpError {
        server_name: String,
        error: String,
    },
    SubagentStream {
        index: usize,
        request: u64,
        event: StreamEvent,
    },
    /// The /btw side request (`id` drops events of a replaced one).
    Btw {
        id: u64,
        event: StreamEvent,
    },
    BtwFailed {
        id: u64,
        error: String,
    },
    SubagentToolResult {
        index: usize,
        tool_call_id: String,
        result: String,
        success: bool,
    },
    ModelsLoaded(Vec<String>),
    /// Context window lookup finished for (server, model).
    ContextLimit {
        server: String,
        model: String,
        limit: Option<(u64, &'static str)>,
        /// Requests the server runs at once (/props total_slots).
        slots: Option<u32>,
        /// The model's levels and own name, from /models.
        info: crate::api::context::ModelInfo,
    },
    HealthCheck(bool),
    /// The server's `GET /v1/seamless` (background compaction); None when
    /// it did not answer.
    SeamlessStatus(Option<crate::seamless_view::Status>),
    /// Summary request for a compaction finished.
    CompactDone {
        id: u64,
    },
    /// An event of the cache warm-up's stream, as it comes (the header).
    WarmStream {
        id: u64,
        event: crate::api::client::StreamEvent,
    },
    /// Post-compaction cache warm-up finished.
    CacheWarmed {
        id: u64,
        kind: crate::app_context::WarmKind,
        secs: f64,
        prompt_tokens: Option<u32>,
        error: Option<String>,
    },
    /// Periodic tick for schedules and skill updates.
    IdleTick,
    /// Events gathered for a moment: send them now (`App::events_due`).
    EventsDue,
    /// Bracketed paste from the terminal.
    Paste(String),
    /// Mouse wheel over the terminal: lines, negative = up (older).
    Scroll(i32),
    Resize,
    Error(String),
    /// A note for the chat from background work (never stderr: that would
    /// write over the screen).
    Notice(String),
    /// A compaction fetched and saved as a checkpoint (or why not).
    Checkpoint {
        key: String,
        outcome: crate::app_checkpoint::Outcome,
    },
    MemoryStatus {
        disabled: bool,
        reason: String,
    },
    /// Background extraction after /clear finished.
    MemoryExtractionDone {
        message: String,
    },
    /// Extraction during a session finished. Ok(true): the model was asked
    /// (the prompt cache may need warming again); Ok(false): too little new.
    MemoryCheckpointDone {
        result: Result<bool, String>,
    },
    /// From an `[[events]]` source (see `crate::events`).
    Source {
        name: String,
        note: crate::events::Note,
    },
    BackgroundTaskDone {
        label: String,
        result: String,
        success: bool,
    },
    BackgroundTaskOutput {
        label: String,
        chunk: String,
    },
    /// Live voice (see `crate::voice`).
    Live(crate::voice::Ev),
}

impl AppEvent {
    /// Does it say that the turn's work moves (see the heartbeat's
    /// "stalled")? Stream, tool, subagent and compression events do. What
    /// comes by itself every few seconds does not: with the seamless status
    /// counted, a turn that hung for an hour was never "stalled". Nor does a
    /// background task.
    pub fn is_progress(&self) -> bool {
        !matches!(
            self,
            AppEvent::Turn { .. }
                | AppEvent::Key(_)
                | AppEvent::Paste(_)
                | AppEvent::Scroll(_)
                | AppEvent::Resize
                | AppEvent::IdleTick
                | AppEvent::HealthCheck(_)
                | AppEvent::SeamlessStatus(_)
                | AppEvent::ModelsLoaded(_)
                | AppEvent::ContextLimit { .. }
                | AppEvent::MemoryStatus { .. }
                | AppEvent::MemoryExtractionDone { .. }
                | AppEvent::MemoryCheckpointDone { .. }
                | AppEvent::Source { .. }
                | AppEvent::McpConnected { .. }
                | AppEvent::McpError { .. }
                | AppEvent::BackgroundTaskOutput { .. }
                | AppEvent::BackgroundTaskDone { .. }
                | AppEvent::Error(_)
                | AppEvent::Live(_)
                | AppEvent::Checkpoint { .. }
                | AppEvent::EventsDue
                | AppEvent::Notice(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_comes_by_itself_is_no_progress() {
        assert!(!AppEvent::SeamlessStatus(None).is_progress());
        assert!(!AppEvent::HealthCheck(true).is_progress());
        assert!(!AppEvent::IdleTick.is_progress());
        assert!(AppEvent::Stream(1, StreamEvent::Beat).is_progress());
        let result = AppEvent::ToolResult {
            tool_call_id: "a".into(),
            result: String::new(),
            success: true,
        };
        assert!(result.is_progress());
    }
}
