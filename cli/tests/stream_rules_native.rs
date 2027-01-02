//! Native tool-loop history, correction budget and same/cross-entry-point cold resume.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "stream_rules_support/mod.rs"]
mod stream_rules_support;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[cfg_attr(
    feature = "keychain",
    ignore = "requires an isolated files or memory credential backend"
)]
fn native_stream_rules_keep_real_turn_boundaries() {
    let files_backend = stream_rules_support::confirmed_files_backend_flag();
    let home = tempfile::tempdir().expect("isolated fixture home");
    let status = std::process::Command::new("python3")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .arg("-B")
        .arg("-u")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stream_rules_native.py"))
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(files_backend)
        .arg("-v")
        .status()
        .expect("native stream-rule fixture requires Python 3 and openssl");
    assert!(status.success(), "native stream-rule fixture: {status}");
}
