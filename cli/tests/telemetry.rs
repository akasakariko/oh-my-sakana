//! Exercise the actual binary. All inputs and directories here are synthetic.
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;

fn run(cwd: &Path, trace: &str, op: &str, input: &[u8]) -> Output {
    run_argv(cwd, trace, &["--deny-network", "telemetry", op], input)
}

fn run_argv(cwd: &Path, trace: &str, args: &[impl AsRef<OsStr>], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_oms"))
        .current_dir(cwd)
        .env("SAKANA_HOME", cwd.join("unused-home"))
        .env("SAKANA_PROVIDER", "deliberately-unusable-example")
        .env("OMS_LOCAL_TRACE", trace)
        .env("RUST_BACKTRACE", "1")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn preview(dir: &Path) -> Vec<u8> {
    let out = run(dir, "1", "preview", b"");
    assert!(out.status.success(), "{:?}", out.stderr);
    assert!(out.stderr.is_empty());
    out.stdout
}

fn accepts(dir: &Path, input: &[u8]) {
    let o = run(dir, "otlp", "validate", input);
    assert!(o.status.success(), "{:?}", o.stderr);
    assert!(o.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&o.stdout).unwrap(),
        json!({"valid":true,"schema_version":1})
    );
}

fn rejects(dir: &Path, input: &[u8], message: &str) {
    let o = run(dir, "1", "validate", input);
    assert!(!o.status.success());
    assert!(o.stdout.is_empty());
    assert_eq!(String::from_utf8(o.stderr).unwrap().trim(), message);
}

const INVALID: &str = "Error: invalid synthetic telemetry v1 object; see docs/TELEMETRY_PREVIEW.md";

#[test]
fn preview_is_fixed_and_no_home_log_trace_or_provider_is_needed() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let example = preview(a.path());
    assert_eq!(run(b.path(), "otlp", "preview", b"").stdout, example);
    let value = serde_json::from_slice::<Value>(&example).unwrap();
    assert_eq!(
        value,
        json!({
            "schema_version": 1, "synthetic": true, "oms_version": [0,0,0],
            "platform": "linux", "install_method": "release",
            "goal_uses": 1, "plan_uses": 2, "code_mode_uses": 0, "timeouts": 1,
            "turns_by_tokens": [1,2,0,1], "turns_by_latency_ms": [2,1,1,0]
        })
    );
    accepts(b.path(), &example);
    for d in [&a, &b] {
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }
}

#[test]
fn editable_examples_obey_exact_ranges_and_matching_histograms() {
    let d = tempdir().unwrap();
    let mut v: Value = serde_json::from_slice(&preview(d.path())).unwrap();
    v["oms_version"] = json!([65535, 2, 1]);
    v["turns_by_tokens"] = json!([0, 0, 0, 255]);
    v["turns_by_latency_ms"] = json!([0, 1, 0, 254]);
    v["goal_uses"] = json!(255);
    v["plan_uses"] = json!(0);
    for p in ["linux", "macos", "windows", "other"] {
        v["platform"] = json!(p);
        for i in ["release", "source", "unknown"] {
            v["install_method"] = json!(i);
            accepts(d.path(), &serde_json::to_vec(&v).unwrap());
        }
    }
    for (k, bad) in [
        ("schema_version", json!(2)),
        ("synthetic", json!(false)),
        ("synthetic", json!(1)),
        ("oms_version", json!([65536, 2, 1])),
        ("oms_version", json!([0, 0])),
        ("platform", json!("synthetic-private-marker")),
        ("platform", json!({"linux":null})),
        ("install_method", json!({"release":null})),
        ("goal_uses", json!(256)),
        ("plan_uses", json!(-1)),
        ("code_mode_uses", json!(1.0)),
        ("timeouts", json!("2")),
        ("turns_by_tokens", json!([0, 0, 1])),
        ("turns_by_latency_ms", json!([0, 1, 0, 253])),
        ("synthetic-private-marker", json!("never-echo-this-example")),
    ] {
        let mut invalid = v.clone();
        invalid[k] = bad;
        rejects(d.path(), &serde_json::to_vec(&invalid).unwrap(), INVALID);
    }
    v["turns_by_tokens"] = json!([1, 1, 255, 0]);
    v["turns_by_latency_ms"] = v["turns_by_tokens"].clone();
    rejects(d.path(), &serde_json::to_vec(&v).unwrap(), INVALID);
}

#[test]
fn reject_duplicates_nonobject_extra_records_and_oversize_without_echoing_input() {
    let d = tempdir().unwrap();
    let bytes = preview(d.path());
    let string = String::from_utf8(bytes.clone()).unwrap();
    let mut fields: Value = serde_json::from_slice(&bytes).unwrap();
    fields.as_object_mut().unwrap().remove("platform");
    rejects(d.path(), &serde_json::to_vec(&fields).unwrap(), INVALID);
    for bad in [
        string.replacen('{', "{\"schema_version\":1,", 1),
        format!("{}\n{}", string, string),
        "[]".to_owned(),
        "not JSON: synthetic-private-marker".to_owned(),
        "[1,true,[0,0,0],\"linux\",\"release\",1,2,0,1,[1,2,0,1],[2,1,1,0]]".to_owned(),
    ] {
        rejects(d.path(), bad.as_bytes(), INVALID);
    }
    rejects(d.path(), &[0xff], INVALID);
    let mut max = bytes;
    max.resize(4096, b' ');
    accepts(d.path(), &max);
    max.push(b' ');
    rejects(d.path(), &max, "Error: synthetic JSON exceeds 4096 bytes");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
}

#[test]
fn positional_input_is_rejected_without_echoing_any_tokens() {
    let d = tempdir().unwrap();
    for args in [
        vec!["telemetry", "validate", "synthetic-example.json"],
        vec![
            "--deny-network",
            "telemetry",
            "validate",
            "--json",
            r#"{"sample":"synthetic coral"}"#,
        ],
        vec![
            "telemetry",
            "validate",
            "--",
            r#"{"sample":"synthetic salmon"}"#,
            "a-second-example",
        ],
        vec!["telemetry", "validate", "--unknown-sample", "mock-value"],
        vec!["telemetry", "validate", "synthetic-example.json", "--help"],
    ] {
        let o = run_argv(d.path(), "1", &args, b"");
        assert_stdin_instruction(&o);
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let args = [
            OsStr::new("telemetry"),
            OsStr::new("validate"),
            OsStr::from_bytes(b"\xff-synthetic-example.json"),
        ];
        assert_stdin_instruction(&run_argv(d.path(), "1", &args, b""));
    }
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
}

fn assert_stdin_instruction(o: &Output) {
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert_eq!(
        std::str::from_utf8(&o.stderr).unwrap().trim(),
        "Error: pipe one synthetic JSON object to stdin",
    );
}

#[test]
fn validate_help_and_other_commands_still_use_clap_normally() {
    let d = tempdir().unwrap();
    for help in ["--help", "-h"] {
        let o = run_argv(d.path(), "", &["telemetry", "validate", help], b"");
        assert!(o.status.success());
        assert!(o.stderr.is_empty());
        let help = std::str::from_utf8(&o.stdout).unwrap();
        assert!(help.contains("Usage: oms telemetry validate"));
        assert!(help.contains("stdin"));
        assert!(!help.to_ascii_lowercase().contains("unexpected"));
    }

    let version = run_argv(d.path(), "", &["--version"], b"");
    assert!(version.status.success());
    assert!(version.stdout.starts_with(b"oms "));
    assert!(version.stderr.is_empty());

    let unrelated = run_argv(
        d.path(),
        "",
        &["telemetry", "preview", "mock-extra-token"],
        b"",
    );
    assert_eq!(unrelated.status.code(), Some(2));
    assert!(std::str::from_utf8(&unrelated.stderr)
        .unwrap()
        .contains("unexpected argument"));
}

#[test]
fn validate_option_errors_do_not_repeat_values_and_valid_global_options_work() {
    let d = tempdir().unwrap();
    for args in [
        &[
            "telemetry",
            "validate",
            "--permission-mode",
            "synthetic-option-value",
        ][..],
        &[
            "--json",
            "telemetry",
            "validate",
            "--permission-mode=synthetic-option-value",
        ],
        &[
            "telemetry",
            "validate",
            "--deny-network=synthetic-option-value",
        ],
    ] {
        let o = run_argv(d.path(), "1", args, b"");
        assert_eq!(o.status.code(), Some(2));
        assert!(o.stdout.is_empty());
        let stderr = std::str::from_utf8(&o.stderr).unwrap().trim();
        assert!(
            stderr.contains("invalid options for 'oms telemetry validate'; pipe one synthetic JSON object to stdin"),
            "{stderr:?}"
        );
        assert!(!stderr.contains("synthetic-option-value"), "{stderr:?}");
    }

    let bytes = preview(d.path());
    let o = run_argv(
        d.path(),
        "1",
        &[
            "--deny-network",
            "telemetry",
            "--json",
            "validate",
            "--permission-mode",
            "read-only",
        ],
        &bytes,
    );
    assert!(o.status.success(), "{:?}", o.stderr);
    assert!(o.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&o.stdout).unwrap(),
        json!({"valid":true,"schema_version":1})
    );

    // These tokens are an option value and a positional under a different
    // command, not a telemetry invocation. Preserve the usual Clap error.
    let o = run_argv(
        d.path(),
        "1",
        &[
            "--model",
            "telemetry",
            "resume",
            "validate",
            "--permission-mode",
            "unrelated-example",
        ],
        b"",
    );
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    let stderr = std::str::from_utf8(&o.stderr).unwrap();
    assert!(stderr.contains("unrelated-example"), "{stderr:?}");
    assert!(!stderr.contains("synthetic JSON object"), "{stderr:?}");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
}
