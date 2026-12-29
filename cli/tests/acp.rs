//! Speak to the real experimental entry point using only synthetic protocol data.
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn mock_client_negotiates_v1_and_only_protocol_reaches_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_oms"))
        .args(["acp", "--experimental"])
        .current_dir(dir.path())
        .env("SAKANA_HOME", dir.path().join("unused-home"))
        .env("SAKANA_PROVIDER", "deliberately-unusable-example")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let frames = concat!(
        "not json\n",
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"synthetic"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"probe","method":"session/prompt","params":{}}"#,
        "\n"
    );
    // On the unmodified baseline clap can exit before the parent writes.
    if let Err(error) = input.write_all(frames.as_bytes()) {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "experimental ACP transport did not start: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.ends_with('\n'));
    let replies: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["id"], 0);
    assert_eq!(replies[1]["result"]["protocolVersion"], 1);
    assert_eq!(replies[1]["result"]["agentCapabilities"], json!({}));
    assert_eq!(replies[2]["id"], "probe");
    assert_eq!(replies[2]["error"]["code"], -32601);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn disabled_without_explicit_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oms"))
        .arg("acp")
        .current_dir(dir.path())
        .env("SAKANA_HOME", dir.path().join("unused-home"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("requires --experimental"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
