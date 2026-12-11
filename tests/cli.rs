use std::process::Command;

#[test]
fn version_flags_print_the_package_version() {
    let dir = tempfile::tempdir().unwrap();
    let expected = format!("chatus {}\n", env!("CARGO_PKG_VERSION"));

    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_chatus"))
            .arg(flag)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag}: {:?}", output.stderr);
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty());
    }
}
