//! End-of-session memory extraction in a detached process.
//!
//! Extraction is a model call: on a slow local server it takes a while, and
//! /exit used to wait for it with the terminal blocked. Now /exit starts
//! `chatus --extract-session ID…` in its own session (no terminal, so
//! closing the window or ssh does not stop it) and returns at once. Output
//! goes to `~/.cache/chatus/extract.log`. A session it cannot finish
//! stays open and the next start in that folder retries it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::api::client::ApiClient;
use crate::config::settings::AppConfig;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Job {
    pub sessions: Vec<i64>,
    /// Server display name (as in the header); the default server if unknown.
    pub server: Option<String>,
    pub model: Option<String>,
}

impl Job {
    /// Command-line arguments that make `main` run this job.
    pub fn args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for id in &self.sessions {
            out.extend(["--extract-session".into(), id.to_string()]);
        }
        if let Some(s) = &self.server {
            out.extend(["--server".into(), s.clone()]);
        }
        if let Some(m) = &self.model {
            out.extend(["--model".into(), m.clone()]);
        }
        out
    }
}

fn log_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("chatus")
        .join("extract.log")
}

/// Start the job detached; returns the log file it writes to.
pub fn spawn(job: &Job, project: &Path) -> Result<PathBuf> {
    use std::os::unix::process::CommandExt;
    let log = log_path();
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| log.display().to_string())?;
    let mut cmd = std::process::Command::new(own_exe()?);
    cmd.args(job.args())
        .current_dir(project)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    // Its own session: no controlling terminal, so no SIGHUP when the
    // terminal or ssh connection closes, and Ctrl+C there does not reach it.
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(log)
}

/// This program, to run again. After an install replaced the binary while
/// this chatus ran, Linux names the old one "<path> (deleted)": the new
/// binary at <path> is used then, else `chatus` from PATH.
fn own_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe.exists() {
        return Ok(exe);
    }
    Ok(replaced(&exe).unwrap_or_else(|| PathBuf::from("chatus")))
}

/// "<path> (deleted)" → <path>, when a file is there now.
fn replaced(exe: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(exe.to_str()?.strip_suffix(" (deleted)")?);
    path.exists().then_some(path)
}

fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    crate::system_prompt::stamp_of(secs)
}

/// The server to use: the one named, else the configured default.
fn server(config: &AppConfig, name: Option<&str>) -> Option<crate::config::settings::ServerConfig> {
    name.and_then(|n| config.servers.values().find(|s| s.name == n))
        .or_else(|| config.servers.get(&config.defaults.server))
        .cloned()
}

/// Run the job in this process (the detached child).
pub async fn run(job: Job, config: &AppConfig, project: &Path) -> Result<()> {
    let say = |msg: String| println!("[{}] {}: {msg}", stamp(), project.display());
    let Some(server) = server(config, job.server.as_deref()) else {
        say("no server configured; nothing done".into());
        return Ok(());
    };
    let memory = match crate::memory::MemoryService::open(config, project).await {
        Ok(m) => m,
        Err(e) => {
            say(format!("memory unavailable: {e}"));
            return Ok(());
        }
    };
    let api = ApiClient::new(server);
    let model = job
        .model
        .clone()
        .unwrap_or_else(|| config.defaults.model.clone());
    let secs = config.memory.extraction_timeout_secs.max(30);
    for id in job.sessions {
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(secs),
            memory.extract_session(&api, id, model.clone()),
        )
        .await;
        let took = started.elapsed().as_secs();
        say(match result {
            Ok(Ok(())) => format!("session {id}: memories saved ({took}s)"),
            Ok(Err(e)) => format!("session {id}: not saved: {e}; retried at a later start"),
            Err(_) => format!("session {id}: timed out after {secs}s; retried at a later start"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_replaced_while_running_is_found_at_its_path() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("chatus");
        let gone = PathBuf::from(format!("{} (deleted)", bin.display()));
        assert_eq!(replaced(&gone), None, "nothing installed there yet");
        std::fs::write(&bin, "").unwrap();
        assert_eq!(replaced(&gone), Some(bin.clone()));
        assert_eq!(replaced(&bin), None);
    }

    #[test]
    fn job_round_trips_through_arguments() {
        let job = Job {
            sessions: vec![3, 7],
            server: Some("strata q6".into()),
            model: Some("m".into()),
        };
        assert_eq!(
            job.args(),
            [
                "--extract-session",
                "3",
                "--extract-session",
                "7",
                "--server",
                "strata q6",
                "--model",
                "m"
            ]
        );
    }

    #[test]
    fn server_by_name_else_default() {
        let mut config = AppConfig::default();
        let named = crate::config::settings::ServerConfig {
            name: "Box".into(),
            url: "http://box/v1".into(),
            api_key: None,
        };
        config.servers.insert("box".into(), named);
        assert_eq!(server(&config, Some("Box")).unwrap().url, "http://box/v1");
        let fallback = server(&config, Some("gone")).map(|s| s.name);
        assert_eq!(
            fallback,
            config
                .servers
                .get(&config.defaults.server)
                .map(|s| s.name.clone())
        );
    }
}
