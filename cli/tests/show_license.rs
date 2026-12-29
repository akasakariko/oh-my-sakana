use std::path::Path;
use std::process::{Command, Output, Stdio};

const CROSSTERM_NOTICE: &str = include_str!("../third_party/crossterm-0.28.1/LICENSE");

fn show_license(home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oms"))
        .arg("show-license")
        .current_dir(home)
        .env_clear()
        .env("SAKANA_HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn show_license_includes_the_full_crossterm_notice() {
    let home = tempfile::tempdir().unwrap();
    let output = show_license(home.path());
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);

    let first_party = include_str!("../LICENSE");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(stdout.starts_with(first_party));
    assert!(stdout.contains("Copyright (c) 2019 Timon"));
    let complete_required_notices =
        format!("{first_party}\n\nCrossterm 0.28.1\n\n{CROSSTERM_NOTICE}");
    assert!(stdout.starts_with(&complete_required_notices));
    #[cfg(not(has_third_party_licenses))]
    assert_eq!(stdout.len(), complete_required_notices.len());
}

#[test]
fn show_license_bypasses_broken_configuration_and_does_not_log() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("providers.json"), "not JSON").unwrap();
    let output = show_license(home.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert!(std::str::from_utf8(&output.stdout)
        .unwrap()
        .contains(CROSSTERM_NOTICE));
    assert!(!home.path().join("cli-log.txt").exists());
}
