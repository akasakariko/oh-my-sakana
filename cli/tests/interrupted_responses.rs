//! Replay a cancelled Responses stream through a real fullscreen CLI and session resume.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn escape_mid_arguments_leaves_replayable_history() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/interrupted_responses.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("launch interrupted Responses PTY fixture");
    assert!(status.success(), "interrupted Responses PTY: {status}");
}
