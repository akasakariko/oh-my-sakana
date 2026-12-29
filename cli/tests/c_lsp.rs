//! macOS CI already builds the headless CLI with Xcode's clangd installed.
//! Exercise that actual executable without requiring an optional package in
//! the normal Linux/Windows build or changing any workflow permissions.
#![cfg(target_os = "macos")]
use std::path::Path;
use std::process::Command;

#[test]
fn real_clangd_returns_new_and_cleared_c_diagnostics_to_the_model() {
    let discover = Command::new("/usr/bin/xcrun")
        .args(["--find", "clangd"])
        .output()
        .unwrap();
    if !discover.status.success() && std::env::var_os("CI").is_none() {
        // clangd is an optional user program, not a build dependency.
        return;
    }
    assert!(
        discover.status.success(),
        "the macOS CI Xcode installation must provide clangd"
    );
    let clangd = String::from_utf8(discover.stdout).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lsp_smoke.py");
    let output = Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(clangd.trim())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
