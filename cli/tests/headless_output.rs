//! Exercise the shipped process with an isolated loopback provider, including SIGINT.
#[cfg(all(unix, not(feature = "keychain")))]
#[test]
fn headless_output_contract() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/headless_output.py");
    let probe_root = tempfile::tempdir().expect("temporary workspace");
    let policy = sakanacode_core::policy::Policy::workspace_write([probe_root.path().to_owned()])
        .allow_network(false);
    let expected = sakanacode_core::sandbox::warning(&policy)
        .map(|w| w.to_string())
        .unwrap_or_default();
    let status = std::process::Command::new("python3")
        .env("OMS_FIXTURE_SANDBOX_WARNING", expected)
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the headless output fixture");
    assert!(status.success(), "headless output contract: {status}");
}
