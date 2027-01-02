//! Drive opt-in stream rules through the shipped CLI and loopback SSE providers.
#[cfg(unix)]
#[path = "stream_rules_support/mod.rs"]
mod stream_rules_support;

#[cfg(unix)]
#[test]
#[cfg_attr(
    feature = "keychain",
    ignore = "requires an isolated files or memory credential backend"
)]
fn bounded_visible_stream_rules() {
    let files_backend = stream_rules_support::confirmed_files_backend_flag();
    let mut command = std::process::Command::new("python3");
    command
        .args(["-B", "-u"])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stream_rules.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(files_backend);

    let status = command
        .status()
        .expect("start the isolated stream rule fixture");
    assert!(status.success(), "stream rule fixture: {status}");
}
