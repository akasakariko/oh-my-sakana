//! Exercise the installed CLI across independent processes, with only synthetic
//! notes and private temporary homes. No model, endpoint or API key is needed.
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;

fn run(home: &Path, cwd: &Path, enabled: bool, args: &[&str], body: Option<&[u8]>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oms"));
    cmd.current_dir(cwd)
        .env("SAKANA_HOME", home)
        .env_remove("OMS_LOCAL_NOTES")
        .args(["--deny-network", "--json", "notes"])
        .args(args)
        .stdin(if body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if enabled {
        cmd.env("OMS_LOCAL_NOTES", "1");
    }
    let mut child = cmd.spawn().expect("run oms notes");
    if let Some(bytes) = body {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn data(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(output: &Output, expected: &str) {
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn disabled_and_empty_reads_leave_the_home_untouched() {
    let ws = tempdir().unwrap();
    let home = ws.path().join("unused-home");
    for op in ["list", "show", "set", "delete"] {
        let args = if op == "list" {
            vec![op]
        } else {
            vec![op, "--scope", "global", "n"]
        };
        error(
            &run(&home, ws.path(), false, &args, None),
            "local notes are disabled",
        );
    }
    assert_eq!(
        data(&run(&home, ws.path(), true, &["list"], None)),
        json!([])
    );
    for op in ["show", "delete"] {
        error(
            &run(
                &home,
                ws.path(),
                true,
                &[op, "--scope", "workspace", "absent"],
                None,
            ),
            "no note",
        );
    }
    assert!(!home.exists());
    error(
        &run(Path::new("relative-home"), ws.path(), true, &["list"], None),
        "absolute directory",
    );
    assert!(!ws.path().join("relative-home").exists());
}

#[test]
fn explicit_notes_survive_restart_stay_in_scope_and_can_be_edited_or_deleted() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("oms-home");
    let a = tmp.path().join("project-a");
    let b = tmp.path().join("project-b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let set = |cwd: &Path, scope, text: &[u8]| {
        let o = run(
            &home,
            cwd,
            true,
            &["set", "--scope", scope, "tests"],
            Some(text),
        );
        let response = data(&o);
        assert_eq!(response["status"], "saved");
        assert!(response.get("body").is_none());
        assert!(String::from_utf8_lossy(&o.stderr).contains(scope));
    };
    let show =
        |cwd: &Path, scope| run(&home, cwd, true, &["show", "--scope", scope, "tests"], None);
    set(&a, "global", b"global sample\n");
    set(&a, "workspace", b"first project\r\n");
    assert_eq!(data(&show(&b, "global"))["body"], "global sample\n");
    error(&show(&b, "workspace"), "no note");
    let rows = data(&run(&home, &a, true, &["list"], None));
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["scope"], "global");
    assert_eq!(rows[1]["scope"], "workspace");
    assert!(rows
        .iter()
        .all(|row| row["name"] == "tests" && row.get("body").is_none()));
    assert_eq!(data(&show(&a, "workspace"))["body"], "first project\n");
    set(&b, "workspace", b"second project");
    set(&a, "workspace", b"edited first project");
    assert_eq!(data(&show(&a, "workspace"))["body"], "edited first project");
    assert_eq!(data(&show(&b, "workspace"))["body"], "second project");
    error(
        &run(
            &home,
            &a,
            false,
            &["show", "--scope", "global", "tests"],
            None,
        ),
        "disabled",
    );
    data(&run(
        &home,
        &a,
        true,
        &["delete", "--scope", "workspace", "tests"],
        None,
    ));
    error(&show(&a, "workspace"), "no note");
    assert_eq!(data(&show(&b, "workspace"))["body"], "second project");
    assert_eq!(data(&show(&a, "global"))["body"], "global sample\n");
    data(&run(
        &home,
        &a,
        true,
        &["delete", "--scope", "global", "tests"],
        None,
    ));
    error(&show(&b, "global"), "no note");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(home.join("local-notes.sqlite3"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
}

#[test]
fn validation_never_replaces_saved_text() {
    let root = tempdir().unwrap();
    let home = root.path().join("test-notes");
    let args = ["set", "--scope", "global", "example"];
    data(&run(&home, root.path(), true, &args, Some(b"old")));
    error(
        &run(&home, root.path(), true, &args, Some(b"  \t\n")),
        "blank",
    );
    error(
        &run(&home, root.path(), true, &args, Some(&vec![b'x'; 8193])),
        "8192",
    );
    error(
        &run(&home, root.path(), true, &["set", "example"], None),
        "--scope",
    );
    error(
        &run(
            &home,
            root.path(),
            true,
            &["set", "--scope", "workspace", "two words"],
            None,
        ),
        "note name",
    );
    assert_eq!(
        data(&run(
            &home,
            root.path(),
            true,
            &["show", "--scope", "global", "example"],
            None
        ))["body"],
        "old"
    );
}

#[test]
fn explicit_cwd_selects_the_project_and_plain_show_returns_only_text() {
    let root = tempdir().unwrap();
    let home = root.path().join("notes-home");
    let workspace = root.path().join("worktree");
    std::fs::create_dir_all(workspace.join("nested")).unwrap();
    data(&run(
        &home,
        &workspace,
        true,
        &["set", "--scope", "workspace", "build"],
        Some("テスト\n".as_bytes()),
    ));
    let output = Command::new(env!("CARGO_BIN_EXE_oms"))
        .env("SAKANA_HOME", &home)
        .env("OMS_LOCAL_NOTES", "1")
        .current_dir(root.path())
        .args([
            "-C",
            "./worktree/./",
            "notes",
            "show",
            "--scope",
            "workspace",
            "build",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, "テスト\n".as_bytes());
    error(
        &run(
            &home,
            &workspace.join("nested"),
            true,
            &["show", "--scope", "workspace", "build"],
            None,
        ),
        "no note",
    );
}

#[cfg(unix)]
#[test]
fn user_home_alias_refers_to_the_same_local_notes() {
    let root = tempdir().unwrap();
    let home = root.path().join("real-home");
    let alias = root.path().join("home-alias");
    std::fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    data(&run(
        &alias,
        root.path(),
        true,
        &["set", "--scope", "global", "color"],
        Some(b"blue"),
    ));
    assert_eq!(
        data(&run(
            &home,
            root.path(),
            true,
            &["show", "--scope", "global", "color"],
            None
        ))["body"],
        "blue"
    );
}

#[test]
fn limit_counts_bytes_before_checking_utf8() {
    let root = tempdir().unwrap();
    let home = root.path().join("notes-home");
    let args = ["set", "--scope", "global", "example"];
    let exact = format!("{}中", "a".repeat(8189));
    assert_eq!(exact.len(), 8192);
    data(&run(
        &home,
        root.path(),
        true,
        &args,
        Some(exact.as_bytes()),
    ));

    // The 8193-byte bounded read ends inside an otherwise valid character.
    let too_long = format!("{}中", "a".repeat(8191));
    error(
        &run(&home, root.path(), true, &args, Some(too_long.as_bytes())),
        "note input exceeds 8192 bytes",
    );
    error(
        &run(&home, root.path(), true, &args, Some(&[0xff])),
        "note input must be valid UTF-8",
    );
    assert_eq!(
        data(&run(
            &home,
            root.path(),
            true,
            &["show", "--scope", "global", "example"],
            None,
        ))["body"],
        exact
    );
}

#[test]
fn plain_show_reports_a_failed_flush() {
    let root = tempdir().unwrap();
    let home = root.path().join("notes-home");
    data(&run(
        &home,
        root.path(),
        true,
        &["set", "--scope", "global", "example"],
        Some(b"small note with no line ending"),
    ));
    let (reader, writer) = std::io::pipe().unwrap();
    // Close the only reader before spawning for a deterministic write failure.
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_oms"))
        .current_dir(root.path())
        .env("SAKANA_HOME", &home)
        .env("OMS_LOCAL_NOTES", "1")
        .args(["notes", "show", "--scope", "global", "example"])
        .stdout(writer)
        .output()
        .unwrap();
    error(&output, "could not write note to stdout");
}
