use std::process::Command;

#[test]
fn a_saved_account_key_never_configures_the_cli() {
    let home = tempfile::tempdir().unwrap();
    let vault = home.path().join("credentials.json");
    let saved = r#"{"version":1,"credentials":{"system/api_key":"desktop-only"}}"#;
    std::fs::write(&vault, saved).unwrap();

    let mut doctor = Command::new(env!("CARGO_BIN_EXE_sakana"));
    doctor
        .arg("doctor")
        .current_dir(home.path())
        .env("SAKANA_HOME", home.path())
        .env_remove("SAKANA_PROVIDER")
        .env_remove("SAKANA_BASE_URL")
        .env_remove("SAKANA_API_KEY");
    let missing = doctor.output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("SAKANA_API_KEY"));

    let gateway = doctor
        .env("SAKANA_BASE_URL", "http://127.0.0.1:8000/v1")
        .output()
        .unwrap();
    assert!(gateway.status.success());
    assert!(String::from_utf8_lossy(&gateway.stdout).contains("no Authorization header"));
    assert_eq!(std::fs::read_to_string(vault).unwrap(), saved);
}

#[cfg(not(feature = "keychain"))]
#[test]
fn chatgpt_requires_its_own_login_and_ignores_gateway_settings() {
    let home = tempfile::tempdir().unwrap();
    let mut doctor = Command::new(env!("CARGO_BIN_EXE_sakana"));
    doctor
        .arg("doctor")
        .current_dir(home.path())
        .env("SAKANA_HOME", home.path())
        .env("SAKANA_PROVIDER", "chatgpt")
        .env("SAKANA_CHATGPT_ACCOUNT", "work")
        .env("SAKANA_BASE_URL", "https://gateway.invalid/v1")
        .env("SAKANA_API_KEY", "gateway-key");
    let missing = doctor.output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("sakana login chatgpt"));
    let out = String::from_utf8_lossy(&missing.stdout);
    assert!(out.contains("https://api.openai.com/v1"));
    assert!(!out.contains("gateway"));

    let session = serde_json::json!({"client_id":"issued", "subject":"test", "tokens":{
        "access_token":"private-access", "refresh_token":"private-refresh",
        "expires_at":0, "refresh_expires_at":4102444800_i64, "scope":"chatgpt.tokens.use.direct"
    }});
    let vault = serde_json::json!({"version":1, "credentials": {"system/chatgpt-account-work":session.to_string()}});
    std::fs::write(home.path().join("credentials.json"), vault.to_string()).unwrap();
    let logged_in = doctor.output().unwrap();
    assert!(logged_in.status.success());
    let out = String::from_utf8_lossy(&logged_in.stdout);
    assert!(out.contains("ChatGPT (saved session)"));
    assert!(!out.contains("private-"));
    assert!(!doctor
        .env("SAKANA_CHATGPT_ACCOUNT", "personal")
        .output()
        .unwrap()
        .status
        .success());
}
