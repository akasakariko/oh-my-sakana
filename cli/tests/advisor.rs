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

/// Do not let workspace-write or explicit Full Access stand in for Linux's
/// direct read-only confinement.
#[cfg(target_os = "linux")]
#[test]
fn ordinary_advisor_read_only_uses_verified_child_exits() {
    linux_literal_file_checks("--linux-read-only");
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_advisor_explicit_full_access_uses_verified_child_exits() {
    linux_literal_file_checks("--linux-full-access");
}

#[cfg(target_os = "linux")]
fn linux_literal_file_checks(scope: &str) {
    let result = std::process::Command::new("python3")
        .args(["-B", "-u"])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/advisor_verification.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(scope)
        .status()
        .expect("run isolated literal file comparison");
    assert!(result.success(), "advisor verification {scope}: {result}");
}
