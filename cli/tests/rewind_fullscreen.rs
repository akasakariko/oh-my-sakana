//! Exercise conversation-only rewind through the real fullscreen CLI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fullscreen_rewind_preserves_original_and_forks_selected_prefix() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rewind_fullscreen.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the isolated fullscreen rewind PTY fixture");
    assert!(status.success(), "fullscreen rewind PTY fixture: {status}");
}
