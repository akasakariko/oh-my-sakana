//! Exercise the actual mode shortcut on the native, confined terminal path.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cycle_available_modes_in_real_terminals() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mode_cycle.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the mode-cycle PTY fixture");
    assert!(status.success(), "mode-cycle PTY fixture: {status}");
}
