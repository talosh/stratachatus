//! Base system prompt, loaded from a markdown file.
//!
//! The first of these that exists and is non-empty is used as the base prompt
//! (it REPLACES the built-in one):
//!   1. `[defaults] system_prompt_file` in config.toml (`~` expanded)
//!   2. `<project>/.llama-chat/SYSTEM.md`
//!   3. `<config dir>/llama-chat/SYSTEM.md`  (~/.config/llama-chat/SYSTEM.md)
//!   4. the built-in default (src/prompts/SYSTEM.md, compiled in)
//!
//! `APPEND_SYSTEM.md` in the global and then the project location is appended
//! to whichever base was chosen, so the default can be extended without
//! copying it. Project rules (CLAUDE.md, AGENTS.md, .llama-chat/context.md,
//! .cursor/rules) are still added afterwards as separate system messages.
//!
//! Placeholders: `{{cwd}}`, `{{date}}` (YYYY-MM-DD), `{{os}}`, `{{shell}}`.
//! Unknown placeholders are left as written.

use std::path::{Path, PathBuf};

pub const BUILTIN: &str = include_str!("prompts/SYSTEM.md");
pub const FILE_NAME: &str = "SYSTEM.md";
pub const APPEND_FILE_NAME: &str = "APPEND_SYSTEM.md";

/// Where the prompt came from, for `/system`.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// None = built-in default.
    pub base: Option<PathBuf>,
    pub appended: Vec<PathBuf>,
    /// Configured `system_prompt_file` that could not be read.
    pub missing_override: Option<PathBuf>,
}

pub struct Loaded {
    pub text: String,
    pub sources: Sources,
}

pub fn global_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("llama-chat")
}

pub fn project_dir(project: &Path) -> PathBuf {
    project.join(".llama-chat")
}

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map_or_else(|| PathBuf::from(p), |h| h.join(rest)),
        None => PathBuf::from(p),
    }
}

fn read_nonempty(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Resolve and render the system prompt.
pub fn load(project: &Path, config_dir: &Path, override_file: Option<&str>) -> Loaded {
    let mut sources = Sources::default();
    let mut base = None;

    if let Some(p) = override_file.map(str::trim).filter(|p| !p.is_empty()) {
        let mut path = expand_home(p);
        if path.is_relative() {
            path = project.join(path);
        }
        match read_nonempty(&path) {
            Some(t) => {
                base = Some(t);
                sources.base = Some(path);
            }
            None => sources.missing_override = Some(path),
        }
    }
    if base.is_none() {
        for path in [
            project_dir(project).join(FILE_NAME),
            global_dir(config_dir).join(FILE_NAME),
        ] {
            if let Some(t) = read_nonempty(&path) {
                base = Some(t);
                sources.base = Some(path);
                break;
            }
        }
    }

    let mut text = base.unwrap_or_else(|| BUILTIN.to_string());
    for path in [
        global_dir(config_dir).join(APPEND_FILE_NAME),
        project_dir(project).join(APPEND_FILE_NAME),
    ] {
        if let Some(t) = read_nonempty(&path) {
            text = format!("{}\n\n{}", text.trim_end(), t.trim());
            sources.appended.push(path);
        }
    }

    Loaded {
        text: render(&text, project),
        sources,
    }
}

/// Fill in placeholders.
pub fn render(template: &str, project: &Path) -> String {
    let date = today();
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    template
        .replace("{{cwd}}", &project.display().to_string())
        .replace("{{date}}", &date)
        .replace("{{os}}", std::env::consts::OS)
        .replace("{{shell}}", &shell)
        .trim()
        .to_string()
}

fn today() -> String {
    // Days since the epoch -> civil date (Howard Hinnant's algorithm), UTC.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Write the built-in default to `dir/SYSTEM.md` for editing. Refuses to
/// overwrite an existing file.
pub fn init(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join(FILE_NAME);
    if path.exists() {
        return Err(format!(
            "{} already exists; edit it directly",
            path.display()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::write(&path, BUILTIN).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let project = t.path().join("proj");
        let config = t.path().join("cfg");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        (t, project, config)
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn builtin_when_no_files() {
        let (_t, project, config) = dirs();
        let l = load(&project, &config, None);
        assert!(l.sources.base.is_none());
        assert!(l.text.starts_with("You are an expert software engineer"));
        assert!(
            l.text
                .contains(&format!("working directory is: {}", project.display()))
        );
        assert!(!l.text.contains("{{"));
    }

    #[test]
    fn precedence_override_project_global() {
        let (_t, project, config) = dirs();
        put(&global_dir(&config).join(FILE_NAME), "global {{os}}");
        let l = load(&project, &config, None);
        assert_eq!(l.text, format!("global {}", std::env::consts::OS));

        put(&project_dir(&project).join(FILE_NAME), "project");
        assert_eq!(load(&project, &config, None).text, "project");

        put(&project.join("my.md"), "custom");
        let l = load(&project, &config, Some("my.md"));
        assert_eq!(l.text, "custom");
        assert_eq!(l.sources.base, Some(project.join("my.md")));
    }

    #[test]
    fn missing_override_falls_back_and_is_reported() {
        let (_t, project, config) = dirs();
        put(&global_dir(&config).join(FILE_NAME), "global");
        let l = load(&project, &config, Some("/nonexistent/x.md"));
        assert_eq!(l.text, "global");
        assert_eq!(
            l.sources.missing_override,
            Some(PathBuf::from("/nonexistent/x.md"))
        );
    }

    #[test]
    fn empty_file_is_ignored() {
        let (_t, project, config) = dirs();
        put(&project_dir(&project).join(FILE_NAME), "  \n");
        assert!(load(&project, &config, None).sources.base.is_none());
    }

    #[test]
    fn append_files_extend_base() {
        let (_t, project, config) = dirs();
        put(&project_dir(&project).join(FILE_NAME), "base\n");
        put(&global_dir(&config).join(APPEND_FILE_NAME), "g-extra");
        put(
            &project_dir(&project).join(APPEND_FILE_NAME),
            "p-extra {{cwd}}",
        );
        let l = load(&project, &config, None);
        assert_eq!(
            l.text,
            format!("base\n\ng-extra\n\np-extra {}", project.display())
        );
        assert_eq!(l.sources.appended.len(), 2);
    }

    #[test]
    fn init_writes_once() {
        let (_t, project, _config) = dirs();
        let dir = project_dir(&project);
        let p = init(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), BUILTIN);
        assert!(init(&dir).is_err());
    }

    #[test]
    fn date_format() {
        let d = today();
        assert_eq!(d.len(), 10);
        assert!(d.starts_with("20"));
        assert_eq!(&d[4..5], "-");
    }
}
