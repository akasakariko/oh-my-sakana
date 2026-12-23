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

#[cfg(unix)]
#[test]
fn legacy_installer_protocol_is_not_a_cli_capability() -> std::io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::process::Command;

    let root = tempfile::tempdir()?;
    let public = root.path().join("oms");
    let config = root.path().join("config");
    let stage = root.path().join(".oms-install.12345678");
    fs::DirBuilder::new().mode(0o700).create(&stage)?;
    fs::write(&public, b"untouched incumbent")?;
    let incumbent = fs::metadata(&public)?.ino();
    let program = stage.join("oms");
    fs::copy(env!("CARGO_BIN_EXE_oms"), &program)?;

    // The first probe is an impossible release stamp, so even the old
    // compiled handler refuses it without attempting to install anything.
    // A refusal inside a handler is not enough: clap must not recognize it.
    let selected = option_env!("OMS_RELEASE_TAG").unwrap_or("v1.3.0");
    for args in [
        &["--oms-commit-install-v1", "not-a-release-tag"][..],
        &["--oms-installer-protocol"][..],
        &["--oms-commit-install-v1", selected][..],
    ] {
        let output = Command::new(&program)
            .args(args)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("SAKANA_HOME", &config)
            .output()?;
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {err}");
        assert!(
            err.contains("unexpected argument") && err.contains(args[0]),
            "{err}"
        );
        assert!(output.stdout.is_empty());
        assert_eq!(fs::metadata(&public)?.ino(), incumbent);
        assert_eq!(fs::read(&public)?, b"untouched incumbent");
        assert!(!config.exists());
        assert!(!root.path().join(".oms-updates-v1").exists());
    }
    Ok(())
}
