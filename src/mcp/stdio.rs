//! stdio transport: newline-delimited JSON-RPC over the child's stdin/stdout.
//! One reader task takes every line the server writes: replies go to the
//! request waiting for that id, so several requests may be in flight at once
//! (a long agents-mcp task does not hold up a status call); log notifications
//! and other lines go to the server log; server requests (ping) are answered.
//! A request given up before its reply (timeout, a cancelled background task)
//! tells the server with notifications/cancelled.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use crate::config::mcp_config::McpServerEntry;
use crate::mcp::types::*;
use crate::mcp::{McpCaller, McpTransport};

type Reply = oneshot::Sender<Result<Value>>;

/// What the transport, its reader task and outstanding requests share.
struct Shared {
    stdin: Mutex<ChildStdin>,
    pending: StdMutex<HashMap<u64, Reply>>,
    /// Requests that asked for progress: their id is the token.
    watchers: StdMutex<HashMap<u64, tokio::sync::mpsc::UnboundedSender<crate::mcp::Progress>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
    log: StdMutex<Option<std::fs::File>>,
}

impl Shared {
    fn log_line(&self, line: &str) {
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }

    async fn send(&self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .context("MCP server stdin closed")?;
        stdin.flush().await?;
        Ok(())
    }

    async fn request(self: &Arc<Self>, method: &str, params: Option<Value>) -> Result<Value> {
        self.request_watched(method, params, None).await
    }

    async fn request_watched(
        self: &Arc<Self>,
        method: &str,
        mut params: Option<Value>,
        watch: Option<tokio::sync::mpsc::UnboundedSender<crate::mcp::Progress>>,
    ) -> Result<Value> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("MCP server exited");
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if let Some(w) = watch {
            let p = params.get_or_insert_with(|| serde_json::json!({}));
            if let Some(o) = p.as_object_mut() {
                let meta = o.entry("_meta").or_insert_with(|| serde_json::json!({}));
                if let Some(m) = meta.as_object_mut() {
                    m.insert("progressToken".into(), id.into());
                }
            }
            self.watchers.lock().unwrap().insert(id, w);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut waiting = Waiting {
            shared: self.clone(),
            id,
            answered: false,
        };
        self.send(&serde_json::to_value(JsonRpcRequest::new(
            id, method, params,
        ))?)
        .await?;
        let reply = rx.await.map_err(|_| anyhow!("MCP server exited"));
        waiting.answered = true;
        self.watchers.lock().unwrap().remove(&id);
        reply?
    }

    /// A progress report: to the request that asked for it (the server
    /// logs its own).
    fn progress(&self, params: &Value) {
        let token = params.get("progressToken").and_then(|t| {
            t.as_u64()
                .or_else(|| t.as_str().and_then(|s| s.parse().ok()))
        });
        let Some(token) = token else { return };
        if let Some(w) = self.watchers.lock().unwrap().get(&token) {
            let _ = w.send(crate::mcp::Progress {
                progress: params
                    .get("progress")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                total: params.get("total").and_then(Value::as_f64),
                message: params
                    .get("message")
                    .and_then(Value::as_str)
                    .map(String::from),
            });
        }
    }

    /// The server is gone: fail every request still waiting.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(anyhow!("MCP server exited")));
        }
    }

    /// Read the server's stdout until it closes.
    async fn read_loop(self: Arc<Self>, mut reader: BufReader<ChildStdout>) {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(text) else {
                self.log_line(&format!("[stdout, not JSON] {text}"));
                continue;
            };
            match classify(&v) {
                Some(Incoming::Response {
                    id: Some(rid),
                    result,
                }) => {
                    let waiter = self.pending.lock().unwrap().remove(&rid);
                    if let Some(tx) = waiter {
                        let _ = tx.send(
                            result.map_err(|e| anyhow!("MCP error {}: {}", e.code, e.message)),
                        );
                    } // else: a reply to a request given up on
                }
                Some(Incoming::Response { id: None, .. }) => {}
                Some(Incoming::Request { id: rid, method: m }) => {
                    if self.send(&reply_to(&rid, &m)).await.is_err() {
                        break;
                    }
                }
                Some(Incoming::Notification { method: m, params }) => {
                    if m == "notifications/progress" {
                        self.progress(&params);
                    } else {
                        self.log_line(&describe_notification(&m, &params));
                    }
                }
                None => self.log_line(&format!("[unrecognised] {text}")),
            }
        }
        self.close();
    }
}

/// A request in flight. Dropped before its reply came (timed out, or the
/// background task that made it was cancelled): forget it and tell the
/// server, which may then stop the work.
struct Waiting {
    shared: Arc<Shared>,
    id: u64,
    answered: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        self.shared.pending.lock().unwrap().remove(&self.id);
        self.shared.watchers.lock().unwrap().remove(&self.id);
        if self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let shared = self.shared.clone();
        let msg = notification(
            "notifications/cancelled",
            Some(serde_json::json!({"requestId": self.id, "reason": "cancelled by the client"})),
        );
        rt.spawn(async move {
            let _ = shared.send(&msg).await;
        });
    }
}

struct StdioCaller(Arc<Shared>);

#[async_trait]
impl McpCaller for StdioCaller {
    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value> {
        self.0.request(method, params).await
    }

    async fn request_watched(
        &self,
        method: &str,
        params: Option<Value>,
        progress: tokio::sync::mpsc::UnboundedSender<crate::mcp::Progress>,
    ) -> Result<Value> {
        self.0.request_watched(method, params, Some(progress)).await
    }
}

pub struct StdioTransport {
    _child: Child,
    shared: Arc<Shared>,
    reader: JoinHandle<()>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl StdioTransport {
    /// Start the server process. stderr goes to `log` (appended). It and all
    /// it starts run within `[tools] shell_cpus` and `mcp_nice`: a script that
    /// Codex runs takes the engine's CPUs as well as one of our own.
    pub fn spawn(entry: &McpServerEntry, log: Option<&Path>) -> Result<Self> {
        Self::spawn_within(entry, log, crate::tools::shell::mcp_limits())
    }

    fn spawn_within(
        entry: &McpServerEntry,
        log: Option<&Path>,
        limits: Option<crate::tools::shell::Limits>,
    ) -> Result<Self> {
        let cmd = entry.command.as_deref().context("no command")?;
        let open_log = || -> Option<std::fs::File> {
            let p = log?;
            std::fs::create_dir_all(p.parent()?).ok()?;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        };
        let stderr = match open_log() {
            Some(f) => std::process::Stdio::from(f),
            None => std::process::Stdio::null(),
        };
        let mut command = Command::new(cmd);
        if let Some(l) = &limits {
            l.apply(&mut command); // before the entry's own environment
        }
        command
            .args(entry.args.clone().unwrap_or_default())
            .envs(&entry.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(stderr)
            .kill_on_drop(true);
        // Its own session, without our terminal: a server, or a program it
        // starts (claude, codex), cannot open /dev/tty and write over the
        // screen, and Ctrl+C there does not reach it.
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        if let Some(dir) = &entry.cwd {
            command.current_dir(dir);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to start MCP server: {cmd}"))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let shared = Arc::new(Shared {
            stdin: Mutex::new(stdin),
            pending: StdMutex::new(HashMap::new()),
            watchers: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            log: StdMutex::new(open_log()),
        });
        shared.log_line(&format!("--- started {cmd}"));
        let reader = tokio::spawn(shared.clone().read_loop(BufReader::new(stdout)));
        Ok(Self {
            _child: child,
            shared,
            reader,
        })
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.shared.request(method, params).await
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        self.shared.send(&notification(method, params)).await
    }

    fn concurrent(&self) -> Option<Arc<dyn McpCaller>> {
        Some(Arc::new(StdioCaller(self.shared.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake server in sh: logs before every reply, pings us once, and
    /// answers by echoing the request id.
    const FAKE: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *notifications/initialized*) continue ;;
  esac
  echo '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":{"message":"working"}}}'
  echo 'plain text noise'
  case "$line" in
    *'"method":"initialize"'*)
      echo '{"jsonrpc":"2.0","id":"srv1","method":"ping"}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\"}}" ;;
    *tools/list*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"hidden\"}]}}" ;;
    *tools/call*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"called\"}]}}" ;;
    *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"nope\"}}" ;;
  esac
done
"#;

    fn entry() -> McpServerEntry {
        McpServerEntry {
            command: Some("sh".into()),
            args: Some(vec!["-c".into(), FAKE.into()]),
            exclude_tools: vec!["hidden".into()],
            timeout: Some(5000),
            ..Default::default()
        }
    }

    /// As agents-mcp starts codex: a session of its own, and a script in it.
    #[tokio::test]
    async fn a_server_and_what_it_starts_keep_to_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let script = format!(
            "setsid sh -c 'sh -c \"grep Cpus_allowed_list /proc/self/status; nice; \
             echo \\$OMP_NUM_THREADS \\$MKL_NUM_THREADS\"' > {0}.tmp; mv {0}.tmp {0}; cat",
            out.display()
        );
        let entry = McpServerEntry {
            command: Some("sh".into()),
            args: Some(vec!["-c".into(), script]),
            env: [("MKL_NUM_THREADS".to_string(), "3".to_string())].into(),
            ..Default::default()
        };
        let limits = crate::tools::shell::Limits {
            cpus: vec![0],
            nice: 8,
        };
        let _server = StdioTransport::spawn_within(&entry, None, Some(limits)).unwrap();
        for _ in 0..200 {
            if out.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let text = std::fs::read_to_string(&out).unwrap();
        // the entry's own environment wins
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            ["Cpus_allowed_list:\t0", "8", "1 3"]
        );
    }

    #[tokio::test]
    async fn handshake_skips_noise_answers_ping_and_filters() {
        let mut s = crate::mcp::McpServer::connect("fake".into(), &entry())
            .await
            .unwrap();
        assert_eq!(
            s.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["echo"]
        );
        assert_eq!(
            s.call_tool("echo", serde_json::json!({})).await.unwrap(),
            "called"
        );
        let err = s.request("bogus", None).await.unwrap_err().to_string();
        assert!(err.contains("nope"), "{err}");
    }

    #[tokio::test]
    async fn env_and_cwd_are_passed() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"read -r line; id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'); echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"v\":\"$MY_VAR $(pwd)\"}}""#;
        let mut e = McpServerEntry {
            command: Some("sh".into()),
            args: Some(vec!["-c".into(), script.into()]),
            cwd: Some(dir.path().display().to_string()),
            ..Default::default()
        };
        e.env.insert("MY_VAR".into(), "hello".into());
        let mut t = StdioTransport::spawn(&e, None).unwrap();
        let v = t.request("x", None).await.unwrap();
        let got = v["v"].as_str().unwrap();
        assert!(got.starts_with("hello "), "{got}");
        assert!(got.ends_with(dir.path().file_name().unwrap().to_str().unwrap()));
    }

    /// A tool that reports progress every 0.6 s for 2.4 s (`slow`), and one
    /// that says nothing for 2 s (`quiet`).
    const PROGRESS: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *notifications/*) continue ;;
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\"}}" ;;
    *tools/list*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"slow\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"quiet\",\"inputSchema\":{\"type\":\"object\"}}]}}" ;;
    *'"name":"slow"'*)
      tok=$(printf '%s' "$line" | sed -n 's/.*"progressToken":\([0-9]*\).*/\1/p')
      for i in 1 2 3 4; do
        sleep 0.6
        echo "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":$tok,\"progress\":$i,\"message\":\"step $i\"}}"
      done
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}" ;;
    *'"name":"quiet"'*)
      sleep 2
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"late\"}]}}" ;;
  esac
done
"#;

    /// A call that reports progress outlives the server's timeout (1 s
    /// here), and its messages come out as they arrive; a quiet one does
    /// not.
    #[tokio::test]
    async fn progress_keeps_a_call_alive_and_is_passed_on() {
        let e = McpServerEntry {
            command: Some("sh".into()),
            args: Some(vec!["-c".into(), PROGRESS.into()]),
            timeout: Some(1000),
            ..Default::default()
        };
        let s = crate::mcp::McpServer::connect("p".into(), &e)
            .await
            .unwrap();
        let c = s.tool_caller().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = c
            .call_tool_watched("slow", serde_json::json!({}), Some(tx))
            .await
            .unwrap();
        assert_eq!(out, "done");
        let mut got = Vec::new();
        while let Ok(m) = rx.try_recv() {
            got.push(m);
        }
        assert_eq!(got, ["step 1", "step 2", "step 3", "step 4"]);
        let err = c
            .call_tool_watched("quiet", serde_json::json!({}), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("did not answer tools/call within 1 s"),
            "{err}"
        );
    }

    /// Replies in the reverse order of the requests; logs cancellations.
    const REVERSE: &str = r#"
ids=""
while IFS= read -r line; do
  case "$line" in
    *notifications/cancelled*) echo "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"data\":\"$line\"}}" ; continue ;;
  esac
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  ids="$id $ids"
  set -- $ids
  if [ $# -eq 2 ]; then
    for i in $ids; do echo "{\"jsonrpc\":\"2.0\",\"id\":$i,\"result\":{\"id\":$i}}"; done
    ids=""
  fi
done
"#;

    fn reverse() -> McpServerEntry {
        McpServerEntry {
            command: Some("sh".into()),
            args: Some(vec!["-c".into(), REVERSE.into()]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn requests_in_flight_together_get_their_own_replies() {
        let t = StdioTransport::spawn(&reverse(), None).unwrap();
        let c = t.concurrent().unwrap();
        // The server answers only once both are in, the second one first.
        let (a, b) = tokio::join!(c.request("first", None), async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            c.request("second", None).await
        });
        assert_eq!(a.unwrap()["id"], 1);
        assert_eq!(b.unwrap()["id"], 2);
    }

    #[tokio::test]
    async fn a_request_given_up_on_is_cancelled_at_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("s.log");
        let t = StdioTransport::spawn(&reverse(), Some(&log)).unwrap();
        let c = t.concurrent().unwrap();
        let gave_up = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            c.request("slow", None),
        )
        .await;
        assert!(gave_up.is_err());
        assert!(t.shared.pending.lock().unwrap().is_empty());
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.contains("notifications/cancelled") {
                assert!(text.contains(r#""requestId":1"#), "{text}");
                return;
            }
        }
        panic!("no cancellation reached the server");
    }

    #[tokio::test]
    async fn exited_server_is_an_error() {
        let e = McpServerEntry {
            command: Some("true".into()),
            ..Default::default()
        };
        let mut t = StdioTransport::spawn(&e, None).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let err = t.request("initialize", None).await.unwrap_err().to_string();
        assert!(err.contains("exited") || err.contains("closed"), "{err}");
    }
}
