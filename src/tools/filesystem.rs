//! File tools: read_file, write_file, edit_file, list_files, grep.
//! Relative paths are relative to the project directory (the process cwd).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::tools::Tool;

const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_LIST: usize = 500;
const DEFAULT_GREP: usize = 100;
const MAX_GREP: usize = 500;
const GREP_SECS: u64 = 30;
/// Larger files are left out of a grep over a directory (rg only).
const GREP_FILE_LIMIT: &str = "100M";
/// Output grep reads before it stops the search.
const GREP_MAX_BYTES: usize = 20_000_000;
/// Directories skipped by list_files patterns and grep unless named.
const NOISE_DIRS: [&str; 5] = [".git", "target", "node_modules", ".venv", "__pycache__"];

// --- read_file -------------------------------------------------------------

pub struct ReadFileTool;

#[derive(Deserialize)]
struct ReadFileArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a text file. Lines are numbered (number, tab, text); the numbers are not part \
         of the file. Long files: use offset/limit."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "offset": {"type": "integer", "description": "First line (1-based)"},
                "limit": {"type": "integer", "description": "Max lines (default 2000)"}
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: ReadFileArgs = serde_json::from_str(arguments)?;
        let meta = tokio::fs::metadata(&args.path)
            .await
            .map_err(|e| no_file(&args.path, e))?;
        if meta.is_dir() {
            bail!("{} is a directory; use list_files", args.path);
        }
        let bytes = tokio::fs::read(&args.path)
            .await
            .map_err(|e| no_file(&args.path, e))?;
        if bytes[..bytes.len().min(8192)].contains(&0) {
            bail!(
                "{} looks binary ({} bytes); inspect it with shell (file, xxd | head) if needed",
                args.path,
                bytes.len()
            );
        }
        Ok(number_lines(
            &String::from_utf8_lossy(&bytes),
            args.offset.unwrap_or(1),
            args.limit.unwrap_or(DEFAULT_READ_LINES),
        ))
    }
}

/// Why `path` could not be opened. For a missing file: which part of the path is
/// missing, and what is there with a similar name.
fn no_file(path: &str, e: std::io::Error) -> anyhow::Error {
    if e.kind() != std::io::ErrorKind::NotFound {
        return anyhow::anyhow!("{path}: {e}");
    }
    let similar = similar_paths(Path::new(path));
    let hint = if similar.is_empty() {
        "Look for it with list_files.".to_string()
    } else {
        format!("Similar: {}", similar.join(", "))
    };
    match missing_dir(Path::new(path)) {
        Some(d) => anyhow::anyhow!(
            "No such file: {path} (there is no directory {}). {hint}",
            d.display()
        ),
        None => anyhow::anyhow!("No such file: {path}. {hint}"),
    }
}

/// The first directory of `path` that does not exist.
fn missing_dir(path: &Path) -> Option<&Path> {
    let dirs: Vec<&Path> = path.ancestors().skip(1).collect();
    dirs.into_iter()
        .rev()
        .find(|d| !d.as_os_str().is_empty() && !d.exists())
}

/// Up to 3 paths that `path` may have meant: the same name in a directory next
/// to it, then similar names where the path stops existing.
fn similar_paths(path: &Path) -> Vec<String> {
    const MAX_ENTRIES: usize = 50_000;
    let dir_of = |p: &Path| match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let shown = |p: &Path| p.strip_prefix(".").unwrap_or(p).display().to_string();
    let entries = |d: &Path| {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .take(MAX_ENTRIES)
            .flatten()
    };
    let Some(name) = path.file_name() else {
        return Vec::new();
    };
    let parent = dir_of(path);
    let mut found: Vec<String> = entries(&dir_of(&parent))
        .map(|e| e.path())
        .filter(|d| *d != parent && d.join(name).exists())
        .map(|d| shown(&d.join(name)))
        .collect();
    found.sort();
    let missing = missing_dir(path).unwrap_or(path);
    let want = missing
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut near: Vec<(f64, String)> = entries(&dir_of(missing))
        .filter_map(|e| {
            let score = likeness(&want, &e.file_name().to_string_lossy());
            (score >= 0.6).then(|| (score, shown(&e.path())))
        })
        .collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.extend(near.into_iter().map(|(_, p)| p));
    found.truncate(3);
    found
}

/// How alike two file names are, from 0 to about 1.3: the letter pairs they
/// share, and more for the same first word when it has a number (S3580_...).
fn likeness(a: &str, b: &str) -> f64 {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let pairs = |s: &str| {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()
    };
    let (pa, mut pb) = (pairs(&a), pairs(&b));
    let total = pa.len() + pb.len();
    if total == 0 {
        return 0.0;
    }
    let mut same = 0;
    for p in &pa {
        if let Some(i) = pb.iter().position(|q| q == p) {
            pb.swap_remove(i);
            same += 1;
        }
    }
    let word = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .next()
            .filter(|w| w.len() > 2 && w.contains(|c: char| c.is_ascii_digit()))
            .map(String::from)
    };
    let id = word(&a).is_some() && word(&a) == word(&b);
    2.0 * f64::from(same) / total as f64 + if id { 0.3 } else { 0.0 }
}

/// `cat -n`-style view of lines `offset..offset+limit` (1-based).
pub fn number_lines(text: &str, offset: usize, limit: usize) -> String {
    if text.is_empty() {
        return "(empty file)".into();
    }
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = offset.max(1);
    if start > total {
        return format!("(offset {start} is past the end: the file has {total} lines)");
    }
    let end = (start - 1 + limit.max(1)).min(total);
    let mut out = String::new();
    for (i, line) in lines[start - 1..end].iter().enumerate() {
        let n = start + i;
        match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((cut, _)) => out.push_str(&format!(
                "{n:>6}\t{}…[+{} chars]\n",
                &line[..cut],
                line[cut..].chars().count()
            )),
            None => out.push_str(&format!("{n:>6}\t{line}\n")),
        }
    }
    if end < total || start > 1 {
        out.push_str(&format!("[lines {start}-{end} of {total}"));
        if end < total {
            out.push_str(&format!("; continue with offset={}", end + 1));
        }
        out.push(']');
    }
    out.trim_end().to_string()
}

// --- write_file ------------------------------------------------------------

pub struct WriteFileTool;

#[derive(Deserialize)]
struct WriteFileArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file with the given content (parent directories are created). \
         Prefer edit_file for changes to existing files."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"]
        })
    }
    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: WriteFileArgs = serde_json::from_str(arguments)?;
        let existed = Path::new(&args.path).exists();
        if let Some(parent) = Path::new(&args.path).parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("cannot create the directory {}", parent.display()))?;
        }
        tokio::fs::write(&args.path, &args.content)
            .await
            .with_context(|| format!("cannot write {}", args.path))?;
        Ok(format!(
            "{} {} ({} lines, {} bytes)",
            if existed { "Overwrote" } else { "Created" },
            args.path,
            args.content.lines().count(),
            args.content.len()
        ))
    }
}

// --- edit_file -------------------------------------------------------------

pub struct EditFileTool;

#[derive(Deserialize)]
struct EditFileArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace exact text in a file. old_string must match exactly (whitespace included) \
         and be unique unless replace_all is true."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_string": {"type": "string"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"}
            },
            "required": ["path", "old_string", "new_string"]
        })
    }
    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: EditFileArgs = serde_json::from_str(arguments)?;
        if args.old_string.is_empty() {
            bail!("old_string is empty; use write_file to create a file");
        }
        let contents = tokio::fs::read_to_string(&args.path)
            .await
            .map_err(|e| no_file(&args.path, e))?;
        let lines = match_lines(&contents, &args.old_string);
        match lines.len() {
            0 => bail!(
                "old_string not found in {}. {}",
                args.path,
                not_found_hint(&contents, &args.old_string)
            ),
            n if n > 1 && !args.replace_all => bail!(
                "old_string matches {n} times in {} (lines {}). Include more surrounding text \
                 to make it unique, or set replace_all=true.",
                args.path,
                list_lines(&lines)
            ),
            _ => {}
        }
        let updated = if args.replace_all {
            contents.replace(&args.old_string, &args.new_string)
        } else {
            contents.replacen(&args.old_string, &args.new_string, 1)
        };
        tokio::fs::write(&args.path, &updated)
            .await
            .with_context(|| format!("cannot write {}", args.path))?;
        Ok(format!(
            "Edited {}: {} replacement{} (line{} {})",
            args.path,
            lines.len(),
            if lines.len() == 1 { "" } else { "s" },
            if lines.len() == 1 { "" } else { "s" },
            list_lines(&lines)
        ))
    }
}

/// 1-based line numbers where `needle` starts (non-overlapping).
fn match_lines(hay: &str, needle: &str) -> Vec<usize> {
    hay.match_indices(needle)
        .map(|(i, _)| hay[..i].matches('\n').count() + 1)
        .collect()
}

fn list_lines(lines: &[usize]) -> String {
    let mut s: Vec<String> = lines.iter().take(10).map(|n| n.to_string()).collect();
    if lines.len() > 10 {
        s.push("…".into());
    }
    s.join(", ")
}

fn not_found_hint(contents: &str, old: &str) -> String {
    let numbered = old.lines().filter(|l| !l.trim().is_empty()).all(|l| {
        let t = l.trim_start();
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && t[digits..].starts_with('\t')
    });
    if numbered {
        return "old_string contains read_file line numbers: remove the number+tab prefix \
                from each line."
            .into();
    }
    let first = old
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if !first.is_empty()
        && let Some((n, line)) = contents
            .lines()
            .enumerate()
            .find(|(_, l)| l.trim() == first)
    {
        return format!(
            "Its first line matches line {} when whitespace is ignored: {:?}. Copy the exact \
             indentation and line breaks from read_file.",
            n + 1,
            crate::web::clip(line, 120)
        );
    }
    "Read the file again with read_file and copy the text exactly.".into()
}

// --- list_files ------------------------------------------------------------

pub struct ListFilesTool;

#[derive(Deserialize)]
struct ListFilesArgs {
    #[serde(default = "dot")]
    path: String,
    pattern: Option<String>,
}

fn dot() -> String {
    ".".into()
}

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }
    fn description(&self) -> &str {
        "List a directory, or find files with a glob pattern ('**/*.rs' searches \
         subdirectories; .git, target, node_modules are skipped)."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory (default .)"},
                "pattern": {"type": "string"}
            }
        })
    }
    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: ListFilesArgs = serde_json::from_str(arguments)?;
        let base = args.path.trim_end_matches('/');
        let base = if base.is_empty() { "/" } else { base };
        let mut entries: Vec<String> = match &args.pattern {
            None => {
                let mut rd = tokio::fs::read_dir(base)
                    .await
                    .map_err(|e| no_file(base, e))?;
                let mut v = Vec::new();
                while let Some(e) = rd.next_entry().await? {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let dir = e.file_type().await.is_ok_and(|t| t.is_dir());
                    v.push(if dir { format!("{name}/") } else { name });
                }
                v
            }
            Some(pat) => {
                let named = |d: &str| pat.contains(d);
                glob::glob(&format!("{base}/{pat}"))?
                    .flatten()
                    .filter(|p| {
                        !p.components().any(|c| {
                            let c = c.as_os_str().to_string_lossy();
                            NOISE_DIRS.contains(&c.as_ref()) && !named(&c)
                        })
                    })
                    .map(|p| {
                        let s = p.display().to_string();
                        if p.is_dir() { format!("{s}/") } else { s }
                    })
                    .collect()
            }
        };
        entries.sort();
        let total = entries.len();
        if total == 0 {
            return Ok("(no matches)".into());
        }
        entries.truncate(MAX_LIST);
        let mut out = entries.join("\n");
        if total > MAX_LIST {
            out.push_str(&format!(
                "\n[{} more not shown; use a narrower path or pattern]",
                total - MAX_LIST
            ));
        }
        Ok(out)
    }
}

// --- grep ------------------------------------------------------------------

pub struct GrepTool;

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    max_results: Option<usize>,
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regular expression; returns path:line:text. Skips \
         binary files, .git/target/node_modules and, in a directory, files over 100 MB (name such \
         a file to search it). Stops after 30 s with what it has found: in a large directory give \
         a glob or a narrower path."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Extended regex"},
                "path": {"type": "string"},
                "glob": {"type": "string", "description": "e.g. *.rs"},
                "ignore_case": {"type": "boolean"},
                "max_results": {"type": "integer"}
            },
            "required": ["pattern"]
        })
    }
    async fn execute(&self, arguments: &str) -> Result<String> {
        let args: GrepArgs = serde_json::from_str(arguments)?;
        let max = args.max_results.unwrap_or(DEFAULT_GREP).clamp(1, MAX_GREP);
        if let Err(e) = tokio::fs::metadata(&args.path).await {
            return Err(no_file(&args.path, e));
        }
        let mut cmd;
        if crate::web::find_executable("rg").is_some() {
            cmd = tokio::process::Command::new("rg");
            cmd.args(["--line-number", "--no-heading", "--color", "never"]);
            // A file named as the path is searched whatever its size.
            cmd.args(["--max-filesize", GREP_FILE_LIMIT]);
            if args.ignore_case {
                cmd.arg("-i");
            }
            if let Some(g) = &args.glob {
                cmd.args(["-g", g]);
            }
            for d in NOISE_DIRS {
                cmd.args(["-g", &format!("!{d}/")]);
            }
        } else {
            cmd = tokio::process::Command::new("grep");
            cmd.args(["-rnIE", "--color=never"]);
            if args.ignore_case {
                cmd.arg("-i");
            }
            if let Some(g) = &args.glob {
                cmd.arg(format!("--include={g}"));
            }
            for d in NOISE_DIRS {
                cmd.arg(format!("--exclude-dir={d}"));
            }
        }
        cmd.arg("-e")
            .arg(&args.pattern)
            .arg(&args.path)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        if Path::new(&args.path).is_file() {
            // Matches of one large file come as they are found.
            cmd.arg("--line-buffered");
        }
        let out = search(cmd, Duration::from_secs(GREP_SECS), GREP_MAX_BYTES).await?;
        match out.code {
            _ if out.stopped.is_some() => {}
            Some(0) => {}
            Some(1) => return Ok("(no matches)".into()),
            // Some files could not be read; the matches are still good.
            Some(2) if !out.stdout.is_empty() => {}
            _ => bail!(
                "grep failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        let mut result: Vec<String> = lines
            .iter()
            .take(max)
            .map(|l| crate::web::clip(l, 300))
            .collect();
        if lines.len() > max {
            result.push(format!(
                "[{} more matches not shown; narrow the pattern, path or glob]",
                lines.len() - max
            ));
        }
        if let Some(why) = out.stopped {
            if lines.is_empty() {
                bail!(
                    "grep {why} and found nothing until then; not all files were searched. Narrow \
                     the path or give a glob, or run it with bg_run and shell"
                );
            }
            result.push(format!(
                "[grep {why}: not all files were searched. Narrow the path or give a glob for the \
                 rest]"
            ));
        } else if out.code != Some(0) {
            let err = String::from_utf8_lossy(&out.stderr);
            let n = err.lines().count();
            result.push(format!(
                "[{n} error{}, e.g. {}]",
                if n == 1 { "" } else { "s" },
                crate::web::clip(err.lines().next().unwrap_or("?"), 200)
            ));
        }
        Ok(result.join("\n"))
    }
}

/// What a search printed, and why it was stopped before its end.
struct Found {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stopped: Option<String>,
}

/// Run a search for at most `limit` and `max_bytes` of output. What it printed
/// until then is kept, up to its last whole line.
async fn search(
    mut cmd: tokio::process::Command,
    limit: Duration,
    max_bytes: usize,
) -> Result<Found> {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    let errors = tokio::spawn(async move {
        let mut text = Vec::new();
        let mut err = err;
        let mut buf = [0u8; 8192];
        while let Ok(n) = err.read(&mut buf).await {
            if n == 0 {
                break;
            }
            // Read on: a full pipe would stop the search.
            if text.len() < 100_000 {
                text.extend_from_slice(&buf[..n]);
            }
        }
        text
    });
    let mut stdout = Vec::new();
    let read = async {
        let mut buf = vec![0u8; 65536];
        loop {
            let n = out.read(&mut buf).await?;
            if n == 0 {
                return Ok::<bool, std::io::Error>(true);
            }
            stdout.extend_from_slice(&buf[..n]);
            if stdout.len() >= max_bytes {
                return Ok(false);
            }
        }
    };
    let stopped = match tokio::time::timeout(limit, read).await {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some("stopped at too many matches".to_string()),
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => Some(format!("stopped after {} s", limit.as_secs())),
    };
    let code = if stopped.is_some() {
        child.kill().await.ok();
        let whole = stdout
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        stdout.truncate(whole);
        None
    } else {
        child.wait().await?.code()
    };
    Ok(Found {
        code,
        stdout,
        stderr: errors.await.unwrap_or_default(),
        stopped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chatus-fs-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn args(v: serde_json::Value) -> String {
        v.to_string()
    }

    // --- read_file ---

    #[tokio::test]
    async fn read_numbers_lines_and_pages() {
        let dir = temp_dir("read");
        let f = dir.join("a.txt");
        let text: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&f, &text).unwrap();
        let p = f.display().to_string();
        let all = ReadFileTool
            .execute(&args(serde_json::json!({"path": p})))
            .await
            .unwrap();
        assert!(all.starts_with("     1\tline 1\n"));
        assert!(
            all.ends_with("    10\tline 10"),
            "no footer when complete: {all}"
        );
        let part = ReadFileTool
            .execute(&args(
                serde_json::json!({"path": p, "offset": 3, "limit": 2}),
            ))
            .await
            .unwrap();
        assert_eq!(
            part,
            "     3\tline 3\n     4\tline 4\n[lines 3-4 of 10; continue with offset=5]"
        );
        let past = ReadFileTool
            .execute(&args(serde_json::json!({"path": p, "offset": 50})))
            .await
            .unwrap();
        assert!(past.contains("past the end"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn read_refuses_binary_and_dirs() {
        let dir = temp_dir("read-bin");
        let f = dir.join("b.bin");
        std::fs::write(&f, [0u8, 1, 2, 3]).unwrap();
        let e = ReadFileTool
            .execute(&args(serde_json::json!({"path": f.display().to_string()})))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("binary"));
        let e = ReadFileTool
            .execute(&args(
                serde_json::json!({"path": dir.display().to_string()}),
            ))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("directory"));
        let e = ReadFileTool
            .execute(r#"{"path":"/nonexistent/x"}"#)
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("there is no directory /nonexistent"),
            "{e}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_missing_file_names_similar_ones() {
        let dir = temp_dir("missing");
        for f in [
            "studies/S3580_multi_asset_allocation.md",
            "studies/S3581_multi_asset_review.md",
            "studies/unrelated.txt",
            "notes/audit3.md",
        ] {
            let f = dir.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
        let read = async |p: &str| {
            let p = dir.join(p).display().to_string();
            let e = ReadFileTool
                .execute(&args(serde_json::json!({"path": p})))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.starts_with(&format!("No such file: {p}")), "{e}");
            e
        };
        let e = read("studies/S3580_multi_asset_allocation_RESULTS.md").await;
        let first = e.split("Similar: ").nth(1).unwrap();
        assert!(
            first
                .split(", ")
                .next()
                .unwrap()
                .ends_with("studies/S3580_multi_asset_allocation.md"),
            "{e}"
        );
        assert!(!e.contains("unrelated"), "{e}");
        let e = read("studies/audit3.md").await;
        assert!(
            e.contains("notes/audit3.md"),
            "in the directory next to it: {e}"
        );
        let e = read("study/S3580_multi_asset_allocation.md").await;
        assert!(e.contains("there is no directory"), "{e}");
        assert!(e.contains("studies/S3580_multi_asset_allocation.md"), "{e}");
        let e = read("studies/zzz.bin").await;
        assert!(e.contains("list_files"), "{e}");
        let e = EditFileTool
            .execute(&args(serde_json::json!({
                "path": dir.join("notes/audit4.md").display().to_string(),
                "old_string": "x", "new_string": "y"
            })))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("notes/audit3.md"), "{e}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_search_keeps_what_it_found_when_stopped() {
        let sh = |script: &str| {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", script]).kill_on_drop(true);
            c
        };
        let slow = sh("echo a:1:x; printf half; exec sleep 30");
        let r = search(slow, Duration::from_secs(1), 1000).await.unwrap();
        assert_eq!(r.stdout, b"a:1:x\n", "whole lines only");
        assert_eq!(r.stopped.as_deref(), Some("stopped after 1 s"));
        let endless = sh("while :; do echo a:1:x; done");
        let r = search(endless, Duration::from_secs(20), 1000)
            .await
            .unwrap();
        assert!(r.stdout.len() >= 900 && r.stopped.is_some());
        let done = sh("echo a:1:x; echo bad >&2; exit 2");
        let r = search(done, Duration::from_secs(20), 1000).await.unwrap();
        assert_eq!((r.code, r.stopped), (Some(2), None));
        assert_eq!(r.stderr, b"bad\n");
    }

    #[test]
    fn long_lines_are_cut_and_empty_files_reported() {
        let long = "x".repeat(MAX_LINE_CHARS + 5);
        assert!(number_lines(&long, 1, 10).ends_with("…[+5 chars]"));
        assert_eq!(number_lines("", 1, 10), "(empty file)");
    }

    // --- write_file ---

    #[tokio::test]
    async fn write_reports_created_and_overwrote() {
        let dir = temp_dir("write");
        let f = dir.join("sub/dir/x.txt").display().to_string();
        let r = WriteFileTool
            .execute(&args(serde_json::json!({"path": f, "content": "a\nb\n"})))
            .await
            .unwrap();
        assert_eq!(r, format!("Created {f} (2 lines, 4 bytes)"));
        let r = WriteFileTool
            .execute(&args(serde_json::json!({"path": f, "content": "new"})))
            .await
            .unwrap();
        assert!(r.starts_with("Overwrote"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        std::fs::remove_dir_all(dir).ok();
    }

    // --- edit_file ---

    #[tokio::test]
    async fn edit_unique_multiple_and_replace_all() {
        let dir = temp_dir("edit");
        let f = dir.join("c.rs");
        std::fs::write(&f, "fn a() {}\nlet x = 1;\nlet x = 1;\n").unwrap();
        let p = f.display().to_string();
        let r = EditFileTool
            .execute(&args(
                serde_json::json!({"path": p, "old_string": "fn a()", "new_string": "fn b()"}),
            ))
            .await
            .unwrap();
        assert_eq!(r, format!("Edited {p}: 1 replacement (line 1)"));
        let e = EditFileTool
            .execute(&args(serde_json::json!({"path": p, "old_string": "let x = 1;", "new_string": "let y = 2;"})))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("matches 2 times") && e.contains("lines 2, 3") && e.contains("replace_all"),
            "{e}"
        );
        let r = EditFileTool
            .execute(&args(serde_json::json!({"path": p, "old_string": "let x = 1;", "new_string": "let y = 2;", "replace_all": true})))
            .await
            .unwrap();
        assert!(r.contains("2 replacements (lines 2, 3)"));
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "fn b() {}\nlet y = 2;\nlet y = 2;\n"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn edit_not_found_hints() {
        let dir = temp_dir("edit-hint");
        let f = dir.join("d.rs");
        std::fs::write(&f, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let p = f.display().to_string();
        let e = EditFileTool
            .execute(&args(serde_json::json!({"path": p, "old_string": "     2\t    println!(\"hi\");", "new_string": "x"})))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("line numbers"), "{e}");
        let e = EditFileTool
            .execute(&args(serde_json::json!({"path": p, "old_string": "fn main() {\nprintln!(\"hi\");", "new_string": "x"})))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("matches line 1 when whitespace is ignored"),
            "{e}"
        );
        let e = EditFileTool
            .execute(&args(
                serde_json::json!({"path": p, "old_string": "nothing like it", "new_string": "x"}),
            ))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("Read the file again"));
        assert!(
            EditFileTool
                .execute(&args(
                    serde_json::json!({"path": p, "old_string": "", "new_string": "x"})
                ))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    // --- list_files ---

    #[tokio::test]
    async fn list_dir_pattern_recursive_and_noise() {
        let dir = temp_dir("list");
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::write(dir.join("a.txt"), "").unwrap();
        std::fs::write(dir.join("src/b.rs"), "").unwrap();
        std::fs::write(dir.join("src/deep/c.rs"), "").unwrap();
        std::fs::write(dir.join("target/debug/junk.rs"), "").unwrap();
        let p = dir.display().to_string();
        let top = ListFilesTool
            .execute(&args(serde_json::json!({"path": p})))
            .await
            .unwrap();
        assert_eq!(top, "a.txt\nsrc/\ntarget/");
        let rs = ListFilesTool
            .execute(&args(serde_json::json!({"path": p, "pattern": "**/*.rs"})))
            .await
            .unwrap();
        assert!(rs.contains("src/b.rs") && rs.contains("src/deep/c.rs"));
        assert!(!rs.contains("junk.rs"), "target/ skipped: {rs}");
        let t = ListFilesTool
            .execute(&args(
                serde_json::json!({"path": p, "pattern": "target/**/*.rs"}),
            ))
            .await
            .unwrap();
        assert!(t.contains("junk.rs"), "named noise dir is searched");
        let none = ListFilesTool
            .execute(&args(serde_json::json!({"path": p, "pattern": "*.zzz"})))
            .await
            .unwrap();
        assert_eq!(none, "(no matches)");
        std::fs::remove_dir_all(dir).ok();
    }

    // --- grep ---

    #[tokio::test]
    async fn grep_finds_caps_and_filters() {
        let dir = temp_dir("grep");
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn Beta() {}\n").unwrap();
        std::fs::write(dir.join("b.txt"), "fn alpha in text\n").unwrap();
        std::fs::write(dir.join("target/x.rs"), "fn alpha() {}\n").unwrap();
        let p = dir.display().to_string();
        let r = GrepTool
            .execute(&args(serde_json::json!({"pattern": "fn alpha", "path": p})))
            .await
            .unwrap();
        assert!(
            r.contains("a.rs:1:fn alpha() {}") && r.contains("b.txt:1:"),
            "{r}"
        );
        assert!(!r.contains("target"), "{r}");
        let r = GrepTool
            .execute(&args(
                serde_json::json!({"pattern": "alpha", "path": p, "glob": "*.rs"}),
            ))
            .await
            .unwrap();
        assert!(!r.contains("b.txt"));
        let r = GrepTool
            .execute(&args(
                serde_json::json!({"pattern": "beta", "path": p, "ignore_case": true}),
            ))
            .await
            .unwrap();
        assert!(r.contains("Beta"));
        let r = GrepTool
            .execute(&args(
                serde_json::json!({"pattern": "fn", "path": p, "max_results": 1}),
            ))
            .await
            .unwrap();
        assert!(r.contains("more matches not shown"));
        let r = GrepTool
            .execute(&args(serde_json::json!({"pattern": "zzzz", "path": p})))
            .await
            .unwrap();
        assert_eq!(r, "(no matches)");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn grep_keeps_matches_when_a_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "needle here").unwrap();
        let locked = d.path().join("locked.txt");
        std::fs::write(&locked, "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&locked).is_ok() {
            return; // running as root
        }
        let args = serde_json::json!({"pattern": "needle", "path": d.path()});
        let out = GrepTool.execute(&args.to_string()).await.unwrap();
        assert!(
            out.contains("needle here") && out.contains("[1 error"),
            "{out}"
        );
    }
}
