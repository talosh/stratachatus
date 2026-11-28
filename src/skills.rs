//! Skills in the Agent Skills format: a folder `<name>/SKILL.md` (YAML
//! frontmatter with `name` and `description`, then instructions) plus any
//! scripts or reference files next to it. Flat `<name>.md` files (the older
//! llama-chat layout) are still read.
//!
//! Folders, lowest precedence first (a later one overrides the same name):
//!   ~/.agents/skills                 shared with other agent tools
//!   ~/.config/llama-chat/skills      all projects
//!   <project>/.llama-chat/skills     older location
//!   <project>/.claude/skills         written for Claude Code
//!   <project>/.agents/skills         this project
//!
//! The model sees a list of names, descriptions and paths (`prompt_section`)
//! and reads a SKILL.md with read_file when a task matches. The user runs one
//! with `/name`. Frontmatter `disable-model-invocation: true` keeps a skill
//! out of the model's list; `user-invocable: false` hides it from `/name`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const FILE_NAME: &str = "SKILL.md";
/// First line of the system message that lists skills (found again by it).
pub const SECTION_HEADER: &str = "# Skills";

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub content: String,
    /// The SKILL.md (or flat .md) file.
    pub path: PathBuf,
    pub model_invocable: bool,
    pub user_invocable: bool,
}

impl Skill {
    /// A skill with just a name, description and text (tests).
    #[cfg(test)]
    pub fn inline(name: &str, description: &str, content: &str) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            content: content.into(),
            path: PathBuf::new(),
            model_invocable: true,
            user_invocable: true,
        }
    }
}

/// The folders to search, lowest precedence first, without duplicates
/// (the project can be the home directory).
pub fn search_dirs(home: Option<&Path>, config_dir: &Path, project: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = home {
        dirs.push(h.join(".agents/skills"));
    }
    dirs.push(config_dir.join("llama-chat/skills"));
    dirs.push(project.join(".llama-chat/skills"));
    dirs.push(project.join(".claude/skills"));
    dirs.push(project.join(".agents/skills"));
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Skill files in one folder: `<name>/SKILL.md` and `<name>.md`.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let f = p.join(FILE_NAME);
                f.is_file().then_some(f)
            } else if p.extension().and_then(|e| e.to_str()) == Some("md") {
                Some(p)
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}

pub fn load_skills_from_dir(dir: &Path) -> Vec<Skill> {
    files_in(dir)
        .iter()
        .filter_map(|p| parse_skill_file(p).ok())
        .collect()
}

pub fn load_all(dirs: &[PathBuf]) -> HashMap<String, Skill> {
    let mut skills = HashMap::new();
    for d in dirs {
        for s in load_skills_from_dir(d) {
            skills.insert(s.name.clone(), s);
        }
    }
    skills
}

fn parse_skill_file(path: &Path) -> std::io::Result<Skill> {
    let raw = std::fs::read_to_string(path)?;
    let (frontmatter, content) = split_frontmatter(&raw);
    // A folder skill is named after its folder, a flat file after itself.
    let fallback = if path.file_name().and_then(|n| n.to_str()) == Some(FILE_NAME) {
        path.parent().and_then(|p| p.file_name())
    } else {
        path.file_stem()
    };
    let name = extract_field(&frontmatter, "name")
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| {
            fallback
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });
    let flag = |key: &str| extract_field(&frontmatter, key).map(|v| v == "true");
    Ok(Skill {
        name,
        description: extract_field(&frontmatter, "description").unwrap_or_default(),
        content: content.trim().to_string(),
        path: path.to_path_buf(),
        model_invocable: !flag("disable-model-invocation").unwrap_or(false),
        user_invocable: flag("user-invocable").unwrap_or(true),
    })
}

fn split_frontmatter(text: &str) -> (String, String) {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = text.strip_prefix("---") else {
        return (String::new(), text.to_string());
    };
    // The closing --- must be on a line of its own.
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if offset > 0 && line.trim_end() == "---" {
            return (
                rest[..offset].to_string(),
                rest[offset + line.len()..].to_string(),
            );
        }
        offset += line.len();
    }
    (String::new(), text.to_string())
}

/// A top-level frontmatter value: `key: value`, quoted or not, or a block
/// scalar (`key: >` / `key: |`) whose indented lines are joined.
fn extract_field(frontmatter: &str, field: &str) -> Option<String> {
    let mut lines = frontmatter.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix(&format!("{field}:")) else {
            continue;
        };
        let v = rest.trim();
        if v.starts_with('>') || v.starts_with('|') {
            let mut parts = Vec::new();
            while let Some(next) = lines.peek() {
                if !next.is_empty() && !next.starts_with(' ') && !next.starts_with('\t') {
                    break;
                }
                parts.push(next.trim().to_string());
                lines.next();
            }
            let sep = if v.starts_with('>') { " " } else { "\n" };
            return Some(
                parts
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(sep),
            );
        }
        let unquoted = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(v);
        return Some(unquoted.to_string());
    }
    None
}

/// What changed between two loads, by name.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    pub added: Vec<Skill>,
    pub changed: Vec<Skill>,
    pub removed: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

type Stamp = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

/// The loaded skills and the files they came from, reloaded when a file
/// changes.
pub struct SkillSet {
    pub dirs: Vec<PathBuf>,
    pub skills: HashMap<String, Skill>,
    stamp: Stamp,
}

impl SkillSet {
    pub fn load(dirs: Vec<PathBuf>) -> Self {
        let stamp = Self::stamp_of(&dirs);
        let skills = load_all(&dirs);
        Self {
            dirs,
            skills,
            stamp,
        }
    }

    #[cfg(test)]
    pub fn empty() -> Self {
        Self::load(Vec::new())
    }

    fn stamp_of(dirs: &[PathBuf]) -> Stamp {
        dirs.iter()
            .flat_map(|d| files_in(d))
            .map(|f| {
                let m = std::fs::metadata(&f).ok();
                let key = (
                    m.as_ref().and_then(|m| m.modified().ok()),
                    m.map(|m| m.len()).unwrap_or(0),
                );
                (f, key)
            })
            .collect()
    }

    /// Reload if any skill file appeared, changed or went away.
    pub fn reload_if_changed(&mut self) -> Changes {
        let stamp = Self::stamp_of(&self.dirs);
        if stamp == self.stamp {
            return Changes::default();
        }
        self.stamp = stamp;
        let new = load_all(&self.dirs);
        let mut c = Changes::default();
        for (name, s) in &new {
            match self.skills.get(name) {
                None => c.added.push(s.clone()),
                Some(old) if old != s => c.changed.push(s.clone()),
                _ => {}
            }
        }
        for name in self.skills.keys() {
            if !new.contains_key(name) {
                c.removed.push(name.clone());
            }
        }
        c.added.sort_by(|a, b| a.name.cmp(&b.name));
        c.changed.sort_by(|a, b| a.name.cmp(&b.name));
        c.removed.sort();
        self.skills = new;
        c
    }

    /// Model-invocable skills, by name.
    pub fn for_model(&self) -> Vec<&Skill> {
        let mut v: Vec<&Skill> = self.skills.values().filter(|s| s.model_invocable).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

/// How a path is shown to the model: relative inside the project, else
/// absolute (read_file takes both).
pub fn shown_path(path: &Path, project: &Path) -> String {
    path.strip_prefix(project)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

pub fn list_line(s: &Skill, project: &Path) -> String {
    let desc = if s.description.is_empty() {
        "(no description)"
    } else {
        s.description.as_str()
    };
    format!("- {}: {desc} ({})", s.name, shown_path(&s.path, project))
}

/// The system message listing skills for the model; `user_dir` is where
/// skills for all projects go.
pub fn prompt_section(set: &SkillSet, project: &Path, user_dir: &Path) -> String {
    let mut out = format!(
        "{SECTION_HEADER}\n\
         A skill is a folder with a SKILL.md of instructions for one kind of task, sometimes \
         with scripts or reference files next to it. When a task matches a skill's \
         description, read its SKILL.md with read_file first and follow it. Relative paths \
         below are from the project directory, {}, which is where commands run.\n\
         To add or change a skill, write <name>/SKILL.md (frontmatter `name` and \
         `description`, then the instructions) under .agents/skills/ for this project or \
         under {} for all projects. New and changed skills are announced.\n",
        project.display(),
        user_dir.display()
    );
    let skills = set.for_model();
    if skills.is_empty() {
        out.push_str("\nNo skills yet.");
    } else {
        out.push('\n');
        out.push_str(
            &skills
                .iter()
                .map(|s| list_line(s, project))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    out
}

/// A note for the model about skills that changed mid-session.
pub fn change_note(c: &Changes, project: &Path) -> Option<String> {
    let model = |v: &[Skill]| -> Vec<String> {
        v.iter()
            .filter(|s| s.model_invocable)
            .map(|s| list_line(s, project))
            .collect()
    };
    let mut parts = Vec::new();
    let added = model(&c.added);
    if !added.is_empty() {
        parts.push(format!("New:\n{}", added.join("\n")));
    }
    let changed = model(&c.changed);
    if !changed.is_empty() {
        parts.push(format!(
            "Changed (read SKILL.md again before using it):\n{}",
            changed.join("\n")
        ));
    }
    if !c.removed.is_empty() {
        parts.push(format!("Removed: {}", c.removed.join(", ")));
    }
    (!parts.is_empty()).then(|| format!("[Skills updated]\n{}", parts.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn frontmatter_fields() {
        let (fm, content) = split_frontmatter(
            "---\nname: review\ndescription: \"Review code\"\nnote: a---b\n---\n\nCheck it.",
        );
        assert_eq!(extract_field(&fm, "name").as_deref(), Some("review"));
        assert_eq!(
            extract_field(&fm, "description").as_deref(),
            Some("Review code")
        );
        assert_eq!(extract_field(&fm, "note").as_deref(), Some("a---b"));
        assert_eq!(extract_field(&fm, "missing"), None);
        assert_eq!(content.trim(), "Check it.");
        let (fm, _) =
            split_frontmatter("---\ndescription: >\n  Line one\n  line two.\nname: x\n---\n");
        assert_eq!(
            extract_field(&fm, "description").as_deref(),
            Some("Line one line two.")
        );
        assert_eq!(extract_field(&fm, "name").as_deref(), Some("x"));
        let (fm, content) = split_frontmatter("Just text.");
        assert!(fm.is_empty());
        assert_eq!(content, "Just text.");
    }

    #[test]
    fn folder_and_flat_skills() {
        let d = tempfile::tempdir().unwrap();
        write(
            &d.path().join("pdf/SKILL.md"),
            "---\ndescription: Work with PDFs\n---\nUse scripts/x.py",
        );
        write(&d.path().join("pdf/scripts/x.py"), "print(1)");
        write(&d.path().join("notes.md"), "Plain.");
        write(&d.path().join("empty/README.md"), "not a skill");
        write(
            &d.path().join("quiet/SKILL.md"),
            "---\nname: quiet\ndisable-model-invocation: true\n---\nx",
        );
        let skills = load_skills_from_dir(d.path());
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["notes", "pdf", "quiet"]);
        assert_eq!(skills[1].description, "Work with PDFs");
        assert_eq!(skills[1].content, "Use scripts/x.py");
        assert!(skills[1].path.ends_with("pdf/SKILL.md"));
        assert_eq!(skills[0].content, "Plain.");
        assert!(!skills[2].model_invocable && skills[2].user_invocable);
        assert!(load_skills_from_dir(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn precedence_and_dirs() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config");
        let dirs = search_dirs(Some(home.path()), &cfg, proj.path());
        assert_eq!(dirs.len(), 5);
        // Project == home: ~/.agents/skills is listed once.
        assert_eq!(search_dirs(Some(home.path()), &cfg, home.path()).len(), 4);
        write(
            &cfg.join("llama-chat/skills/review/SKILL.md"),
            "---\ndescription: global\n---\nG",
        );
        write(
            &proj.path().join(".claude/skills/review/SKILL.md"),
            "---\ndescription: claude\n---\nC",
        );
        write(
            &proj.path().join(".agents/skills/review/SKILL.md"),
            "---\ndescription: project\n---\nP",
        );
        let set = SkillSet::load(dirs);
        assert_eq!(set.skills["review"].description, "project");
        let section = prompt_section(&set, proj.path(), &cfg.join("llama-chat/skills"));
        assert!(section.starts_with(SECTION_HEADER));
        assert!(
            section.contains("- review: project (.agents/skills/review/SKILL.md)"),
            "{section}"
        );
        assert!(prompt_section(&SkillSet::empty(), proj.path(), &cfg).ends_with("No skills yet."));
    }

    #[test]
    fn reload_reports_changes() {
        let d = tempfile::tempdir().unwrap();
        write(&d.path().join("a/SKILL.md"), "---\ndescription: A\n---\na");
        write(&d.path().join("b/SKILL.md"), "---\ndescription: B\n---\nb");
        let mut set = SkillSet::load(vec![d.path().to_path_buf()]);
        assert!(set.reload_if_changed().is_empty());
        write(&d.path().join("c/SKILL.md"), "---\ndescription: C\n---\nc");
        write(
            &d.path().join("a/SKILL.md"),
            "---\ndescription: A, longer now\n---\na",
        );
        std::fs::remove_dir_all(d.path().join("b")).unwrap();
        let c = set.reload_if_changed();
        assert_eq!(c.added[0].name, "c");
        assert_eq!(c.changed[0].description, "A, longer now");
        assert_eq!(c.removed, ["b"]);
        let note = change_note(&c, d.path()).unwrap();
        assert!(note.contains("New:\n- c: C (c/SKILL.md)"), "{note}");
        assert!(note.contains("Removed: b"));
        assert!(set.reload_if_changed().is_empty());
    }
}
