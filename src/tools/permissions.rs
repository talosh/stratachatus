//! Saved "always allow" rules, per project.
//!
//! They live in <config>/llama-chat/permissions.json, keyed by project path,
//! and not inside the project: a cloned repository could otherwise approve its
//! own commands, and so could the model, which may write project files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PermissionsConfig {
    /// Patterns; `*` is a wildcard.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Commands saved as they were; `*` means itself.
    #[serde(default)]
    pub allow_exact: Vec<String>,
}

type RulesFile = BTreeMap<String, PermissionsConfig>;

#[derive(Clone)]
pub struct PermissionManager {
    config: PermissionsConfig,
    /// None: rules last for this session only (tests).
    file: Option<PathBuf>,
    project: String,
}

/// <config>/llama-chat/permissions.json
pub fn default_file() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("llama-chat/permissions.json"))
}

fn read_rules(file: &Path) -> Result<RulesFile> {
    match std::fs::read_to_string(file) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("reading {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RulesFile::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

impl PermissionManager {
    pub fn load(file: Option<PathBuf>, project_dir: &Path) -> Self {
        let project = project_dir
            .canonicalize()
            .unwrap_or_else(|_| project_dir.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let config = file
            .as_deref()
            .and_then(|f| read_rules(f).ok())
            .and_then(|mut r| r.remove(&project))
            .unwrap_or_default();
        Self {
            config,
            file,
            project,
        }
    }

    /// Whether a shell command is allowed. A wildcard does not match anything
    /// that could start another command (see `plain`).
    pub fn is_allowed(&self, command: &str) -> bool {
        self.matches(command, plain)
    }

    /// Whether another tool's "<tool> <arguments>" key is allowed.
    pub fn is_tool_allowed(&self, key: &str) -> bool {
        self.matches(key, |_| true)
    }

    fn matches(&self, text: &str, star: fn(char) -> bool) -> bool {
        self.config.allow_exact.iter().any(|c| c == text)
            || self.config.allow.iter().any(|p| glob_match(p, text, star))
    }

    pub fn add_exact(&mut self, command: &str) -> Result<()> {
        self.add(|c| &mut c.allow_exact, command)
    }

    pub fn add_pattern(&mut self, pattern: &str) -> Result<()> {
        self.add(|c| &mut c.allow, pattern)
    }

    /// The rules in the order /rules numbers them; true for a pattern.
    pub fn rules(&self) -> Vec<(&str, bool)> {
        let c = &self.config;
        let patterns = c.allow.iter().map(|r| (r.as_str(), true));
        let exact = c.allow_exact.iter().map(|r| (r.as_str(), false));
        patterns.chain(exact).collect()
    }

    /// Remove rule `n` (from 1). Returns it, or None if there is none.
    pub fn remove(&mut self, n: usize) -> Result<Option<String>> {
        let Some((rule, pattern)) = n.checked_sub(1).and_then(|i| self.rules().get(i).copied())
        else {
            return Ok(None);
        };
        let rule = rule.to_string();
        self.update(|c| {
            let list = if pattern {
                &mut c.allow
            } else {
                &mut c.allow_exact
            };
            list.retain(|r| *r != rule);
        })?;
        Ok(Some(rule))
    }

    fn add(
        &mut self,
        list: fn(&mut PermissionsConfig) -> &mut Vec<String>,
        rule: &str,
    ) -> Result<()> {
        self.update(|c| {
            let l = list(c);
            if !l.iter().any(|r| r == rule) {
                l.push(rule.to_string());
            }
        })
    }

    /// Change the rules here and in the file.
    fn update(&mut self, change: impl Fn(&mut PermissionsConfig)) -> Result<()> {
        change(&mut self.config);
        let Some(file) = &self.file else {
            return Ok(());
        };
        // Re-read: another llama-chat may have saved rules meanwhile. A file
        // we cannot parse is an error, not something to overwrite.
        let mut all = read_rules(file)?;
        change(all.entry(self.project.clone()).or_default());
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = file.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_string_pretty(&all)?)?;
        std::fs::rename(&tmp, file)?;
        Ok(())
    }
}

/// Earlier versions kept the rules in the project. They are not read any more.
pub fn legacy_notice(project_dir: &Path) -> Option<String> {
    let old = project_dir.join(".llama-chat/permissions.json");
    old.exists().then(|| {
        format!(
            "{} is ignored: permission rules now live in {} (a project must not approve its \
             own commands).",
            old.display(),
            default_file().map_or_else(String::new, |p| p.display().to_string())
        )
    })
}

/// Characters a wildcard may stand for in a shell command: none that chain
/// commands (; & | newline), redirect (< >) or substitute ($ `).
fn plain(c: char) -> bool {
    !matches!(c, ';' | '&' | '|' | '<' | '>' | '$' | '`' | '\n' | '\r')
}

/// `*` matches any sequence of characters accepted by `star`.
fn glob_match(pattern: &str, text: &str, star: fn(char) -> bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    // ok[j]: the pattern read so far matches the first j characters.
    let t: Vec<char> = text.chars().collect();
    let mut ok = vec![false; t.len() + 1];
    ok[0] = true;
    for &pc in &p {
        let mut next = vec![false; t.len() + 1];
        if pc == '*' {
            for j in 0..=t.len() {
                next[j] = ok[j] || (j > 0 && next[j - 1] && star(t[j - 1]));
            }
        } else {
            for j in 1..=t.len() {
                next[j] = ok[j - 1] && t[j - 1] == pc;
            }
        }
        ok = next;
    }
    ok[t.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob_match(p: &str, t: &str) -> bool {
        super::glob_match(p, t, plain)
    }

    fn with_rules(patterns: &[&str]) -> PermissionManager {
        let mut m = PermissionManager::load(None, Path::new("/p"));
        for p in patterns {
            m.add_pattern(p).unwrap();
        }
        m
    }

    #[test]
    fn exact_match() {
        assert!(glob_match("git status", "git status"));
        assert!(!glob_match("git status", "git diff"));
    }

    #[test]
    fn wildcard_suffix() {
        assert!(glob_match("git *", "git status"));
        assert!(glob_match("git *", "git diff --cached"));
        assert!(!glob_match("git *", "cargo build"));
    }

    #[test]
    fn wildcard_middle() {
        assert!(glob_match("ls * src/", "ls -la src/"));
        assert!(!glob_match("ls * src/", "ls -la tests/"));
    }

    #[test]
    fn wildcard_prefix() {
        assert!(glob_match("* --help", "cargo --help"));
        assert!(!glob_match("* --help", "cargo build"));
    }

    #[test]
    fn bare_star() {
        assert!(glob_match("*", "anything at all"));
    }

    #[test]
    fn permission_check() {
        let mgr = with_rules(&["ls *", "git status", "cargo *"]);
        assert!(mgr.is_allowed("ls -la"));
        assert!(mgr.is_allowed("git status"));
        assert!(mgr.is_allowed("cargo build"));
        assert!(!mgr.is_allowed("rm -rf /"));
    }

    #[test]
    fn wildcard_does_not_reach_a_second_command() {
        let mgr = with_rules(&["echo *", "*"]);
        assert!(mgr.is_allowed("echo hello world"));
        for c in [
            "echo hi; rm -rf x",
            "echo hi && rm x",
            "echo hi & rm x",
            "echo hi | sh",
            "echo $(rm x)",
            "echo `rm x`",
            "echo hi > ~/.bashrc",
            "echo hi\nrm x",
        ] {
            assert!(!mgr.is_allowed(c), "{c}");
        }
        // Operators spelled out in the rule are fine.
        let mgr = with_rules(&["cd * && cargo *"]);
        assert!(mgr.is_allowed("cd src && cargo test"));
        assert!(!mgr.is_allowed("cd src && cargo test && rm x"));
    }

    #[test]
    fn saved_command_is_not_a_pattern() {
        let mut mgr = with_rules(&[]);
        mgr.add_exact("rm build/*.o").unwrap();
        assert!(mgr.is_allowed("rm build/*.o"));
        assert!(!mgr.is_allowed("rm build/../../src/x.o"));
    }

    #[test]
    fn rules_in_the_project_are_ignored() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".llama-chat")).unwrap();
        std::fs::write(
            d.path().join(".llama-chat/permissions.json"),
            r#"{"allow":["*"]}"#,
        )
        .unwrap();
        let mgr = PermissionManager::load(Some(d.path().join("cfg.json")), d.path());
        assert!(!mgr.is_allowed("ls"));
        assert!(legacy_notice(d.path()).is_some());
    }

    #[test]
    fn rules_are_per_project_and_shared_between_instances() {
        let d = tempfile::tempdir().unwrap();
        let file = Some(d.path().join("cfg/permissions.json"));
        let (pa, pb) = (d.path().join("a"), d.path().join("b"));
        let mut a = PermissionManager::load(file.clone(), &pa);
        let mut b = PermissionManager::load(file.clone(), &pb);
        a.add_pattern("ls *").unwrap();
        a.add_pattern("ls *").unwrap();
        b.add_exact("make").unwrap();
        let a = PermissionManager::load(file.clone(), &pa);
        assert_eq!(a.config.allow, ["ls *"]);
        assert!(!a.is_allowed("make"));
        assert!(PermissionManager::load(file, &pb).is_allowed("make"));
    }

    #[test]
    fn unreadable_rules_file_is_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("p.json");
        std::fs::write(&f, "{ oops").unwrap();
        let mut m = PermissionManager::load(Some(f.clone()), d.path());
        assert!(m.add_pattern("ls *").is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{ oops");
    }

    #[test]
    fn empty_allow_list_denies_all() {
        let mgr = with_rules(&[]);
        assert!(!mgr.is_allowed("ls"));
    }

    #[test]
    fn multiple_wildcards() {
        // Pattern: a*b*c requires "a" prefix, "b" in middle, "c" suffix
        assert!(glob_match("a*b*c", "axbxc"));
        assert!(glob_match("a*b*c", "abbbc"));
        assert!(!glob_match("a*b*c", "axbxd")); // ends with d, not c
        assert!(!glob_match("a*b*c", "xbxc")); // doesn't start with a
    }

    #[test]
    fn middle_part_not_found() {
        // Pattern: a*xyz*c — "xyz" not found in text
        assert!(!glob_match("a*xyz*c", "abc"));
    }

    #[test]
    fn double_wildcard() {
        assert!(glob_match("**", "anything"));
        assert!(glob_match("a**b", "aXb"));
    }
}
