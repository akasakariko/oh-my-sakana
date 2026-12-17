#[test]
fn source_builds_only_print_a_rebuild_hint() {
    if option_env!("OMS_RELEASE_TAG").is_some() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for args in [&["update"][..], &["update", "--check"][..]] {
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_oms"))
            .args(args)
            .current_dir(dir.path())
            .env("SAKANA_HOME", dir.path())
            .env("SAKANA_PROVIDER", "chatgpt")
            .env("OMS_RELEASE_TAG", "v123.0.0")
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        let out = String::from_utf8(run.stdout).unwrap();
        assert!(out.contains("cargo install --git https://github.com/akasakariko/oh-my-sakana.git"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
