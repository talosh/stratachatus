//! Base system prompt, loaded from a markdown file.
//!
//! The first of these that exists and is non-empty is used:
//!   1. `<project>/SYSTEM.md`
//!   2. `<config dir>/chatus/SYSTEM.md`  (~/.config/chatus/SYSTEM.md)
//!
//! With neither, there is no base system prompt: the model starts clean.
//! Project rules (CLAUDE.md, AGENTS.md, .chatus/context.md, .cursor/rules)
//! are added separately as system messages either way.
//!
//! Placeholders: `{{cwd}}`, `{{date}}` (YYYY-MM-DD, UTC), `{{time}}`
//! (HH:MM UTC), `{{os}}`, `{{shell}}`. Unknown placeholders are left as written.
//!
//! `{{time}}` is when the file was loaded (the session start), not "now":
//! for the current time, `[defaults] timestamp_messages = true` puts it in
//! front of each user message (`stamped`), which keeps the prompt's cached
//! start valid.

use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "SYSTEM.md";

pub struct Loaded {
    pub text: String,
    pub path: PathBuf,
}

/// Candidate files in priority order.
pub fn candidates(project: &Path, config_dir: &Path) -> [PathBuf; 2] {
    [
        project.join(FILE_NAME),
        config_dir.join("chatus").join(FILE_NAME),
    ]
}

/// The system prompt, or None when no SYSTEM.md is found.
pub fn load(project: &Path, config_dir: &Path) -> Option<Loaded> {
    candidates(project, config_dir)
        .into_iter()
        .find_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            if text.trim().is_empty() {
                return None;
            }
            Some(Loaded {
                text: render(&text, project),
                path,
            })
        })
}

/// Fill in placeholders.
pub fn render(template: &str, project: &Path) -> String {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    template
        .replace("{{cwd}}", &project.display().to_string())
        .replace("{{date}}", &today())
        .replace("{{time}}", &clock_of(now_secs()))
        .replace("{{os}}", std::env::consts::OS)
        .replace("{{shell}}", &shell)
        .trim()
        .to_string()
}

/// `text` as a user turn: the current time on a line before it.
pub fn stamped(text: &str) -> String {
    format!("[{}]\n{text}", stamp_of(now_secs()))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64
}

/// Unix seconds -> "10:51 UTC".
fn clock_of(secs: i64) -> String {
    let t = secs.rem_euclid(86_400);
    format!("{:02}:{:02} UTC", t / 3600, t % 3600 / 60)
}

/// Unix seconds -> "Wed 2026-12-09 10:51 UTC".
pub fn stamp_of(secs: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let day = DAYS[secs.div_euclid(86_400).rem_euclid(7) as usize];
    let t = secs.rem_euclid(86_400);
    format!(
        "{day} {} {:02}:{:02} UTC",
        date_of(secs),
        t / 3600,
        t % 3600 / 60
    )
}

/// Now, to the second: "Thu 2026-12-24 13:18:05 UTC". In the loop's cycle
/// header and on background results, where a model that counts minutes
/// from its own replies would otherwise drift.
pub fn now_to_the_second() -> String {
    let secs = now_secs();
    let s = stamp_of(secs);
    let sec = secs.rem_euclid(60);
    s.replacen(" UTC", &format!(":{sec:02} UTC"), 1)
}

fn today() -> String {
    date_of(now_secs())
}

/// Unix seconds -> "YYYY-MM-DD" (UTC), Howard Hinnant's civil-from-days.
pub fn date_of(secs: i64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let project = t.path().join("proj");
        let config = t.path().join("cfg");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(config.join("chatus")).unwrap();
        (t, project, config)
    }

    #[test]
    fn none_when_no_files() {
        let (_t, project, config) = dirs();
        assert!(load(&project, &config).is_none());
    }

    #[test]
    fn project_overrides_config() {
        let (_t, project, config) = dirs();
        let global = config.join("chatus").join(FILE_NAME);
        std::fs::write(&global, "global {{os}}").unwrap();
        let l = load(&project, &config).unwrap();
        assert_eq!(l.text, format!("global {}", std::env::consts::OS));
        assert_eq!(l.path, global);

        std::fs::write(project.join(FILE_NAME), "project in {{cwd}}\n").unwrap();
        let l = load(&project, &config).unwrap();
        assert_eq!(l.text, format!("project in {}", project.display()));
        assert_eq!(l.path, project.join(FILE_NAME));
    }

    #[test]
    fn empty_file_is_skipped() {
        let (_t, project, config) = dirs();
        std::fs::write(project.join(FILE_NAME), "  \n").unwrap();
        assert!(load(&project, &config).is_none());
        std::fs::write(config.join("chatus").join(FILE_NAME), "g").unwrap();
        assert_eq!(load(&project, &config).unwrap().text, "g");
    }

    #[test]
    fn now_to_the_second_has_seconds() {
        let s = now_to_the_second();
        // "Thu 2026-12-24 13:18:05 UTC"
        assert_eq!(s.len(), 27, "{s}");
        assert!(s.ends_with(" UTC") && s.matches(':').count() == 2, "{s}");
    }

    #[test]
    fn stamps_and_time() {
        assert_eq!(stamp_of(0), "Thu 1970-01-01 00:00 UTC");
        assert_eq!(stamp_of(1_796_812_260), "Wed 2026-12-09 10:31 UTC");
        let s = stamped("hi");
        assert!(s.starts_with('[') && s.ends_with(" UTC]\nhi"), "{s}");
        let r = render("at {{date}} {{time}}", Path::new("/p"));
        assert!(
            r.len() == "at 2026-12-09 10:31 UTC".len() && r.ends_with(" UTC"),
            "{r}"
        );
    }

    #[test]
    fn known_dates() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(951_782_400), "2000-02-29");
        assert_eq!(date_of(1_795_812_278), "2026-11-27");
    }

    #[test]
    fn date_format() {
        let d = today();
        assert_eq!(d.len(), 10);
        assert!(d.starts_with("20"));
        assert_eq!(&d[4..5], "-");
    }
}
