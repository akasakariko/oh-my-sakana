//! The host's supported archive primitive must work through the shipped TUI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn archive_and_restore_an_idle_session_through_the_tui() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/archive_sessions.py");
    let status = std::process::Command::new("python3")
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start isolated archive PTY fixture");
    assert!(status.success(), "archive fixture: {status}");
}
