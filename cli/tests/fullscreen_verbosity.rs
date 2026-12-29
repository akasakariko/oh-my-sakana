//! Drive the actual compositor and loopback provider, not a model of the UI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn change_tool_detail_during_a_fullscreen_turn() {
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fullscreen_verbosity.py"
        ))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the fullscreen verbosity PTY fixture");
    assert!(status.success(), "fullscreen verbosity PTY: {status}");
}
