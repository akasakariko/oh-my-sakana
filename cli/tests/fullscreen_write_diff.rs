//! Native fullscreen write preview, isolated loopback and temporary files only.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn write_preview_is_local_to_the_interactive_ui() {
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fullscreen_write_diff.py"
        ))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the fullscreen write diff fixture");
    assert!(status.success(), "fullscreen write preview PTY: {status}");
}
