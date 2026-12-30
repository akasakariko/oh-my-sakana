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
fn an_invalid_workspace_fails_before_the_doctor_report() {
    let home = tempfile::tempdir().unwrap();
    let output = doctor(home.path()).args(["-C", "absent"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot use workspace absent"));
    assert!(!home.path().join("absent").exists());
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

// This CLI integration target is also exercised by the native Windows job.
#[cfg(not(feature = "keychain"))]
#[test]
fn validates_workspace_before_session_and_uses_its_physical_root() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/workspace_selection.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let status = std::process::Command::new(python)
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("run workspace selection fixture");
    assert!(status.success(), "workspace selection fixture: {status}");
}
