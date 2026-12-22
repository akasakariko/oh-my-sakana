//! Bedrock Responses API integration using fresh local state and synthetic credentials.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    not(feature = "keychain")
))]
#[test]
fn bedrock_region_login_tools_and_resume() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bedrock_provider.py");
    let home = tempfile::tempdir().expect("temporary fixture home");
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
        .expect("native-provider fixture requires Python 3 and openssl");
    assert!(status.success(), "Bedrock CLI integration fixture failed");
}
