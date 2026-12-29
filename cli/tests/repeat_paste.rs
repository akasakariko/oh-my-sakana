//! Drive bracketed paste through the native fullscreen CLI with a loopback provider.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn repeat_paste_expands_in_place_during_active_turn() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/repeat_paste.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the fullscreen repeat-paste fixture");
    assert!(
        status.success(),
        "fullscreen repeat-paste fixture: {status}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn inferred_chunks_and_intervening_edits_preserve_all_copies() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/repeat_paste_sources.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the fullscreen paste-source fixture");
    assert!(
        status.success(),
        "fullscreen paste-source fixture: {status}"
    );
}
