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
