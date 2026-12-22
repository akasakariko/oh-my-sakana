//! Exercise the pinned Google Cloud entry point without using cloud credentials.
#[cfg(all(unix, not(feature = "keychain")))]
#[test]
fn vertex_express_native_tool_round_and_credential_isolation() {
    let home = tempfile::tempdir().expect("temporary fixture home");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vertex_express.py");
    let status = std::process::Command::new("python3")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("Vertex Express fixture requires Python 3 and openssl");
    assert!(status.success(), "Vertex Express CLI fixture failed");
}
