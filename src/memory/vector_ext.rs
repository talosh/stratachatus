//! Locating and loading the `sqlite-vector-rs` extension library.
//!
//! `sqlite_vector_rs::register()` loads a companion shared library
//! (`libsqlite_vector_rs.so` / `.dylib` / `sqlite_vector_rs.dll`) and only looks
//! for it via `SQLITE_VECTOR_RS_LIB`, next to the executable under its *plain*
//! name, or in `./target/{debug,release}/`. Cargo never puts a dependency's
//! cdylib in any of those places: it only leaves the hashed
//! `target/<profile>/deps/libsqlite_vector_rs-<hash>.so`. So memory could not
//! open in a normal build, and every test touching the vector table failed.
//!
//! This module searches those places *plus* the hashed Cargo artifacts and an
//! install location, then loads the library on the given connection.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

/// Env var honoured first (same name the upstream crate uses).
pub const ENV_VAR: &str = "SQLITE_VECTOR_RS_LIB";

/// The library's init symbol. Passed explicitly because SQLite otherwise derives
/// it from the file name, and Cargo's hashed name (`libsqlite_vector_rs-05ef41…`)
/// yields a wrong one (`sqlite3_sqlitevectorrsefec_init`: the hash's letters leak in).
const ENTRY_POINT: &str = "sqlite3_sqlitevectorrs_init";

fn stem() -> &'static str {
    if cfg!(target_os = "windows") {
        "sqlite_vector_rs"
    } else {
        "libsqlite_vector_rs"
    }
}

fn ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    }
}

/// `<dir>/<stem>.<ext>` if it exists.
fn plain_in(dir: &Path) -> Option<PathBuf> {
    let p = dir.join(format!("{}.{}", stem(), ext()));
    p.is_file().then_some(p)
}

/// Newest `<dir>/<stem>-<hash>.<ext>` (Cargo's per-build artifact names).
fn hashed_in(dir: &Path) -> Option<PathBuf> {
    let prefix = format!("{}-", stem());
    let suffix = format!(".{}", ext());
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(&prefix) && n.ends_with(&suffix)
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, p)| p)
}

/// Directories searched relative to the running executable, in order.
fn candidate_dirs(exe_dir: &Path) -> Vec<PathBuf> {
    vec![
        // installed next to the binary, or `cargo test` (test binaries live in deps/)
        exe_dir.to_path_buf(),
        // binary run from target/<profile>/: the artifact is in target/<profile>/deps/
        exe_dir.join("deps"),
        // <prefix>/bin/llama-chat + <prefix>/lib/llama-chat/
        exe_dir.join("../lib/llama-chat"),
    ]
}

/// Find the extension library. `None` if nothing usable exists.
pub fn locate() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(ENV_VAR) {
        let p = PathBuf::from(&v);
        if p.is_file() {
            return Some(p);
        }
        let with_ext = PathBuf::from(format!("{}.{}", p.to_string_lossy(), ext()));
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    let exe = std::env::current_exe().ok()?;
    // follow a symlinked binary (e.g. ~/.local/bin/llama-chat -> target/release/)
    let exe = exe.canonicalize().unwrap_or(exe);
    let exe_dir = exe.parent()?;
    locate_from(exe_dir)
}

/// Search order below `exe_dir` (split out for tests).
pub fn locate_from(exe_dir: &Path) -> Option<PathBuf> {
    let dirs = candidate_dirs(exe_dir);
    dirs.iter()
        .find_map(|d| plain_in(d))
        .or_else(|| dirs.iter().find_map(|d| hashed_in(d)))
}

/// Load the vector extension into `conn` (replacement for
/// `sqlite_vector_rs::register`, with the wider search above).
pub fn register(conn: &Connection) -> Result<(), rusqlite::Error> {
    let path = locate().ok_or_else(|| {
        rusqlite::Error::ModuleError(format!(
            "could not find the sqlite-vector-rs extension ({}*.{}): build the project, \
             install it next to the binary or in ../lib/llama-chat/, or set {ENV_VAR}",
            stem(),
            ext()
        ))
    })?;
    // SAFETY: loading a trusted, locally built SQLite extension; extension
    // loading is switched off again right after, whatever the outcome.
    unsafe {
        conn.load_extension_enable()?;
    }
    let result = unsafe { conn.load_extension(&path, Some(ENTRY_POINT)) };
    let _ = conn.load_extension_disable();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }

    #[test]
    fn finds_plain_name_next_to_exe_first() {
        let d = tempfile::tempdir().unwrap();
        let plain = d.path().join(format!("{}.{}", stem(), ext()));
        touch(&plain);
        touch(&d.path().join(format!("deps/{}-abc.{}", stem(), ext())));
        assert_eq!(locate_from(d.path()), Some(plain));
    }

    #[test]
    fn falls_back_to_hashed_cargo_artifact_in_deps() {
        let d = tempfile::tempdir().unwrap();
        let hashed = d.path().join(format!("deps/{}-0123abcd.{}", stem(), ext()));
        touch(&hashed);
        assert_eq!(locate_from(d.path()), Some(hashed));
    }

    #[test]
    fn finds_install_layout() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let lib = d
            .path()
            .join(format!("lib/llama-chat/{}.{}", stem(), ext()));
        touch(&lib);
        assert!(locate_from(&bin).is_some_and(|p| p.ends_with(lib.file_name().unwrap())));
    }

    #[test]
    fn nothing_found_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(locate_from(d.path()), None);
    }

    #[test]
    fn real_extension_loads_in_this_build() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).expect("the build's own sqlite-vector-rs artifact must be found");
        conn.execute_batch(
            "CREATE VIRTUAL TABLE t USING vector(dim=3, type=float4, metric=cosine);",
        )
        .unwrap();
    }
}
