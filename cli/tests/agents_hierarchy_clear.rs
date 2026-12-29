//! Preserve explicitly approved checkout guidance across a fullscreen /clear.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fullscreen_clear_keeps_approved_checkout_instructions() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agents_hierarchy_clear.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start isolated instruction hierarchy fixture");
    assert!(
        status.success(),
        "fullscreen instruction hierarchy: {status}"
    );
}
