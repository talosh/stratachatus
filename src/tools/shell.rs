//! `shell`: `bash -c` (`sh -c` without bash) with stdin closed, non-interactive env, a timeout, and
//! hints in the result for the usual failure modes.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::tools::Tool;

/// Short on purpose: anything longer belongs under bg_run, where the chat
/// goes on and the result comes back on its own.
pub const DEFAULT_TIMEOUT_SECS: u64 = 96;
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Under bg_run nobody waits for the command, so long jobs (a codex run, a
/// backtest) fit: 6 hours unless timeout_secs says otherwise, 12 at most.
pub const BG_DEFAULT_TIMEOUT_SECS: u64 = 6 * 3600;
pub const BG_MAX_TIMEOUT_SECS: u64 = 12 * 3600;

pub struct ShellTool;

/// Where and how `shell` commands run (`[tools] shell_cpus`, `shell_nice`):
/// the engine of a local server does part of its work on the CPU, and a
/// dozen busy scripts of the agent took its replies from 27 to 4-11 tokens a
/// second. Children inherit both.
///
/// The CPU list is what keeps them away from the engine. The nice value only
/// counts among programs of the same cgroup: an engine that systemd runs
/// (system.slice) and a chatus in a terminal (user.slice) share a CPU equally
/// whatever it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    pub cpus: Vec<usize>,
    pub nice: i32,
}

static LIMITS: std::sync::RwLock<Option<Limits>> = std::sync::RwLock::new(None);
/// The same for stdio MCP servers and all they start (Claude Code and Codex
/// through agents-mcp, and the scripts those run).
static MCP_LIMITS: std::sync::RwLock<Option<Limits>> = std::sync::RwLock::new(None);

impl Limits {
    /// Start `cmd` within the limits. Sets environment variables too: call it
    /// before setting any that must win.
    pub fn apply(&self, cmd: &mut tokio::process::Command) {
        let nice = self.nice;
        let cpuset = (!self.cpus.is_empty()).then(|| {
            // Worker pools of numeric libraries size themselves by these, not
            // by the CPUs allowed.
            for var in [
                "OMP_NUM_THREADS",
                "OPENBLAS_NUM_THREADS",
                "MKL_NUM_THREADS",
                "NUMEXPR_MAX_THREADS",
            ] {
                if std::env::var_os(var).is_none() {
                    cmd.env(var, self.cpus.len().to_string());
                }
            }
            // SAFETY: a zeroed cpu_set_t is the empty set; CPU_SET stays in it
            // (parse_cpus: below 1024).
            let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            for &c in &self.cpus {
                unsafe { libc::CPU_SET(c, &mut set) };
            }
            set
        });
        // SAFETY: setpriority and sched_setaffinity are system calls, safe
        // between fork and exec; nothing is allocated.
        unsafe {
            cmd.pre_exec(move || {
                if nice > 0 {
                    libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                }
                if let Some(set) = &cpuset {
                    libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), set);
                }
                Ok(())
            });
        }
    }
}

/// "0-3,12-15" -> [0, 1, 2, 3, 12, 13, 14, 15].
pub fn parse_cpus(list: &str) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || format!("shell_cpus: '{part}' is not a CPU number or range (0-3)");
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim(), b.trim()),
            None => (part, part),
        };
        let (a, b): (usize, usize) = (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?);
        if a > b || b >= 1024 {
            return Err(bad());
        }
        out.extend(a..=b);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// The limits of (shell commands, stdio MCP servers). `mcp_nice` None: as the
/// shell.
fn make_limits(
    cpus: &str,
    nice: i32,
    mcp_nice: Option<i32>,
) -> Result<(Option<Limits>, Option<Limits>), String> {
    let cpus = parse_cpus(cpus)?;
    let of = |nice: i32| {
        (!cpus.is_empty() || nice > 0).then(|| Limits {
            cpus: cpus.clone(),
            nice: nice.clamp(0, 19),
        })
    };
    Ok((of(nice), of(mcp_nice.unwrap_or(nice))))
}

/// Set the limits from the config (at startup, before MCP servers start). An
/// error leaves none.
pub fn set_limits(cpus: &str, nice: i32, mcp_nice: Option<i32>) -> Result<(), String> {
    let made = make_limits(cpus, nice, mcp_nice);
    let (shell, mcp) = made.clone().unwrap_or_default();
    *LIMITS.write().unwrap() = shell;
    *MCP_LIMITS.write().unwrap() = mcp;
    made.map(|_| ())
}

pub fn limits() -> Option<Limits> {
    LIMITS.read().unwrap().clone()
}

pub fn mcp_limits() -> Option<Limits> {
    MCP_LIMITS.read().unwrap().clone()
}

/// The limits in force, for the user.
pub fn limits_report() -> Option<String> {
    let (shell, mcp) = (limits(), mcp_limits());
    let cpus = &shell.as_ref().or(mcp.as_ref())?.cpus;
    let threads = if cpus.is_empty() {
        "all CPU threads".to_string()
    } else {
        let list: Vec<String> = cpus.iter().map(usize::to_string).collect();
        format!("CPU threads {}", list.join(","))
    };
    let nice = |l: &Option<Limits>| l.as_ref().map_or(0, |l| l.nice);
    Some(format!(
        "On {threads} ([tools] shell_cpus): shell commands at nice {}, local MCP servers and \
         what they start (Claude Code, Codex) at nice {}.",
        nice(&shell),
        nice(&mcp)
    ))
}

/// What the model is told of them, in the tool's description: it starts as
/// many workers as it has CPU threads.
fn limits_note(l: &Limits) -> String {
    let mut note = String::new();
    if !l.cpus.is_empty() {
        note.push_str(&format!(
            " Commands run on {} CPU threads (the rest serve the model): start at most {} \
             workers (processes, threads, -j {}).",
            l.cpus.len(),
            l.cpus.len(),
            l.cpus.len()
        ));
    }
    if l.nice > 0 {
        note.push_str(" They run at low priority.");
    }
    note
}

/// The shell commands run in: models write bash (`${s//a/b}`, `[[ ]]`, `<(...)`),
/// and sh is often dash, which refuses it.
fn shell_name() -> &'static str {
    static NAME: std::sync::LazyLock<&str> = std::sync::LazyLock::new(|| {
        if crate::web::find_executable("bash").is_some() {
            "bash"
        } else {
            "sh"
        }
    });
    *NAME
}

const DESCRIPTION: &str = " in the project directory. Each call is a new \
     shell (cd does not persist; chain with &&); stdin is closed, so use non-interactive flags. \
     Killed after 96 s unless timeout_secs says otherwise. Anything that may take longer (a \
     backtest, a scan over many files, a build, a download) goes to bg_run with shell: you keep \
     working and its result comes back on its own.";

/// The description for the limits in force (made once for each).
fn description() -> &'static str {
    static MADE: std::sync::Mutex<Vec<(Option<Limits>, &'static str)>> =
        std::sync::Mutex::new(Vec::new());
    let now = limits();
    let mut made = MADE.lock().unwrap();
    if let Some((_, d)) = made.iter().find(|(l, _)| *l == now) {
        return d;
    }
    let note = now.as_ref().map(limits_note).unwrap_or_default();
    let d: &'static str = Box::leak(
        format!("Run a command with {} -c{DESCRIPTION}{note}", shell_name()).into_boxed_str(),
    );
    made.push((now, d));
    d
}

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
        description()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_secs": {
                    "type": "integer",
                    "description": "Default 96, max 600; under bg_run default 21600 (6h), max 43200 (12h)"
                }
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

/// The timeout of a shell command run with bg_run.
pub fn extract_bg_timeout(arguments: &str) -> Duration {
    let secs = serde_json::from_str::<ShellArgs>(arguments)
        .ok()
        .and_then(|a| a.timeout_secs);
    Duration::from_secs(
        secs.unwrap_or(BG_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BG_MAX_TIMEOUT_SECS),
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
    run_with(command, timeout, live, limits()).await
}

/// `run` within `limits` (CPU threads, nice value).
pub async fn run_with(
    command: &str,
    timeout: Duration,
    live: Option<mpsc::UnboundedSender<String>>,
    limits: Option<Limits>,
) -> ShellOutput {
    let mut cmd = tokio::process::Command::new(shell_name());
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
    if let Some(l) = &limits {
        l.apply(&mut cmd);
    }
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
                text: format!("could not start {}: {e}", shell_name()),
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

/// Whether `command` starts something that outlives it: nohup, setsid,
/// disown, or a lone `&` (not `&&`, `2>&1` or `&>`).
fn detaches(command: &str) -> bool {
    let words = command.split(|c: char| c.is_whitespace() || ";|()".contains(c));
    if words
        .clone()
        .any(|w| matches!(w, "nohup" | "setsid" | "disown"))
    {
        return true;
    }
    let b = command.as_bytes();
    let mut quote = None;
    for i in 0..b.len() {
        match (quote, b[i]) {
            (None, q @ (b'\'' | b'"')) => quote = Some(q),
            (Some(q), c) if c == q => quote = None,
            (None, b'&')
                if (i == 0 || !matches!(b[i - 1], b'&' | b'>' | b'<'))
                    && b.get(i + 1).is_none_or(|n| !matches!(n, b'&' | b'>')) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Short advice for common mistakes, appended to the output.
pub fn hints(command: &str, output: &str, timed_out: bool) -> Vec<String> {
    let mut h = Vec::new();
    if timed_out {
        h.push(format!(
            "Run it again with bg_run and shell (up to 12h): you keep working and its result \
             comes back on its own. A larger timeout_secs (max {MAX_TIMEOUT_SECS}) only for \
             something just over the limit."
        ));
    }
    if detaches(command) {
        h.push(
            "This leaves a process running on its own: chatus cannot tell you when it \
             finishes. For a long job use bg_run with shell instead (up to 12h, no nohup or \
             &): its result starts a turn when it ends."
                .into(),
        );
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
    fn cpu_lists_are_read_as_taskset_writes_them() {
        assert_eq!(
            parse_cpus("0-3,12-15").unwrap(),
            [0, 1, 2, 3, 12, 13, 14, 15]
        );
        assert_eq!(parse_cpus(" 5 , 1-2 ,5").unwrap(), [1, 2, 5]);
        assert_eq!(parse_cpus("").unwrap(), Vec::<usize>::new());
        assert!(parse_cpus("3-1").is_err() && parse_cpus("a").is_err());
        let note = limits_note(&Limits {
            cpus: vec![0, 1, 12, 13],
            nice: 19,
        });
        assert!(
            note.contains("4 CPU threads")
                && note.contains("-j 4")
                && note.contains("low priority")
        );
    }

    #[test]
    fn mcp_servers_get_the_same_cpus_and_their_own_nice() {
        let (shell, mcp) = make_limits("8-9", 5, None).unwrap();
        assert_eq!(shell, mcp, "unset: as the shell");
        let (shell, mcp) = make_limits("8-9", 5, Some(8)).unwrap();
        assert_eq!(shell.unwrap().nice, 5);
        let mcp = mcp.unwrap();
        assert_eq!((mcp.cpus, mcp.nice), (vec![8, 9], 8));
        assert_eq!(make_limits("", 0, None).unwrap(), (None, None));
        assert!(make_limits("x", 5, Some(8)).is_err());
    }

    #[tokio::test]
    async fn commands_run_in_bash() {
        if crate::web::find_executable("bash").is_none() {
            return;
        }
        let script = "s=BTC/USD; echo ${s//\\//_}; [[ $s == BTC* ]] && cat <(echo sub)";
        let out = run(script, Duration::from_secs(10), None).await;
        assert!(
            out.text.contains("BTC_USD") && out.text.contains("sub"),
            "{}",
            out.text
        );
        assert!(
            ShellTool
                .description()
                .starts_with("Run a command with bash -c in the project")
        );
    }

    #[tokio::test]
    async fn commands_and_what_they_start_keep_to_the_limits() {
        let limits = Limits {
            cpus: vec![0],
            nice: 7,
        };
        let out = run_with(
            "grep Cpus_allowed_list /proc/self/status; sh -c 'nice; echo $OMP_NUM_THREADS'",
            Duration::from_secs(10),
            None,
            Some(limits),
        )
        .await;
        assert!(out.success, "{}", out.text);
        let lines: Vec<&str> = out.text.lines().collect();
        assert_eq!(lines, ["Cpus_allowed_list:\t0", "7", "1"], "{}", out.text);
        // without limits: as chatus
        let free = run_with("nice", Duration::from_secs(10), None, None).await;
        assert_eq!(free.text.trim(), "0", "{}", free.text);
    }

    #[test]
    fn background_commands_may_run_for_hours() {
        assert_eq!(extract_bg_timeout(r#"{"command":"x"}"#).as_secs(), 6 * 3600);
        assert_eq!(
            extract_bg_timeout(r#"{"command":"x","timeout_secs":99999}"#).as_secs(),
            12 * 3600
        );
        assert_eq!(
            extract_bg_timeout(r#"{"command":"x","timeout_secs":1800}"#).as_secs(),
            1800
        );
    }

    #[test]
    fn extract_command_and_timeout() {
        assert_eq!(
            extract_command(r#"{"command": "echo hello"}"#),
            Some("echo hello".into())
        );
        assert_eq!(extract_command("not json"), None);
        assert_eq!(extract_command(r#"{"other": "value"}"#), None);
        assert_eq!(extract_timeout(r#"{"command":"x"}"#).as_secs(), 96);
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
        for c in [
            "nohup codex exec x > log 2>&1 &",
            "cd r && python run.py > out.log 2>&1 & echo \"pid $!\"",
            "setsid ./job.sh",
            "(sleep 5; touch f) & disown",
            "./a & ./b",
        ] {
            assert!(hints(c, "", false)[0].contains("bg_run"), "{c}");
        }
        for c in [
            "a && b",
            "make 2>&1 | tail",
            "cmd &> log",
            "x >&2",
            "grep '&' f",
        ] {
            assert!(!detaches(c), "{c}");
        }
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
