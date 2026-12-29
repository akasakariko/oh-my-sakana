//! Confirm ordinary Git staging behavior through the shipped fullscreen CLI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn local_records_stay_out_of_the_index() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/session_gitignore.py");
    let status = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("run the fullscreen Git staging fixture");
    assert!(status.success(), "workspace Git staging check: {status}");
}
