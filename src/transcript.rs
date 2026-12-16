//! The transcript log: what leaves a long-running chat. Chat entries past
//! `[history] scrollback` and the compression history the ledger lets go
//! are appended here, so the screen, the saved chat and memory stay the
//! same size however long the chat runs.
//!
//! `<state dir>/chatus/logs/<folder>/YYYYMMDD-HHMMSS.jsonl.zst`: JSON lines,
//! one zstd frame per batch appended to the newest file, a new file past
//! `log_rotate_mb`. Read with `zstdcat FILE | jq`. A cut-off last frame
//! (a crash mid-write) loses that batch only. Files older than
//! `log_keep_days`, and the oldest past `log_max_mb`, are deleted.
//!
//! Each line: `{"t": time, "chat": chat id, "kind": "entry" | "ledger", "data": …}`.
//!
//! Housekeeping also keeps the caches (saved tool outputs, research runs)
//! and chatus's own log files from growing without end.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::settings::HistoryConfig;

const EXT: &str = ".jsonl.zst";
const MIB: u64 = 1024 * 1024;
/// A log file of chatus itself (an MCP server's stderr, extraction) is
/// cut back to its newest part past this size.
const LOG_FILE_MAX: u64 = 8 * MIB;
const DAY: Duration = Duration::from_secs(86_400);

pub struct Transcript {
    dir: PathBuf,
    rotate: u64,
    keep: Option<Duration>,
    max: u64,
    /// The file being appended to.
    current: Option<PathBuf>,
}

impl Transcript {
    /// `root`: `<state dir>/chatus`. The folder name is the project's path,
    /// as for saved chats.
    pub fn new(root: &Path, project: &Path, cfg: &HistoryConfig) -> Self {
        Self::at(root.join("logs").join(Self::folder_name(project)), cfg)
    }

    /// A log in `dir`, with the limits of `[history]`.
    pub fn at(dir: PathBuf, cfg: &HistoryConfig) -> Self {
        Self {
            dir,
            rotate: cfg.log_rotate_mb.max(1) * MIB,
            keep: (cfg.log_keep_days > 0).then(|| DAY * cfg.log_keep_days as u32),
            max: cfg.log_max_mb * MIB,
            current: None,
        }
    }

    /// The folder name for a path: its `/` as `-`, at most 200 bytes.
    pub fn folder_name(path: &Path) -> String {
        let name = path.to_string_lossy().replace('/', "-");
        let mut cut = name.len().saturating_sub(200);
        while !name.is_char_boundary(cut) {
            cut += 1;
        }
        name[cut..].to_string()
    }

    pub fn default_root() -> Option<PathBuf> {
        dirs::state_dir()
            .or_else(dirs::cache_dir)
            .map(|d| d.join("chatus"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Log files, oldest first (the names are times).
    fn files(&self) -> Vec<(PathBuf, fs::Metadata)> {
        let mut v: Vec<_> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(EXT))
            .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Append `items` of `kind` for chat `chat` as one compressed frame.
    pub fn append(
        &mut self,
        chat: &str,
        kind: &str,
        items: impl IntoIterator<Item = serde_json::Value>,
    ) -> std::io::Result<()> {
        let t = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        let mut text = Vec::new();
        for data in items {
            let line = serde_json::json!({"t": t, "chat": chat, "kind": kind, "data": data});
            serde_json::to_writer(&mut text, &line)?;
            text.push(b'\n');
        }
        if text.is_empty() {
            return Ok(());
        }
        let frame = zstd::bulk::compress(&text, 3)?;
        let path = self.target()?;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        // One write: another chatus in the folder appends whole frames too.
        f.write_all(&frame)?;
        if f.metadata()?.len() >= self.rotate {
            self.current = None;
            self.purge();
        }
        Ok(())
    }

    /// The file to append to: the newest while it is under the rotation
    /// size, else a new one.
    fn target(&mut self) -> std::io::Result<PathBuf> {
        if let Some(p) = &self.current {
            return Ok(p.clone());
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let newest = self
            .files()
            .pop()
            .filter(|(_, m)| m.len() < self.rotate)
            .map(|(p, _)| p);
        let path = newest.unwrap_or_else(|| {
            let mut name = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
            // Rotating twice in a second: keep the names apart and in order.
            while self.dir.join(format!("{name}{EXT}")).exists() {
                name.push('a');
            }
            self.dir.join(format!("{name}{EXT}"))
        });
        self.current = Some(path.clone());
        Ok(path)
    }

    /// Delete files past the age limit, then the oldest past the size
    /// limit. The current file stays.
    pub fn purge(&self) {
        let now = SystemTime::now();
        let mut files = self.files();
        files.retain(|(p, m)| {
            let old = self.keep.is_some_and(|keep| {
                m.modified()
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > keep)
            });
            if old && Some(p) != self.current.as_ref() {
                let _ = fs::remove_file(p);
                return false;
            }
            true
        });
        if self.max == 0 {
            return;
        }
        let mut total: u64 = files.iter().map(|(_, m)| m.len()).sum();
        for (p, m) in &files {
            if total <= self.max {
                break;
            }
            if Some(p) == self.current.as_ref() {
                continue;
            }
            if fs::remove_file(p).is_ok() {
                total -= m.len();
            }
        }
    }

    /// "N files, X MiB in DIR".
    pub fn describe(&self) -> String {
        let files = self.files();
        let total: u64 = files.iter().map(|(_, m)| m.len()).sum();
        format!(
            "{} file{}, {:.1} MiB in {}",
            files.len(),
            if files.len() == 1 { "" } else { "s" },
            total as f64 / MIB as f64,
            self.dir.display()
        )
    }
}

/// Keep chatus's caches and logs bounded: files in `dirs` older than
/// `keep_days` are deleted (0 = keep), log files over 8 MiB are cut back
/// to their newest half.
pub fn housekeeping(dirs: &[PathBuf], logs: &[PathBuf], keep_days: u64) {
    if keep_days > 0 {
        let now = SystemTime::now();
        let keep = DAY * keep_days as u32;
        for dir in dirs {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let old = e
                    .metadata()
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > keep);
                if old {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }
    for log in logs {
        let _ = shorten_log(log, LOG_FILE_MAX);
    }
}

/// Cut a log over `max` bytes back to its last `max / 2`, from a line
/// start. Writers append, so they go on at the new end.
fn shorten_log(path: &Path, max: u64) -> std::io::Result<()> {
    if fs::metadata(path)?.len() <= max {
        return Ok(());
    }
    let data = fs::read(path)?;
    let mut start = data.len() - (max / 2) as usize;
    if let Some(nl) = data[start..].iter().position(|b| *b == b'\n') {
        start += nl + 1;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, &data[start..])?;
    fs::rename(&tmp, path)
}

/// The log files chatus writes: every MCP server's stderr and the memory
/// extraction log.
pub fn chatus_logs() -> Vec<PathBuf> {
    let Some(cache) = dirs::cache_dir().map(|d| d.join("chatus")) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = fs::read_dir(cache.join("mcp"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    v.push(cache.join("extract.log"));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(rotate_mb: u64, max_mb: u64) -> HistoryConfig {
        HistoryConfig {
            log_rotate_mb: rotate_mb,
            log_max_mb: max_mb,
            ..Default::default()
        }
    }

    fn read_all(dir: &Path) -> Vec<serde_json::Value> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        names.sort();
        let mut out = Vec::new();
        for p in names {
            let text = zstd::stream::decode_all(fs::File::open(p).unwrap()).unwrap();
            for line in String::from_utf8(text).unwrap().lines() {
                out.push(serde_json::from_str(line).unwrap());
            }
        }
        out
    }

    #[test]
    fn batches_append_as_frames_and_read_back_in_order() {
        let d = tempfile::tempdir().unwrap();
        let mut t = Transcript::new(d.path(), Path::new("/p/x"), &cfg(16, 0));
        t.append("c1", "entry", [serde_json::json!({"User": "one"})])
            .unwrap();
        t.append(
            "c1",
            "entry",
            [serde_json::json!({"User": "two"}), serde_json::json!(3)],
        )
        .unwrap();
        t.append("c1", "entry", []).unwrap();
        assert!(t.dir().ends_with("logs/-p-x"));
        let lines = read_all(t.dir());
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["data"]["User"], "one");
        assert_eq!(lines[2]["data"], 3);
        assert_eq!(lines[1]["chat"], "c1");
        assert_eq!(lines[1]["kind"], "entry");
        assert_eq!(t.files().len(), 1, "one file, three frames");
        // A new Transcript (a restart) appends to the same file.
        let mut again = Transcript::new(d.path(), Path::new("/p/x"), &cfg(16, 0));
        again
            .append("c2", "ledger", [serde_json::json!("x")])
            .unwrap();
        assert_eq!(again.files().len(), 1);
        assert_eq!(read_all(t.dir()).len(), 4);
        assert!(again.describe().starts_with("1 file, "));
    }

    #[test]
    fn files_rotate_and_the_oldest_go_past_the_size_limit() {
        let d = tempfile::tempdir().unwrap();
        let mut t = Transcript::new(d.path(), Path::new("/p"), &cfg(1, 3));
        // Random letters from 16 compress about 2:1: some 0.3 MiB a batch.
        let mut seed = 7u64;
        let mut noise = || {
            (0..600_000)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (b'a' + (seed >> 59) as u8) as char
                })
                .collect::<String>()
        };
        for i in 0..12 {
            t.append("c", "entry", [serde_json::json!({"i": i, "s": noise()})])
                .unwrap();
            // Rotation names files by the second.
            if t.current.is_none() {
                std::thread::sleep(Duration::from_millis(1100));
            }
        }
        let files = t.files();
        assert!(files.len() >= 2, "rotated: {files:?}");
        let total: u64 = files.iter().map(|(_, m)| m.len()).sum();
        assert!(total <= 3 * MIB, "purged to the limit: {total}");
        let lines = read_all(t.dir());
        assert_eq!(lines.last().unwrap()["data"]["i"], 11, "newest kept");
        assert!(lines[0]["data"]["i"].as_u64().unwrap() > 0, "oldest gone");
    }

    #[test]
    fn old_files_and_cache_entries_are_deleted() {
        let d = tempfile::tempdir().unwrap();
        let mut t = Transcript::new(d.path(), Path::new("/p"), &cfg(16, 0));
        t.append("c", "entry", [serde_json::json!(1)]).unwrap();
        let old = t.dir().join(format!("20200101-000000{EXT}"));
        fs::write(&old, b"").unwrap();
        let long_ago = SystemTime::now() - DAY * 400;
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        t.purge();
        assert!(!old.exists());
        assert_eq!(t.files().len(), 1);

        let cache = d.path().join("tool-output");
        fs::create_dir_all(&cache).unwrap();
        let (stale, fresh) = (cache.join("a.txt"), cache.join("b.txt"));
        fs::write(&stale, "x").unwrap();
        fs::write(&fresh, "y").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::now() - DAY * 31)
            .unwrap();
        let log = d.path().join("server.log");
        let body: String = (0..300_000).map(|i| format!("line {i}\n")).collect();
        fs::write(&log, &body).unwrap();
        housekeeping(std::slice::from_ref(&cache), std::slice::from_ref(&log), 30);
        assert!(!stale.exists() && fresh.exists());
        shorten_log(&log, 1000).unwrap();
        let kept = fs::read_to_string(&log).unwrap();
        assert!(
            kept.len() <= 500 && kept.ends_with("line 299999\n"),
            "{kept}"
        );
        assert!(kept.starts_with("line "), "cut at a line start");
    }
}
