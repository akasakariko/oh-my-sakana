//! Exercise both shipped entry points, including a fresh process reopening the
//! selected model. The loopback fixture never forwards network requests.
// A developer's real system keychain is outside this temporary HOME. The
// ordinary Linux/macOS CI configurations use isolated file-backed storage.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    not(feature = "keychain")
))]
#[test]
fn anthropic_messages_login_tools_and_resume() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/anthropic_provider.py");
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
    assert!(status.success(), "Anthropic CLI integration fixture failed");
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    not(feature = "keychain")
))]
#[test]
fn anthropic_shell_history_without_build_certification_or_replay() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/anthropic_shell_history.py");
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
        .expect("native shell history fixture requires Python 3 and openssl");
    assert!(status.success(), "Anthropic shell history fixture failed");
}
