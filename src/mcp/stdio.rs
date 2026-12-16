//! stdio transport: newline-delimited JSON-RPC over the child's stdin/stdout.
//! Replies are matched by id; log notifications and other lines in between
//! go to the server log; server requests (ping) are answered.

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::config::mcp_config::McpServerEntry;
use crate::mcp::McpTransport;
use crate::mcp::types::*;

pub struct StdioTransport {
    _child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: u64,
    log: Option<std::fs::File>,
}

impl StdioTransport {
    /// Start the server process. stderr goes to `log` (appended).
    pub fn spawn(entry: &McpServerEntry, log: Option<&Path>) -> Result<Self> {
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
        let mut t = Self {
            _child: child,
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
            log: open_log(),
        };
        t.log_line(&format!("--- started {cmd}"));
        Ok(t)
    }

    fn log_line(&mut self, line: &str) {
        if let Some(f) = self.log.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }

    async fn send(&mut self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .context("MCP server stdin closed")?;
        self.stdin.flush().await?;
        Ok(())
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&serde_json::to_value(JsonRpcRequest::new(
            id, method, params,
        ))?)
        .await?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line).await? == 0 {
                bail!("MCP server exited");
            }
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(text) else {
                let l = format!("[stdout, not JSON] {text}");
                self.log_line(&l);
                continue;
            };
            match classify(&v) {
                Some(Incoming::Response {
                    id: Some(rid),
                    result,
                }) if rid == id => {
                    return result
                        .map_err(|e| anyhow::anyhow!("MCP error {}: {}", e.code, e.message));
                }
                Some(Incoming::Response { .. }) => {} // stale reply to a timed-out request
                Some(Incoming::Request { id: rid, method: m }) => {
                    self.send(&reply_to(&rid, &m)).await?;
                }
                Some(Incoming::Notification { method: m, params }) => {
                    let l = describe_notification(&m, &params);
                    self.log_line(&l);
                }
                None => {
                    let l = format!("[unrecognised] {text}");
                    self.log_line(&l);
                }
            }
        }
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        self.send(&notification(method, params)).await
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
