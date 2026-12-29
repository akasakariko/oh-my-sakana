//! Pure resolution through the same public entry points as the CLI; no HTTP,
//! provider credentials, real account or inference needed.
use sakanacode_core::providers::{resolve_input, resolve_session_input};
use serde_json::json;

#[test]
fn explicit_provider_or_known_literal() {
    if std::env::var_os("OMS_PREFIX_FIXTURE_CHILD").is_some() {
        for prefix in [
            "xai",
            "mistral",
            "groq",
            "nvidia-nim",
            "azure-openai",
            "gemini",
            "vertex-express",
            "bedrock",
            "bedrock-us-east-1",
            "bedrock-us-west-2",
        ] {
            let reference = format!("{prefix}/unlisted");
            assert!(resolve_input(&reference).is_err(), "{reference}");
            assert!(
                resolve_session_input("gateway/old", &reference).is_err(),
                "{reference}"
            );
            let qualified = format!("gateway/{reference}");
            let (provider, wire) = resolve_input(&qualified).unwrap();
            assert_eq!(provider.id, "gateway");
            assert_eq!(wire, reference);
        }
        for reference in ["mistral/local-model", "other-vendor/ordinary"] {
            let (provider, wire) = resolve_input(reference).unwrap();
            assert_eq!(provider.id, "gateway");
            assert_eq!(wire, reference);
        }
        let (provider, wire) = resolve_session_input("gateway/old", "mistral/local-model").unwrap();
        assert_eq!(provider.id, "gateway");
        assert_eq!(wire, "mistral/local-model");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let config = json!({"providers": [{"id":"gateway", "base_url":"https://gateway.invalid/v1",
        "reasoning_efforts":[], "model_override":{"mistral/local-model":{}}}]});
    std::fs::write(home.path().join("providers.json"), config.to_string()).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("HOME", home.path())
        .env("SAKANA_HOME", home.path())
        .env("OMS_PREFIX_FIXTURE_CHILD", "1")
        .args([
            "--exact",
            "explicit_provider_or_known_literal",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn a_legacy_custom_key_collision_affects_only_its_own_row() {
    use sakanacode_core::providers::{active, api_login_choices, configured};
    if std::env::var_os("OMS_MIGRATION_FIXTURE_CHILD").is_some() {
        let rows = configured();
        assert_eq!(
            rows.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["legacy", "working", "xai"]
        );
        assert_eq!(active().id, "legacy");
        let message = resolve_input("legacy/model").unwrap_err().to_string();
        assert!(message.contains("XAI_API_KEY") && message.contains("distinct endpoint-specific"));
        assert!(resolve_input("unqualified").is_err());
        assert!(
            rows[0].base_url.is_empty()
                && rows[0].api_key().is_none()
                && rows[0].api_key_from_env().is_none()
        );
        assert!(rows[0].login_endpoint().is_err());
        assert!(api_login_choices().iter().all(|p| p.id != "legacy"));
        assert_eq!(
            resolve_input("working/model")
                .unwrap()
                .0
                .api_key()
                .as_deref(),
            Some("only-the-custom-fixture")
        );
        assert_eq!(
            resolve_input("xai/model").unwrap().0.api_key().as_deref(),
            Some("only-the-official-fixture")
        );
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let config = json!({"providers":[
        {"id":"legacy","base_url":"https://old.invalid/v1","reasoning_efforts":[],"env_keys":{"api_key":"XAI_API_KEY"}},
        {"id":"working","base_url":"https://working.invalid/v1","reasoning_efforts":[],"env_keys":{"api_key":"CUSTOM_FIXTURE_KEY"}},
        {"builtin":"xai"}]}).to_string();
    let path = home.path().join("providers.json");
    std::fs::write(&path, &config).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("HOME", home.path())
        .env("SAKANA_HOME", home.path())
        .env("OMS_MIGRATION_FIXTURE_CHILD", "1")
        .env("XAI_API_KEY", "only-the-official-fixture")
        .env("CUSTOM_FIXTURE_KEY", "only-the-custom-fixture")
        .args([
            "--exact",
            "a_legacy_custom_key_collision_affects_only_its_own_row",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    // `doctor` is an offline configuration check, not an inference request.
    for (default, explicit, expected, success) in [
        (
            "legacy",
            Some("working/model"),
            "https://working.invalid/v1",
            true,
        ),
        (
            "legacy",
            None,
            "Custom provider 'legacy' is disabled",
            false,
        ),
        (
            "unknown-fixture",
            Some("working/model"),
            "unknown provider unknown-fixture",
            false,
        ),
    ] {
        let mut doctor = std::process::Command::new(env!("CARGO_BIN_EXE_oms"));
        doctor
            .env_clear()
            .env("HOME", home.path())
            .env("SAKANA_HOME", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("SAKANA_PROVIDER", default)
            .env("XAI_API_KEY", "only-the-official-fixture")
            .env("CUSTOM_FIXTURE_KEY", "only-the-custom-fixture")
            .current_dir(home.path());
        if let Some(model) = explicit {
            doctor.args(["--model", model]);
        }
        let result = doctor.arg("doctor").output().unwrap();
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(result.status.success(), success, "{report}");
        assert!(report.contains(expected), "{report}");
        assert!(
            !report.contains("only-the-"),
            "diagnostics printed a synthetic credential"
        );
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), config);
}
