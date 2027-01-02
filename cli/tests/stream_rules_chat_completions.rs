//! Exercise the indexed Chat Completions decoder through real foreground turns.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "stream_rules_support/mod.rs"]
mod stream_rules_support;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[cfg_attr(
    feature = "keychain",
    ignore = "requires an isolated files or memory credential backend"
)]
fn stream_rules_on_standard_and_glm_chat_completions() {
    let files_backend = stream_rules_support::confirmed_files_backend_flag();
    let home = tempfile::tempdir().expect("isolated fixture home");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/stream_rules_chat_completions.py");
    let status = std::process::Command::new("python3")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .args(["-B", "-u"])
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(files_backend)
        .status()
        .expect("Chat Completions fixture requires Python 3 and openssl");
    assert!(
        status.success(),
        "Chat Completions stream-rule fixture: {status}"
    );
}
