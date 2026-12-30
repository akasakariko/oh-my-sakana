//! Run the existing synthetic OpenRouter provider fixture on native macOS.
//! Linux already runs this fixture in its CLI smoke tests.
#[cfg(all(target_os = "macos", not(feature = "keychain")))]
#[test]
fn openrouter_login_search_tools_and_restart() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/openrouter_provider.py");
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
        .expect("OpenRouter CLI fixture requires Python 3 and openssl");
    assert!(
        status.success(),
        "OpenRouter CLI integration fixture failed"
    );
}
