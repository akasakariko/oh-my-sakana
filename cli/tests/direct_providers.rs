//! Exercise both shipped entry points, including a fresh process reopening the
//! selected model. The loopback fixture never forwards network requests.
// An external caller can retain a built-in default after dropping the registry
// value. This deliberately checks the public signature rather than one value.
const _: fn(&sakanacode_core::providers::Provider) -> Option<&'static str> =
    sakanacode_core::providers::Provider::preset_default_model;

// A developer's real system keychain is outside this temporary HOME. The
// ordinary Linux/macOS CI configurations use isolated file-backed storage.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    not(feature = "keychain")
))]
#[test]
fn direct_api_providers_cli() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/direct_providers.py");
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
        .expect("direct-provider fixture requires Python 3 and openssl");
    assert!(
        status.success(),
        "Direct API CLI integration fixture failed"
    );
}
