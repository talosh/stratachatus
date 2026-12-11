//! chatus used to be called llama-chat. Move its folders to the new names at
//! startup, never over something that is already there.

use std::path::{Path, PathBuf};

/// The user-wide and project folders that may still carry the old name.
fn candidates(project: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut v: Vec<_> = [dirs::config_dir(), dirs::cache_dir(), dirs::state_dir()]
        .into_iter()
        .flatten()
        .map(|d| (d.join("llama-chat"), d.join("chatus")))
        .collect();
    v.push((project.join(".llama-chat"), project.join(".chatus")));
    v
}

/// Move `old` to `new` if only `old` exists. Returns what happened, to show.
fn move_dir(old: &Path, new: &Path) -> Option<String> {
    // symlink_metadata: a dangling link at `new` counts as taken
    if !old.is_dir() || new.symlink_metadata().is_ok() {
        return None;
    }
    Some(match std::fs::rename(old, new) {
        Ok(()) => format!("Moved {} to {}", old.display(), new.display()),
        Err(e) => format!("Could not move {} to {}: {e}", old.display(), new.display()),
    })
}

pub fn run(project: &Path) -> Vec<String> {
    candidates(project)
        .iter()
        .filter_map(|(old, new)| move_dir(old, new))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_only_into_a_free_name() {
        let d = tempfile::tempdir().unwrap();
        let (old, new) = (d.path().join(".llama-chat"), d.path().join(".chatus"));
        assert_eq!(move_dir(&old, &new), None);

        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("memory.db"), "old").unwrap();
        assert!(move_dir(&old, &new).unwrap().starts_with("Moved "));
        assert!(!old.exists());
        assert_eq!(
            std::fs::read_to_string(new.join("memory.db")).unwrap(),
            "old"
        );

        // both there: leave both alone
        std::fs::create_dir(&old).unwrap();
        assert_eq!(move_dir(&old, &new), None);
        assert!(old.exists() && new.join("memory.db").exists());
    }
}
