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

#[cfg(unix)]
#[test]
fn ordinary_advisor_rejects_recursion_and_limits_actual_requests() {
    let result = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/advisor_limits.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start isolated advisor limits fixture");
    assert!(result.success(), "advisor limits fixture: {result}");
}

#[cfg(unix)]
#[test]
fn ordinary_advisor_uses_verified_child_exits() {
    let result = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/advisor_verification.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .args(match std::env::consts::OS {
            "linux" => &[][..],
            "macos" => &["--macos-product-gates"][..],
            _ => &["--unavailable-host-negative"][..],
        })
        .status()
        .expect("run isolated advisor verification fixture");
    assert!(result.success(), "advisor verification fixture: {result}");
}
