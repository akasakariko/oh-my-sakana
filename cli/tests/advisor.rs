//! The ordinary fullscreen review entry point, without external inference.
#[cfg(unix)]
#[test]
fn ordinary_session_advisor() {
    let result = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/advisor.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start isolated advisor fixture");
    assert!(result.success(), "advisor fixture: {result}");
}
