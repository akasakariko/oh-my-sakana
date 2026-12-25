//! End-to-end native terminal behavior; the fixture runs Cargo's actual OMS
//! executable and creates its own PTYs, session homes, and loopback provider.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fullscreen_default_and_classic_opt_out_in_native_ptys() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fullscreen.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the isolated fullscreen PTY fixture (Python 3 is required)");
    assert!(status.success(), "fullscreen PTY fixture: {status}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fullscreen_mouse_selection_copies_logical_text_on_release() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mouse_selection.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the isolated mouse-selection PTY fixture");
    assert!(status.success(), "mouse-selection PTY fixture: {status}");
}
