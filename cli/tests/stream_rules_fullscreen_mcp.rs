//! Real fullscreen consent and stream correction, including the next human turn.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "stream_rules_support/mod.rs"]
mod stream_rules_support;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[cfg_attr(
    feature = "keychain",
    ignore = "requires an isolated files or memory credential backend"
)]
fn fullscreen_preserves_mcp_decisions_across_a_stream_correction() {
    let files_backend = stream_rules_support::confirmed_files_backend_flag();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/stream_rules_fullscreen_mcp.py");
    // MCP admission rejects profiles under shared tmp. Create only a new
    // private directory under HOME; Python and OMS both get synthetic homes.
    let home = tempfile::Builder::new()
        .prefix(".oms-fullscreen-rule-")
        .tempdir_in(std::env::var_os("HOME").expect("private parent for an MCP profile"))
        .expect("private fixture home outside shared tmp");
    let mut python = std::process::Command::new("python3");
    python.env_clear().env("HOME", home.path()).env(
        "PATH",
        std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
    );
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        python.env("LLVM_PROFILE_FILE", profile);
    }
    let status = python
        .args(["-E", "-s", "-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .arg(files_backend)
        .status()
        .expect("start the isolated fullscreen MCP stream-rule fixture");
    assert!(
        status.success(),
        "fullscreen MCP stream-rule fixture: {status}"
    );
}
