use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::oneshot;

use crate::tools::Tool;
pub use crate::tools::handover::TaskMeta;

const BLOCKED_BG_TOOLS: &[&str] = &["bg_run", "bg_status", "bg_cancel"];

// ---------------------------------------------------------------------------
// BgRunTool
// ---------------------------------------------------------------------------

pub struct BgRunTool;

#[derive(Debug, Deserialize)]
pub struct BgRunArgs {
    pub label: String,
    pub tool: String,
    pub arguments: serde_json::Value,
    /// The model's note to itself, given back with the result.
    #[serde(default)]
    pub handover: Option<String>,
}

impl BgRunTool {
    pub fn parse_args(arguments: &str) -> std::result::Result<BgRunArgs, String> {
        let args: BgRunArgs =
            serde_json::from_str(arguments).map_err(|e| format!("Invalid JSON: {e}"))?;
        if BLOCKED_BG_TOOLS.contains(&args.tool.as_str()) {
            return Err(format!(
                "Cannot run '{}' in the background — background tools cannot be nested",
                args.tool
            ));
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for BgRunTool {
    fn name(&self) -> &str {
        "bg_run"
    }

    fn description(&self) -> &str {
        "Run a tool in the background. Returns immediately, allowing other work \
         to continue; when it finishes, its result comes back on its own (into your next \
         request, or a turn of its own when you are idle), so there is no need to poll or \
         wait for it. Use it with shell for long jobs (codex exec, backtests): up to 12h, \
         default 6h (timeout_secs), never nohup or &. Leave yourself a `handover` note: it \
         comes back with the result, which may be after the chat was compacted. bg_status \
         shows progress, bg_cancel aborts."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": "A unique label to identify this background task"
                },
                "tool": {
                    "type": "string",
                    "description": "The name of the tool to run in the background"
                },
                "arguments": {
                    "type": "object",
                    "description": "The arguments to pass to the tool, exactly as if calling it directly"
                },
                "handover": {
                    "type": "string",
                    "description": "A note to yourself, given back with the result: why you started it, what to do with the result, what to check"
                }
            },
            "required": ["label", "tool", "arguments"]
        })
    }

    async fn execute(&self, _arguments: &str) -> Result<String> {
        Ok("bg_run execution is handled by the app".into())
    }
}

// ---------------------------------------------------------------------------
// BgStatusTool
// ---------------------------------------------------------------------------

pub struct BgStatusTool;

#[derive(Deserialize)]
pub struct BgStatusArgs {
    pub label: Option<String>,
}

#[async_trait]
impl Tool for BgStatusTool {
    fn name(&self) -> &str {
        "bg_status"
    }

    fn description(&self) -> &str {
        "Check the status of background tasks. Provide a label to see detailed \
         status and partial output for one task, or omit to see a summary of all tasks."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": "The label of the task to check. Omit to list all tasks."
                }
            }
        })
    }

    async fn execute(&self, _arguments: &str) -> Result<String> {
        Ok("bg_status execution is handled by the app".into())
    }
}

// ---------------------------------------------------------------------------
// BgCancelTool
// ---------------------------------------------------------------------------

pub struct BgCancelTool;

#[derive(Deserialize)]
pub struct BgCancelArgs {
    pub label: String,
}

#[async_trait]
impl Tool for BgCancelTool {
    fn name(&self) -> &str {
        "bg_cancel"
    }

    fn description(&self) -> &str {
        "Cancel a running background task by its label."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": "The label of the task to cancel"
                }
            },
            "required": ["label"]
        })
    }

    async fn execute(&self, _arguments: &str) -> Result<String> {
        Ok("bg_cancel execution is handled by the app".into())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl std::fmt::Display for BackgroundTaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackgroundTaskStatus::Running => write!(f, "Running"),
            BackgroundTaskStatus::Completed => write!(f, "Completed"),
            BackgroundTaskStatus::Failed => write!(f, "Failed"),
            BackgroundTaskStatus::Cancelled => write!(f, "Cancelled"),
        }
    }
}

pub struct BackgroundTask {
    pub label: String,
    pub tool_name: String,
    /// Raw arguments the task was launched with, for its handover record.
    pub arguments: String,
    pub status: BackgroundTaskStatus,
    pub output_chunks: Vec<String>,
    pub result: Option<String>,
    pub success: Option<bool>,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
    pub abort_tx: Option<oneshot::Sender<()>>,
    pub acknowledged: bool,
    pub meta: TaskMeta,
}

#[derive(Debug, Clone)]
pub struct CompletedTaskResult {
    pub label: String,
    pub tool_name: String,
    pub result: String,
    pub success: bool,
    pub elapsed: Duration,
    pub meta: TaskMeta,
}

/// Finished tasks kept for bg_status.
const KEEP_FINISHED: usize = 32;

pub struct BackgroundTaskManager {
    tasks: HashMap<String, BackgroundTask>,
    completed_queue: VecDeque<CompletedTaskResult>,
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

impl BackgroundTaskManager {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            completed_queue: VecDeque::new(),
        }
    }

    pub fn active_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|t| t.status == BackgroundTaskStatus::Running)
            .count()
    }

    /// A task with this label exists, in any state.
    pub fn has(&self, label: &str) -> bool {
        self.tasks.contains_key(label)
    }

    #[cfg(test)]
    pub fn has_running_tasks(&self) -> bool {
        self.tasks
            .values()
            .any(|t| t.status == BackgroundTaskStatus::Running)
    }

    /// Insert a task, rejecting if a task with the same label is already
    /// Running. Completed/failed/cancelled tasks with the same label get
    /// overwritten.
    pub fn insert(&mut self, task: BackgroundTask) -> Result<(), String> {
        if let Some(existing) = self.tasks.get(&task.label)
            && existing.status == BackgroundTaskStatus::Running
        {
            return Err(format!(
                "task with label '{}' is already running",
                task.label
            ));
        }
        self.tasks.insert(task.label.clone(), task);
        Ok(())
    }

    #[cfg(test)]
    pub fn get_mut(&mut self, label: &str) -> Option<&mut BackgroundTask> {
        self.tasks.get_mut(label)
    }

    pub fn append_output(&mut self, label: &str, chunk: String) {
        if let Some(task) = self.tasks.get_mut(label) {
            task.output_chunks.push(chunk);
            // Only the last 100 are ever shown.
            if task.output_chunks.len() > 2000 {
                task.output_chunks.drain(..1000);
            }
        }
    }

    /// Mark a task as completed or failed, set its result and timing, clear
    /// the abort channel, and push a `CompletedTaskResult` into the queue.
    pub fn complete(&mut self, label: &str, result: String, success: bool) {
        if let Some(task) = self.tasks.get_mut(label)
            && task.status == BackgroundTaskStatus::Running
        {
            task.status = if success {
                BackgroundTaskStatus::Completed
            } else {
                BackgroundTaskStatus::Failed
            };
            task.result = Some(result.clone());
            task.success = Some(success);
            task.finished_at = Some(Instant::now());
            task.abort_tx = None;

            let elapsed = task.finished_at.unwrap().duration_since(task.started_at);
            // Only the last 100 are ever shown again.
            let keep_from = task.output_chunks.len().saturating_sub(100);
            task.output_chunks.drain(..keep_from);
            task.output_chunks.shrink_to_fit();

            self.completed_queue.push_back(CompletedTaskResult {
                label: task.label.clone(),
                tool_name: task.tool_name.clone(),
                result,
                success,
                elapsed,
                meta: task.meta.clone(),
            });
            self.forget_old();
        }
    }

    /// A chat that runs for months starts many tasks: keep the newest
    /// finished ones for bg_status. Their results have gone to the model
    /// (the completed queue holds its own copy).
    fn forget_old(&mut self) {
        let mut done: Vec<(Instant, String)> = self
            .tasks
            .values()
            .filter(|t| t.status != BackgroundTaskStatus::Running)
            .map(|t| (t.finished_at.unwrap_or(t.started_at), t.label.clone()))
            .collect();
        if done.len() <= KEEP_FINISHED {
            return;
        }
        done.sort();
        for (_, label) in &done[..done.len() - KEEP_FINISHED] {
            self.tasks.remove(label);
        }
    }

    /// Send the abort signal and mark the task as cancelled. Returns an
    /// error if the task does not exist or is not currently running.
    pub fn cancel(&mut self, label: &str) -> Result<(), String> {
        let task = self
            .tasks
            .get_mut(label)
            .ok_or_else(|| format!("task '{}' not found", label))?;

        if task.status != BackgroundTaskStatus::Running {
            return Err(format!("task '{}' is not running", label));
        }

        if let Some(tx) = task.abort_tx.take() {
            let _ = tx.send(());
        }

        task.status = BackgroundTaskStatus::Cancelled;
        task.finished_at = Some(Instant::now());
        Ok(())
    }

    /// Return a formatted status string for a single task. If the task is
    /// no longer running, mark it as acknowledged.
    pub fn status_one(&mut self, label: &str) -> Result<String, String> {
        let task = self
            .tasks
            .get_mut(label)
            .ok_or_else(|| format!("task '{}' not found", label))?;

        let elapsed = task
            .finished_at
            .unwrap_or_else(Instant::now)
            .duration_since(task.started_at);

        let mut out = String::new();
        let _ = writeln!(out, "Label: {}", task.label);
        let _ = writeln!(out, "Tool: {}", task.tool_name);
        let _ = writeln!(out, "Status: {}", task.status);
        let _ = writeln!(out, "Elapsed: {}", format_duration(elapsed));

        let chunks = &task.output_chunks;
        let start = chunks.len().saturating_sub(100);
        if !chunks[start..].is_empty() {
            let _ = writeln!(out, "Output (last {} chunks):", chunks[start..].len());
            for chunk in &chunks[start..] {
                let _ = writeln!(out, "  {}", chunk);
            }
        }

        if task.status != BackgroundTaskStatus::Running {
            task.acknowledged = true;
        }

        Ok(out)
    }

    /// One-line-per-task summary of ALL tasks.
    pub fn summary(&self) -> String {
        if self.tasks.is_empty() {
            return String::new();
        }

        let mut out = String::new();
        for task in self.tasks.values() {
            let elapsed = task
                .finished_at
                .unwrap_or_else(Instant::now)
                .duration_since(task.started_at);
            let _ = writeln!(
                out,
                "[{}] {} — {} ({})",
                task.label,
                task.tool_name,
                task.status,
                format_duration(elapsed)
            );
        }
        out
    }

    pub(crate) fn tasks_mut(&mut self) -> &mut HashMap<String, BackgroundTask> {
        &mut self.tasks
    }

    /// The task, if there is one by that label.
    pub fn get(&self, label: &str) -> Option<&BackgroundTask> {
        self.tasks.get(label)
    }

    /// Running tasks for the header: "claude-1 4m, codex-1 52s" (sorted).
    pub fn running_brief(&self) -> String {
        let mut v: Vec<&BackgroundTask> = self
            .tasks
            .values()
            .filter(|t| t.status == BackgroundTaskStatus::Running)
            .collect();
        v.sort_by_key(|t| t.started_at);
        v.iter()
            .map(|t| {
                let s = t.started_at.elapsed().as_secs();
                let age = if s < 60 {
                    format!("{s}s")
                } else if s < 3600 {
                    format!("{}m", s / 60)
                } else {
                    format!("{}h{:02}m", s / 3600, s % 3600 / 60)
                };
                format!("{} {age}", t.label)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The newest running task's latest report, on one short line (an
    /// agent's step: "Bash: python3 scripts/s077.py").
    pub fn latest_step(&self, width: usize) -> Option<String> {
        let t = self
            .tasks
            .values()
            .filter(|t| t.status == BackgroundTaskStatus::Running)
            .max_by_key(|t| t.started_at)?;
        let line = t
            .output_chunks
            .last()?
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())?
            .trim();
        let mut s: String = line.chars().take(width).collect();
        if line.chars().count() > width {
            s.push('…');
        }
        Some(s)
    }

    pub fn running_labels(&self) -> Vec<String> {
        let running = |t: &&BackgroundTask| t.status == BackgroundTaskStatus::Running;
        let mut v: Vec<String> = self
            .tasks
            .values()
            .filter(running)
            .map(|t| t.label.clone())
            .collect();
        v.sort();
        v
    }

    /// Drain the completed-task queue into a `Vec`.
    pub fn drain_completed(&mut self) -> Vec<CompletedTaskResult> {
        self.completed_queue.drain(..).collect()
    }

    /// Remove tasks that are not running AND have been acknowledged.
    pub fn clear_acknowledged(&mut self) {
        self.tasks
            .retain(|_, t| t.status == BackgroundTaskStatus::Running || !t.acknowledged);
    }

    /// Abort all running tasks and clear everything.
    pub fn clear_all(&mut self) {
        for task in self.tasks.values_mut() {
            if let Some(tx) = task.abort_tx.take() {
                let _ = tx.send(());
            }
        }
        self.tasks.clear();
        self.completed_queue.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to build a minimal running task with the given label.
    fn make_task(label: &str) -> BackgroundTask {
        BackgroundTask {
            label: label.to_string(),
            tool_name: "shell".to_string(),
            arguments: "{}".to_string(),
            status: BackgroundTaskStatus::Running,
            output_chunks: Vec::new(),
            result: None,
            success: None,
            started_at: Instant::now(),
            finished_at: None,
            abort_tx: None,
            acknowledged: false,
            meta: TaskMeta::default(),
        }
    }

    /// Helper to build a running task that includes an abort channel.
    fn make_task_with_abort(label: &str) -> (BackgroundTask, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let task = BackgroundTask {
            label: label.to_string(),
            tool_name: "shell".to_string(),
            arguments: "{}".to_string(),
            status: BackgroundTaskStatus::Running,
            output_chunks: Vec::new(),
            result: None,
            success: None,
            started_at: Instant::now(),
            finished_at: None,
            abort_tx: Some(tx),
            acknowledged: false,
            meta: TaskMeta::default(),
        };
        (task, rx)
    }

    #[test]
    fn new_manager_is_empty() {
        let mut mgr = BackgroundTaskManager::new();
        assert_eq!(mgr.active_count(), 0);
        assert!(mgr.summary().is_empty());
        assert!(mgr.drain_completed().is_empty());
    }

    #[test]
    fn insert_and_active_count() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        assert_eq!(mgr.active_count(), 1);
    }

    #[test]
    fn insert_duplicate_running_label_rejected() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        let result = mgr.insert(make_task("build"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("already running"));
    }

    #[test]
    fn complete_moves_to_queue() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        mgr.complete("build", "done".to_string(), true);

        assert_eq!(mgr.active_count(), 0);

        let drained = mgr.drain_completed();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].label, "build");
        assert_eq!(drained[0].result, "done");
        assert!(drained[0].success);
    }

    #[test]
    fn cancel_running_task() {
        let mut mgr = BackgroundTaskManager::new();
        let (task, _rx) = make_task_with_abort("build");
        mgr.insert(task).unwrap();

        mgr.cancel("build").unwrap();

        let t = mgr.get_mut("build").unwrap();
        assert_eq!(t.status, BackgroundTaskStatus::Cancelled);
        assert!(t.finished_at.is_some());
    }

    #[test]
    fn cancel_nonexistent_task_errors() {
        let mut mgr = BackgroundTaskManager::new();
        let result = mgr.cancel("nope");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    #[test]
    fn append_output_and_status() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();

        mgr.append_output("build", "line 1".to_string());
        mgr.append_output("build", "line 2".to_string());

        let status = mgr.status_one("build").unwrap();
        assert!(status.contains("line 1"));
        assert!(status.contains("line 2"));
    }

    #[test]
    fn status_one_acknowledges_finished_task() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        mgr.complete("build", "ok".to_string(), true);

        // Not yet acknowledged before status_one is called.
        assert!(!mgr.tasks.get("build").unwrap().acknowledged);

        let _status = mgr.status_one("build").unwrap();
        assert!(mgr.tasks.get("build").unwrap().acknowledged);
    }

    #[test]
    fn finished_tasks_are_kept_to_the_newest_and_their_last_output() {
        let mut mgr = BackgroundTaskManager::new();
        for i in 0..40 {
            let label = format!("t{i}");
            mgr.insert(make_task(&label)).unwrap();
            for c in 0..150 {
                mgr.append_output(&label, format!("c{c}"));
            }
            mgr.complete(&label, "done".into(), true);
        }
        assert_eq!(mgr.tasks.len(), KEEP_FINISHED);
        assert!(!mgr.tasks.contains_key("t0") && mgr.tasks.contains_key("t39"));
        assert_eq!(mgr.tasks["t39"].output_chunks.len(), 100);
        assert_eq!(mgr.tasks["t39"].output_chunks[0], "c50");
        assert_eq!(
            mgr.drain_completed().len(),
            40,
            "every result still goes to the model"
        );
    }

    #[test]
    fn clear_acknowledged_retains_running() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("running-task")).unwrap();
        mgr.insert(make_task("done-task")).unwrap();

        // Complete and acknowledge the second task.
        mgr.complete("done-task", "finished".to_string(), true);
        let _status = mgr.status_one("done-task").unwrap();

        mgr.clear_acknowledged();

        assert!(mgr.get_mut("running-task").is_some());
        assert!(mgr.get_mut("done-task").is_none());
    }

    #[test]
    fn insert_reuses_label_of_finished_task() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        mgr.complete("build", "v1".to_string(), true);

        // Re-inserting with the same label should succeed because the
        // original is no longer running.
        let result = mgr.insert(make_task("build"));
        assert!(result.is_ok());
        assert_eq!(mgr.active_count(), 1);
    }

    // -----------------------------------------------------------------------
    // Tool struct tests
    // -----------------------------------------------------------------------

    #[test]
    fn bg_run_tool_metadata() {
        let tool = BgRunTool;
        assert_eq!(tool.name(), "bg_run");
        assert!(!tool.description().is_empty());
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["label"].is_object());
        assert!(schema["properties"]["tool"].is_object());
        assert!(schema["properties"]["arguments"].is_object());
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("label")));
        assert!(required.contains(&serde_json::json!("tool")));
        assert!(required.contains(&serde_json::json!("arguments")));
    }

    #[test]
    fn bg_status_tool_metadata() {
        let tool = BgStatusTool;
        assert_eq!(tool.name(), "bg_status");
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["label"].is_object());
        // label is optional — not in required
        assert!(
            schema.get("required").is_none()
                || schema["required"].as_array().is_none_or(|a| a.is_empty())
        );
    }

    #[test]
    fn bg_cancel_tool_metadata() {
        let tool = BgCancelTool;
        assert_eq!(tool.name(), "bg_cancel");
        let schema = tool.parameters_schema();
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("label")));
    }

    #[test]
    fn bg_run_parse_args_valid() {
        let args = BgRunTool::parse_args(
            r#"{"label":"build","tool":"shell","arguments":{"command":"cargo build"}}"#,
        )
        .unwrap();
        assert_eq!(args.label, "build");
        assert_eq!(args.tool, "shell");
    }

    #[test]
    fn bg_run_parse_args_rejects_recursive() {
        let result = BgRunTool::parse_args(r#"{"label":"x","tool":"bg_run","arguments":{}}"#);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Cannot run"));
    }

    #[test]
    fn bg_run_parse_args_rejects_bg_status() {
        let result = BgRunTool::parse_args(r#"{"label":"x","tool":"bg_status","arguments":{}}"#);
        assert!(result.is_err());
    }

    #[test]
    fn bg_run_parse_args_invalid_json() {
        assert!(BgRunTool::parse_args("not json").is_err());
    }

    #[test]
    fn full_lifecycle_insert_output_complete_drain() {
        let mut mgr = BackgroundTaskManager::new();
        let (tx, _rx) = oneshot::channel();
        let task = BackgroundTask {
            label: "e2e".into(),
            tool_name: "shell".into(),
            arguments: r#"{"command":"echo hello"}"#.into(),
            status: BackgroundTaskStatus::Running,
            output_chunks: vec![],
            result: None,
            success: None,
            started_at: Instant::now(),
            finished_at: None,
            abort_tx: Some(tx),
            acknowledged: false,
            meta: TaskMeta::default(),
        };

        // Insert
        mgr.insert(task).unwrap();
        assert_eq!(mgr.active_count(), 1);
        assert!(mgr.has_running_tasks());

        // Accumulate output
        mgr.append_output("e2e", "hello\n".into());

        // Check status while running
        let status = mgr.status_one("e2e").unwrap();
        assert!(status.contains("Running"));
        assert!(status.contains("hello"));

        // Complete
        mgr.complete("e2e", "(command completed)".into(), true);
        assert_eq!(mgr.active_count(), 0);
        assert!(!mgr.has_running_tasks());

        // Drain completed queue
        let completed = mgr.drain_completed();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].label, "e2e");
        assert!(completed[0].success);
        assert_eq!(completed[0].result, "(command completed)");

        // Second drain is empty
        assert!(mgr.drain_completed().is_empty());

        // Status shows completed, marks acknowledged
        let status = mgr.status_one("e2e").unwrap();
        assert!(status.contains("Completed"));

        // Clear acknowledged removes it
        mgr.clear_acknowledged();
        assert!(mgr.status_one("e2e").is_err());
    }

    #[test]
    fn multiple_tasks_concurrent() {
        let mut mgr = BackgroundTaskManager::new();
        for name in &["build", "test", "lint"] {
            let task = BackgroundTask {
                label: name.to_string(),
                tool_name: "shell".into(),
                arguments: String::new(),
                status: BackgroundTaskStatus::Running,
                output_chunks: vec![],
                result: None,
                success: None,
                started_at: Instant::now(),
                finished_at: None,
                abort_tx: None,
                acknowledged: false,
                meta: TaskMeta::default(),
            };
            mgr.insert(task).unwrap();
        }
        assert_eq!(mgr.active_count(), 3);

        // Complete two
        mgr.complete("build", "ok".into(), true);
        mgr.complete("lint", "warnings".into(), false);
        assert_eq!(mgr.active_count(), 1);

        // Drain order is FIFO by completion
        let completed = mgr.drain_completed();
        assert_eq!(completed.len(), 2);
        assert_eq!(completed[0].label, "build");
        assert_eq!(completed[1].label, "lint");
        assert!(!completed[1].success);

        // Summary shows remaining running task
        let brief = mgr.running_brief();
        assert!(
            brief.starts_with("test ") && !brief.contains("build"),
            "{brief}"
        );
    }

    #[test]
    fn clear_all_cancels_and_removes_everything() {
        let mut mgr = BackgroundTaskManager::new();
        let (tx, mut rx) = oneshot::channel();
        let task = BackgroundTask {
            label: "cancelme".into(),
            tool_name: "shell".into(),
            arguments: String::new(),
            status: BackgroundTaskStatus::Running,
            output_chunks: vec![],
            result: None,
            success: None,
            started_at: Instant::now(),
            finished_at: None,
            abort_tx: Some(tx),
            acknowledged: false,
            meta: TaskMeta::default(),
        };
        mgr.insert(task).unwrap();
        mgr.clear_all();
        assert_eq!(mgr.active_count(), 0);
        assert!(mgr.drain_completed().is_empty());
        // The abort signal was sent
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn late_result_of_a_cancelled_task_is_ignored() {
        let mut mgr = BackgroundTaskManager::new();
        mgr.insert(make_task("build")).unwrap();
        mgr.cancel("build").unwrap();
        mgr.complete("build", "(cancelled)".into(), false);
        assert!(mgr.drain_completed().is_empty());
        assert!(mgr.status_one("build").unwrap().contains("Cancelled"));
    }
}
