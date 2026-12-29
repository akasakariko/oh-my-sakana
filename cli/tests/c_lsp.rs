//! macOS CI already builds the headless CLI with Xcode's clangd installed.
//! Exercise that actual executable without requiring an optional package in
//! the normal Linux/Windows build or changing any workflow permissions.
#![cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn real_clangd_returns_new_and_cleared_c_diagnostics_to_the_model() {
    // Prefer a normally installed Apple CLT clangd when available. Do not
    // change the runner's toolchain ownership or select a developer SDK to
    // obtain a green sandbox test.
    let clt = Path::new("/Library/Developer/CommandLineTools/usr/bin/clangd");
    let clangd = if clt.is_file() {
        clt.to_owned()
    } else {
        let discover = Command::new("/usr/bin/xcrun")
            .args(["--find", "clangd"])
            .output()
            .unwrap();
        if !discover.status.success() && std::env::var_os("CI").is_none() {
            return; // clangd is optional on ordinary developer computers.
        }
        assert!(
            discover.status.success(),
            "the macOS CI Xcode installation must provide clangd"
        );
        PathBuf::from(String::from_utf8(discover.stdout).unwrap().trim())
    };
    let clangd = clangd.canonicalize().unwrap();
    // Metadata-only evidence on failure distinguishes unsupported install
    // permissions from the sandbox launch or compiler protocol itself.
    let first_untrusted_ancestor = clangd
        .ancestors()
        .find(|p| !std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lsp_smoke.py");
    let output = Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(&clangd)
        .arg("--default-discovery")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "installed clangd: {}; first untrusted executable path/ancestor: {first_untrusted_ancestor:?}; {}",
        clangd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}
