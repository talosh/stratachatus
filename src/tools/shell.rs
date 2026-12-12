//! `shell`: `sh -c` with stdin closed, non-interactive env, a timeout, and
//! hints in the result for the usual failure modes.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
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

/// Output kept per command: this much from the start and from the end.
const KEEP_BYTES: usize = 4 << 20;
/// Output shown live per command.
const MAX_LIVE_BYTES: usize = 2 << 20;
/// How long to wait for more output once the shell itself has exited.
const LINGER: Duration = Duration::from_secs(2);

/// The command and everything it started; killed when dropped.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take().and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: plain syscall; setsid made the pid its group's id.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }

    fn release(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Command output, bounded: the first and last KEEP_BYTES.
#[derive(Default)]
struct Capture {
    head: String,
    tail: std::collections::VecDeque<String>,
    tail_bytes: usize,
    dropped: usize,
}

impl Capture {
    fn push(&mut self, line: String) {
        if self.tail.is_empty() && self.head.len() + line.len() <= KEEP_BYTES {
            self.head.push_str(&line);
            return;
        }
        self.tail_bytes += line.len();
        self.tail.push_back(line);
        while self.tail_bytes > KEEP_BYTES
            && let Some(old) = self.tail.pop_front()
        {
            self.tail_bytes -= old.len();
            self.dropped += old.len();
        }
    }

    fn into_text(self) -> String {
        let mut out = self.head;
        if self.dropped > 0 {
            out.push_str(&format!(
                "[... {} bytes of output dropped ...]\n",
                self.dropped
            ));
        }
        out.extend(self.tail);
        out
    }
}

type Reader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Run `command`. Lines are also sent to `live` as they arrive (for the UI).
pub async fn run(
    command: &str,
    timeout: Duration,
    live: Option<mpsc::UnboundedSender<String>>,
) -> ShellOutput {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("CI", "true")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("npm_config_yes", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);
    // Its own session: everything it starts can be killed together, and a
    // password prompt cannot take over our terminal.
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return ShellOutput {
                text: format!("could not start sh: {e}"),
                success: false,
            };
        }
    };

    let mut group = ProcessGroup(child.id());

    // Bounded: a command that prints faster than we read has to wait.
    let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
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
                let mut stream = stream;
                let mut buf = [0; 8192];
                let mut pending = Vec::new();
                let mut line_start = true;
                while let Ok(n) = stream.read(&mut buf).await {
                    pending.extend_from_slice(&buf[..n]);
                    let text = if n == 0 {
                        String::from_utf8_lossy(&pending).into_owned()
                    } else {
                        crate::api::stream::take_utf8(&mut pending)
                    };
                    for part in text.split_inclusive('\n') {
                        let label = if line_start { prefix } else { "" };
                        line_start = part.ends_with('\n');
                        if tx.send(format!("{label}{part}")).await.is_err() {
                            return;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
            })
        })
        .collect();
    drop(line_tx);

    let mut captured = Capture::default();
    let mut lingering = false;
    let waited = tokio::time::timeout(timeout, async {
        let mut live_bytes = 0;
        let mut status = None;
        let mut eof = false;
        let mut grace = tokio::time::Instant::now();
        while status.is_none() || !eof {
            tokio::select! {
                line = line_rx.recv(), if !eof => match line {
                    Some(line) => {
                        if let Some(live) = &live
                            && live_bytes < MAX_LIVE_BYTES
                        {
                            live_bytes += line.len();
                            let _ = live.send(line.clone());
                        }
                        captured.push(line);
                    }
                    None => eof = true,
                },
                s = child.wait(), if status.is_none() => {
                    status = Some(s);
                    grace = tokio::time::Instant::now() + LINGER;
                }
                // The shell is gone but something it left running (`cmd &`)
                // still holds its output open.
                _ = tokio::time::sleep_until(grace), if status.is_some() => {
                    lingering = true;
                    break;
                }
            }
        }
        status.expect("loop ends with a status")
    })
    .await;
    for r in readers {
        r.abort();
    }
    let text = captured.into_text();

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
            group.kill();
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
    group.release(); // what it deliberately left running may go on
    let mut out = text.trim_end().to_string();
    if lingering {
        out.push_str(
            "\n[a process started by this command is still running; its later output is not \
             shown. Send it to a file, or use bg_run.]",
        );
    }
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

    #[tokio::test]
    async fn partial_stderr_is_visible_before_exit() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let signal = dir.path().join("continue");
        let command = format!(
            "printf abc >&2; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'def\\n' >&2",
            signal.display()
        );
        let run =
            tokio::spawn(async move { run(&command, Duration::from_secs(5), Some(tx)).await });
        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap();
        assert_eq!(first.as_deref(), Some("stderr: abc"));
        std::fs::write(signal, "").unwrap();
        let out = run.await.unwrap();
        assert!(out.success && out.text.contains("stderr: abcdef"));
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

    fn alive(pattern: &str) -> bool {
        std::process::Command::new("pgrep")
            .args(["-fx", pattern])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[tokio::test]
    async fn timeout_kills_children_too() {
        run("(sleep 61.17; true) | cat", Duration::from_secs(1), None).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive("sleep 61.17"));
    }

    #[tokio::test]
    async fn dropping_the_run_kills_children_too() {
        let h = tokio::spawn(run(
            "(sleep 61.19; true) | cat",
            Duration::from_secs(60),
            None,
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(alive("sleep 61.19"));
        h.abort();
        let _ = h.await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive("sleep 61.19"));
    }

    #[tokio::test]
    async fn background_process_does_not_hold_up_the_result() {
        let t = std::time::Instant::now();
        let out = run("sleep 5.23 & echo started", Duration::from_secs(60), None).await;
        assert!(t.elapsed() < Duration::from_secs(4));
        assert!(
            out.success && out.text.starts_with("started"),
            "{}",
            out.text
        );
        assert!(out.text.contains("still running"));
    }

    #[tokio::test]
    async fn endless_output_is_bounded() {
        for cmd in ["yes", "cat /dev/zero"] {
            let out = run(cmd, Duration::from_secs(1), None).await;
            assert!(out.text.len() < 4 * KEEP_BYTES, "{cmd}: {}", out.text.len());
            assert!(out.text.contains("timed out"));
        }
    }

    #[tokio::test]
    async fn large_output_keeps_start_and_end() {
        let out = run("seq 1 2000000", Duration::from_secs(60), None).await;
        assert!(out.success);
        assert!(out.text.starts_with("1\n2\n") && out.text.ends_with("\n2000000"));
        assert!(out.text.contains("bytes of output dropped"));
    }
}
