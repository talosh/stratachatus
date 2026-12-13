//! `research`: run an external agent CLI headless with web access only and
//! return its report.
//!
//! claude: `claude -p` limited to WebSearch/WebFetch, no MCP servers, no
//!         user/project settings, no slash commands, no saved session.
//! codex:  `codex --search exec` with its shell, apps/connectors, plugins,
//!         image, browser and computer tools disabled, user config and rules
//!         ignored, read-only sandbox, no saved session.
//! Both run in an empty scratch directory, so no project files or CLAUDE.md /
//! AGENTS.md are visible to them. Reports are saved under
//! `<cache>/research/`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{setup, untrusted};
use crate::config::settings::ResearchConfig;

static CALLS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Deserialize)]
struct Args {
    question: String,
    backend: Option<String>,
}

pub fn command_for(cfg: &ResearchConfig, backend: &str) -> Option<String> {
    match backend {
        "claude" => Some(cfg.claude_command.clone()),
        "codex" => Some(cfg.codex_command.clone()),
        _ => None,
    }
}

pub fn prompt(question: &str) -> String {
    format!(
        "You are a web research assistant. Research the question below thoroughly: search the \
         web, read the most relevant pages (prefer primary sources: official docs, release \
         notes, papers, source repositories), and cross-check important facts.\n\n\
         Then write a self-contained report in Markdown:\n\
         1. Answer: a direct answer in 2-5 sentences.\n\
         2. Findings: the specifics (versions, dates, numbers, commands, quotes), each with \
            its source.\n\
         3. Caveats: disagreements between sources, uncertainty, things you could not verify.\n\
         4. Sources: the URLs you actually used.\n\n\
         Do not ask follow-up questions; if the question is ambiguous, state your \
         interpretation and answer it. Keep the report under about 1200 words.\n\n\
         Question:\n{question}"
    )
}

const CODEX_DISABLED: [&str; 13] = [
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "remote_plugin",
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "multi_agent",
    "goals",
    "hooks",
    "skill_mcp_dependency_install",
];

/// Argument vector (without the program) for a backend.
pub fn argv(cfg: &ResearchConfig, backend: &str, prompt: &str, out_file: &Path) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    match backend {
        "claude" => {
            for s in [
                "-p",
                prompt,
                "--tools",
                "WebSearch,WebFetch",
                "--allowedTools",
                "WebSearch,WebFetch",
                "--output-format",
                "json",
                "--strict-mcp-config",
                "--setting-sources",
                "",
                "--disable-slash-commands",
                "--no-session-persistence",
            ] {
                a.push(s.into());
            }
            if let Some(m) = &cfg.claude_model {
                a.extend(["--model".into(), m.clone()]);
            }
        }
        _ => {
            a.extend(["--search".into(), "exec".into()]);
            for f in CODEX_DISABLED {
                a.extend(["--disable".into(), f.into()]);
            }
            for s in [
                "-c",
                "include_apply_patch_tool=false",
                "--ignore-user-config",
                "--ignore-rules",
                "--skip-git-repo-check",
                "--ephemeral",
                "-s",
                "read-only",
                "--color",
                "never",
            ] {
                a.push(s.into());
            }
            if let Some(m) = &cfg.codex_model {
                a.extend(["-m".into(), m.clone()]);
            }
            a.extend(["-o".into(), out_file.display().to_string(), prompt.into()]);
        }
    }
    a
}

#[derive(Debug)]
pub struct Outcome {
    pub report: String,
    pub stats: String,
}

/// claude --output-format json: {"result": "...", "is_error": bool, "num_turns": n,
/// "total_cost_usd": x, ...}
pub fn parse_claude(stdout: &str) -> Result<Outcome> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).with_context(|| {
        format!(
            "unexpected claude output: {}",
            super::clip(stdout.trim(), 300)
        )
    })?;
    let report = v["result"].as_str().unwrap_or("").trim().to_string();
    if v["is_error"].as_bool() == Some(true) || report.is_empty() {
        bail!(
            "claude reported an error ({}): {}",
            v["subtype"].as_str().unwrap_or("?"),
            super::clip(&report, 300)
        );
    }
    let mut stats = Vec::new();
    if let Some(t) = v["num_turns"].as_u64() {
        stats.push(format!("{t} turns"));
    }
    if let Some(c) = v["total_cost_usd"].as_f64() {
        stats.push(format!("≈${c:.2} of usage"));
    }
    Ok(Outcome {
        report,
        stats: stats.join(", "),
    })
}

/// codex: report from the -o file; "tokens used\nN" near the end of stderr.
pub fn parse_codex(report: &str, stderr: &str) -> Result<Outcome> {
    let report = report.trim().to_string();
    if report.is_empty() {
        let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
        bail!(
            "codex produced no report: {}",
            tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
        );
    }
    let mut lines = stderr.lines();
    let tokens = std::iter::from_fn(|| lines.next())
        .collect::<Vec<_>>()
        .windows(2)
        .rev()
        .find(|w| w[0].trim() == "tokens used")
        .map(|w| w[1].trim().to_string());
    Ok(Outcome {
        report,
        stats: tokens.map(|t| format!("{t} tokens")).unwrap_or_default(),
    })
}

fn slug(q: &str) -> String {
    let s: String = q
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s
        .split('-')
        .filter(|p| !p.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("-");
    if s.is_empty() { "question".into() } else { s }
}

fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let date = crate::system_prompt::date_of(secs).replace('-', "");
    let t = secs.rem_euclid(86_400);
    format!("{date}-{:02}{:02}{:02}", t / 3600, t / 60 % 60, t % 60)
}

pub async fn run(arguments: &str) -> Result<String> {
    let args: Args = serde_json::from_str(arguments).context("invalid research arguments")?;
    let question = args.question.trim();
    if question.is_empty() {
        bail!("empty question");
    }
    let s = setup();
    let cfg = &s.research;
    let backend = match args.backend.as_deref() {
        Some(b) if s.research_backends.iter().any(|x| x == b) => b.to_string(),
        Some(b) => bail!(
            "research backend '{b}' is not available (available: {})",
            s.research_backends.join(", ")
        ),
        None => s
            .research_backends
            .first()
            .cloned()
            .context("no research backend available")?,
    };
    let used = CALLS.fetch_add(1, Ordering::SeqCst);
    if used >= cfg.max_calls_per_session {
        CALLS.fetch_sub(1, Ordering::SeqCst);
        bail!(
            "research limit reached ({} calls this session, [research] max_calls_per_session); \
             use web_search/web_fetch instead",
            cfg.max_calls_per_session
        );
    }

    let root = s.cache_dir.join("research");
    let id = format!("{}-{}", stamp(), slug(question));
    let work = root.join(format!("work-{id}-{backend}-{used}"));
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let out_file = work.join("report.md");
    let program = command_for(cfg, &backend).unwrap_or_default();
    let started = Instant::now();
    let result = run_backend(&program, &backend, cfg, question, &work, &out_file).await;
    let _ = std::fs::remove_dir_all(&work);
    let outcome = result?;
    let secs = started.elapsed().as_secs();

    let mut saved = root.join(format!("{id}-{backend}.md"));
    let mut n = 2;
    while saved.exists() {
        saved = root.join(format!("{id}-{backend}-{n}.md"));
        n += 1;
    }
    let _ = std::fs::write(
        &saved,
        format!(
            "# Research: {question}\n\nBackend: {backend} · {secs} s · {}\n\n{}\n",
            outcome.stats, outcome.report
        ),
    );
    let mut stats = format!("{backend}, {secs} s");
    if !outcome.stats.is_empty() {
        stats.push_str(&format!(", {}", outcome.stats));
    }
    Ok(format!(
        "{}\nSaved to {}.",
        untrusted(
            "research_report",
            &format!("backend=\"{backend}\" stats=\"{stats}\""),
            &outcome.report
        ),
        saved.display()
    ))
}

async fn run_backend(
    program: &str,
    backend: &str,
    cfg: &ResearchConfig,
    question: &str,
    work: &PathBuf,
    out_file: &Path,
) -> Result<Outcome> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(argv(cfg, backend, &prompt(question), out_file))
        .current_dir(work)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own session: it cannot open /dev/tty and write over the screen.
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    let output = match tokio::time::timeout(
        Duration::from_secs(cfg.timeout_secs),
        child.wait_with_output(),
    )
    .await
    {
        Ok(r) => r?,
        Err(_) => bail!(
            "{backend} research timed out after {} s ([research] timeout_secs)",
            cfg.timeout_secs
        ),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match backend {
        "claude" => parse_claude(&stdout).with_context(|| {
            if output.status.success() {
                String::new()
            } else {
                format!(
                    "claude exited with {}: {}",
                    output.status,
                    super::clip(stderr.trim(), 300)
                )
            }
        }),
        _ => {
            let report = std::fs::read_to_string(out_file).unwrap_or_default();
            parse_codex(&report, &stderr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_argv_is_web_only_and_isolated() {
        let cfg = ResearchConfig {
            claude_model: Some("sonnet".into()),
            ..Default::default()
        };
        let a = argv(&cfg, "claude", "Q", Path::new("/x"));
        let s = a.join(" ");
        assert_eq!(&a[..2], ["-p", "Q"]);
        assert!(s.contains("--tools WebSearch,WebFetch --allowedTools WebSearch,WebFetch"));
        for f in [
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
        ] {
            assert!(a.iter().any(|x| x == f), "{f}");
        }
        let i = a.iter().position(|x| x == "--setting-sources").unwrap();
        assert_eq!(a[i + 1], "", "no user/project settings");
        assert!(s.ends_with("--model sonnet"));
    }

    #[test]
    fn codex_argv_disables_side_effects() {
        let cfg = ResearchConfig::default();
        let a = argv(&cfg, "codex", "Q", Path::new("/tmp/r.md"));
        assert_eq!(&a[..2], ["--search", "exec"]);
        for f in [
            "shell_tool",
            "unified_exec",
            "apps",
            "plugins",
            "computer_use",
        ] {
            assert!(
                a.windows(2).any(|w| w[0] == "--disable" && w[1] == f),
                "{f}"
            );
        }
        assert!(a.windows(2).any(|w| w[0] == "-s" && w[1] == "read-only"));
        assert!(a.windows(2).any(|w| w[0] == "-o" && w[1] == "/tmp/r.md"));
        assert_eq!(a.last().unwrap(), "Q", "prompt last");
    }

    #[test]
    fn parses_claude_json() {
        let o = parse_claude(r#"{"type":"result","subtype":"success","is_error":false,"num_turns":3,"total_cost_usd":0.1234,"result":"Answer:\nYes."}"#).unwrap();
        assert_eq!(o.report, "Answer:\nYes.");
        assert_eq!(o.stats, "3 turns, ≈$0.12 of usage");
        assert!(
            parse_claude(r#"{"is_error":true,"subtype":"error_max_turns","result":""}"#).is_err()
        );
        assert!(parse_claude("not json").is_err());
    }

    #[test]
    fn parses_codex_output() {
        let err = "codex\nthinking\ntokens used\n10,832\n";
        let o = parse_codex("Report text\n", err).unwrap();
        assert_eq!(o.report, "Report text");
        assert_eq!(o.stats, "10,832 tokens");
        assert!(
            parse_codex("  ", "boom\nfailed")
                .unwrap_err()
                .to_string()
                .contains("boom | failed")
        );
    }

    #[test]
    fn slugs_and_prompt() {
        assert_eq!(slug("What's new in Rust 1.100?"), "what-s-new-in-rust-1");
        assert_eq!(slug("???"), "question");
        assert!(prompt("Q?").ends_with("Question:\nQ?"));
        assert_eq!(stamp().len(), 15);
    }
}
