//! `shell`: `sh -c` with stdin closed, non-interactive env, a timeout, and
//! hints in the result for the usual failure modes.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

use crate::tools::Tool;

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;

pub struct ShellTool;

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run a command with sh -c in the project directory. Each call is a new shell (cd \
         does not persist; chain with &&); stdin is closed, so use non-interactive flags."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 120, max 600"}
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: ShellArgs = serde_json::from_str(arguments)?;
        let out = run(&args.command, timeout_of(args.timeout_secs), None).await;
        if out.success {
            Ok(out.text)
        } else {
            Err(anyhow::anyhow!(out.text))
        }
    }
}

pub fn extract_command(arguments: &str) -> Option<String> {
    let args: ShellArgs = serde_json::from_str(arguments).ok()?;
    Some(args.command)
}

pub fn extract_timeout(arguments: &str) -> Duration {
    timeout_of(
        serde_json::from_str::<ShellArgs>(arguments)
            .ok()
            .and_then(|a| a.timeout_secs),
    )
}

fn timeout_of(secs: Option<u64>) -> Duration {
    Duration::from_secs(
        secs.unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS),
    )
}

pub struct ShellOutput {
    /// stdout and stderr lines in arrival order (stderr prefixed), then a
    /// status line and any hints.
    pub text: String,
    pub success: bool,
}

type Reader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Run `command`. Lines are also sent to `live` as they arrive (for the UI).
pub async fn run(
    command: &str,
    timeout: Duration,
    live: Option<mpsc::UnboundedSender<String>>,
) -> ShellOutput {
    let child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("CI", "true")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("npm_config_yes", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return ShellOutput {
                text: format!("could not start sh: {e}"),
                success: false,
            };
        }
    };

    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    let streams: Vec<(Reader, &'static str)> = [
        child.stdout.take().map(|s| (Box::new(s) as Reader, "")),
        child
            .stderr
            .take()
            .map(|s| (Box::new(s) as Reader, "stderr: ")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let readers: Vec<_> = streams
        .into_iter()
        .map(|(stream, prefix)| {
            let tx = line_tx.clone();
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(stream);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    let _ = tx.send(format!("{prefix}{line}"));
                    buf.clear();
                }
            })
        })
        .collect();
    drop(line_tx);

    let mut text = String::new();
    let waited = tokio::time::timeout(timeout, async {
        let collect = async {
            while let Some(line) = line_rx.recv().await {
                if let Some(live) = &live {
                    let _ = live.send(line.clone());
                }
                text.push_str(&line);
            }
        };
        let (status, ()) = tokio::join!(child.wait(), collect);
        status
    })
    .await;
    for r in readers {
        r.abort();
    }

    let (success, status_line, timed_out) = match waited {
        Ok(Ok(s)) if s.success() => (true, String::new(), false),
        Ok(Ok(s)) => (
            false,
            match s.code() {
                Some(c) => format!("(exit code {c})"),
                None => "(killed by a signal)".into(),
            },
            false,
        ),
        Ok(Err(e)) => (false, format!("(wait failed: {e})"), false),
        Err(_) => {
            let _ = child.kill().await;
            (
                false,
                format!(
                    "(timed out after {} s; the command was killed)",
                    timeout.as_secs()
                ),
                true,
            )
        }
    };
    let mut out = text.trim_end().to_string();
    if !status_line.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&status_line);
    }
    if out.is_empty() {
        out.push_str("(no output)");
    }
    for h in hints(command, &out, timed_out) {
        out.push_str("\n[hint] ");
        out.push_str(&h);
    }
    ShellOutput { text: out, success }
}

/// Short advice for common mistakes, appended to the output.
pub fn hints(command: &str, output: &str, timed_out: bool) -> Vec<String> {
    let mut h = Vec::new();
    if timed_out {
        h.push(format!(
            "Pass a larger timeout_secs (max {MAX_TIMEOUT_SECS}), or start long jobs with \
             bg_run and check them with bg_status."
        ));
    }
    let lower = output.to_ascii_lowercase();
    if [
        "not a terminal",
        "not a tty",
        "inappropriate ioctl",
        "eof when reading",
        "no tty present",
        "[y/n]",
        "(y/n)",
        "password:",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        h.push(
            "stdin is closed: the command wanted input. Use non-interactive flags \
             (-y, --yes, --no-input, --batch) or pipe the answer in."
                .into(),
        );
    }
    let c = command.trim();
    if (c == "cd" || c.starts_with("cd "))
        && !c.contains("&&")
        && !c.contains(';')
        && !c.contains('|')
    {
        h.push(
            "cd alone has no effect: every shell call starts in the project directory. \
             Use 'cd dir && command'."
                .into(),
        );
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_command_and_timeout() {
        assert_eq!(
            extract_command(r#"{"command": "echo hello"}"#),
            Some("echo hello".into())
        );
        assert_eq!(extract_command("not json"), None);
        assert_eq!(extract_command(r#"{"other": "value"}"#), None);
        assert_eq!(extract_timeout(r#"{"command":"x"}"#).as_secs(), 120);
        assert_eq!(
            extract_timeout(r#"{"command":"x","timeout_secs":9999}"#).as_secs(),
            600
        );
        assert_eq!(
            extract_timeout(r#"{"command":"x","timeout_secs":5}"#).as_secs(),
            5
        );
    }

    #[test]
    fn metadata() {
        let schema = ShellTool.parameters_schema();
        assert!(schema["properties"]["command"].is_object());
        assert!(schema["properties"]["timeout_secs"].is_object());
    }

    #[tokio::test]
    async fn captures_stdout_stderr_and_exit_code() {
        let out = run(
            "echo hello; echo oops >&2; exit 3",
            Duration::from_secs(10),
            None,
        )
        .await;
        assert!(!out.success);
        assert!(out.text.contains("hello"));
        assert!(out.text.contains("stderr: oops"));
        assert!(out.text.ends_with("(exit code 3)"), "{}", out.text);
    }

    #[tokio::test]
    async fn failing_command_keeps_its_output() {
        let out = run(
            "echo 'error[E0308]: mismatched types'; false",
            Duration::from_secs(10),
            None,
        )
        .await;
        assert!(out.text.contains("mismatched types"));
    }

    #[tokio::test]
    async fn success_without_output() {
        let out = run("true", Duration::from_secs(10), None).await;
        assert!(out.success);
        assert_eq!(out.text, "(no output)");
    }

    #[tokio::test]
    async fn timeout_kills_and_hints() {
        let t = std::time::Instant::now();
        let out = run("sleep 30", Duration::from_secs(1), None).await;
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!out.success);
        assert!(out.text.contains("timed out after 1 s"));
        assert!(out.text.contains("bg_run"));
    }

    #[tokio::test]
    async fn stdin_is_closed() {
        let out = run(
            "read x && echo got:$x || echo no-input",
            Duration::from_secs(10),
            None,
        )
        .await;
        assert!(out.text.contains("no-input"));
    }

    #[tokio::test]
    async fn live_lines_are_forwarded() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = run("echo a; echo b", Duration::from_secs(10), Some(tx)).await;
        assert!(out.success);
        let mut got = Vec::new();
        while let Ok(l) = rx.try_recv() {
            got.push(l);
        }
        assert_eq!(got, vec!["a\n", "b\n"]);
    }

    #[test]
    fn hint_rules() {
        assert!(hints("cd src", "", false)[0].contains("cd alone"));
        assert!(hints("cd src && ls", "", false).is_empty());
        assert!(
            hints(
                "apt install x",
                "Do you want to continue? [Y/n] Abort.",
                false
            )[0]
            .contains("stdin is closed")
        );
        assert!(hints("ls", "ok", false).is_empty());
    }

    #[tokio::test]
    async fn tool_execute_maps_failure_to_err() {
        assert_eq!(
            ShellTool.execute(r#"{"command":"echo hi"}"#).await.unwrap(),
            "hi"
        );
        assert!(ShellTool.execute(r#"{"command":"exit 1"}"#).await.is_err());
        assert!(ShellTool.execute("not json").await.is_err());
    }
}
