use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

fn doctor(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oms"));
    command
        .arg("doctor")
        .current_dir(home)
        .env("SAKANA_HOME", home)
        .env("SAKANA_BASE_URL", "http://127.0.0.1:8000/v1")
        .env_remove("SAKANA_PROVIDER")
        .env_remove("SAKANA_API_KEY")
        .env_remove("SAKANA_MODEL")
        .env_remove("SAKANA_REASONING_EFFORT");
    command
}

/// Dropping the reader before spawning the child avoids a race with a
/// consumer like `head` that might otherwise read the whole (short) report.
fn closed_pipe() -> io::PipeWriter {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    writer
}

#[test]
fn closed_output_preserves_the_checks_and_their_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    let mut command = doctor(home.path());
    let writer = closed_pipe();
    command.stdout(writer.try_clone().unwrap()).stderr(writer);
    assert!(command.status().unwrap().success());

    // The fallback warning goes to stderr before the first report line.
    command.env("SAKANA_REASONING_EFFORT", "unsupported");
    assert!(command.status().unwrap().success());

    command.args(["--engine", "missing.toml"]);
    assert_eq!(command.status().unwrap().code(), Some(1));
    let failed = command.stderr(Stdio::piped()).output().unwrap();
    assert_eq!(failed.status.code(), Some(1));
    let err = String::from_utf8_lossy(&failed.stderr);
    assert!(
        err.contains("doesn't take reasoning effort unsupported"),
        "{err}"
    );
    assert!(
        err.contains("failed to load") && err.contains("missing.toml"),
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn an_unavailable_sandbox_names_the_platform_shell() {
    let home = tempfile::tempdir().unwrap();
    // No command can start in a nonexistent directory, even on a host
    // that can normally enforce the requested sandbox.
    let output = doctor(home.path())
        .args(["--permission-mode", "read-only", "-C"])
        .arg(home.path().join("absent"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let report = String::from_utf8_lossy(&output.stdout);
    let expected = if cfg!(windows) {
        "`powershell` is refused"
    } else {
        "`bash` is refused"
    };
    assert!(report.contains(expected), "{report}");
}

#[cfg(target_os = "linux")]
#[test]
fn other_output_errors_still_fail() {
    let home = tempfile::tempdir().unwrap();
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = doctor(home.path()).stdout(full).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("write doctor report"));
}
