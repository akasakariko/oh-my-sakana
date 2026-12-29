//! Speak to the real experimental entry point using only synthetic protocol data.
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);

// A test assertion or a stalled child must not leave an OMS process behind.
struct ChildGuard(Child);

impl ChildGuard {
    fn child(&mut self) -> &mut Child {
        &mut self.0
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child().try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "ACP subprocess exit timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn output(mut self, stdout: File, stderr: File) -> Output {
        let status = self.wait();
        fn read(mut file: File) -> Vec<u8> {
            file.rewind().unwrap();
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut bytes).unwrap();
            assert!(bytes.len() <= 1024 * 1024, "excess subprocess output");
            bytes
        }
        Output {
            status,
            stdout: read(stdout),
            stderr: read(stderr),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // try_wait caches an already reaped status, so never signal a
        // reused PID if the process has exited.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// File capture lets us bound the wait without blocking on full OS pipes.
fn capture(command: &mut Command) -> (ChildGuard, File, File) {
    let stdout = tempfile::tempfile().unwrap();
    let stderr = tempfile::tempfile().unwrap();
    let child = command
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap())
        .spawn()
        .unwrap();
    (ChildGuard(child), stdout, stderr)
}

#[test]
fn mock_client_negotiates_v1_and_only_protocol_reaches_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, stdout_file, stderr_file) = capture(
        Command::new(env!("CARGO_BIN_EXE_oms"))
            .args(["acp", "--experimental"])
            .current_dir(dir.path())
            .env("SAKANA_HOME", dir.path().join("unused-home"))
            .env("SAKANA_PROVIDER", "deliberately-unusable-example")
            .stdin(Stdio::piped()),
    );
    let mut input = child.child().stdin.take().unwrap();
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
    let out = child.output(stdout_file, stderr_file);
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
    let (child, stdout_file, stderr_file) = capture(
        Command::new(env!("CARGO_BIN_EXE_oms"))
            .arg("acp")
            .current_dir(dir.path())
            .env("SAKANA_HOME", dir.path().join("unused-home"))
            .stdin(Stdio::null()),
    );
    let out = child.output(stdout_file, stderr_file);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("requires --experimental"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn mock_client_receives_flushed_replies_before_closing_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_oms"))
            .args(["acp", "--experimental"])
            .current_dir(dir.path())
            .env("SAKANA_HOME", dir.path().join("unused-home"))
            .env("SAKANA_PROVIDER", "deliberately-unusable-example")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = child.child().stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(8);
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut input = child.child().stdin.take().unwrap();
    let reply = || {
        let line = rx
            .recv_timeout(DEADLINE)
            .expect("ACP reply must arrive while stdin is still open")
            .expect("read ACP stdout");
        serde_json::from_str::<Value>(&line).unwrap()
    };
    // Deliver one message in two writes and keep stdin open while waiting.
    input
        .write_all(br#"{"jsonrpc":"2.0","id":0,"method":"initialize","#)
        .unwrap();
    input.flush().unwrap();
    input
        .write_all(concat!(r#""params":{"protocolVersion":1}}"#, "\n").as_bytes())
        .unwrap();
    input.flush().unwrap();
    let initialize = reply();
    assert_eq!(initialize["id"], 0);
    assert_eq!(initialize["result"]["protocolVersion"], 1);
    input
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"synthetic"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"probe","method":"session/new","params":{}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .unwrap();
    input.flush().unwrap();
    let next = reply();
    assert_eq!(next["id"], "probe");
    assert_eq!(next["error"]["code"], -32601);
    drop(input);
    assert!(child.wait().success());
    assert!(matches!(
        rx.recv_timeout(DEADLINE),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    reader.join().unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn malformed_request_preserves_detectable_id_without_answering_notifications() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, stdout_file, stderr_file) = capture(
        Command::new(env!("CARGO_BIN_EXE_oms"))
            .args(["acp", "--experimental"])
            .current_dir(dir.path())
            .env("SAKANA_HOME", dir.path().join("unused-home"))
            .env("SAKANA_PROVIDER", "deliberately-unusable-example")
            .stdin(Stdio::piped()),
    );
    let frames = concat!(
        r#"{"jsonrpc":"1.0","id":"wrong-version","method":"initialize"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":-7,"method":42}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"mixed","method":"initialize","result":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":8}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":true,"method":"initialize"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":{},"method":"initialize"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":42}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":null,"method":42}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"unparseable","method":"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":1}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"unsolicited","result":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"not-initialized","method":"session/new"}"#,
        "\n"
    );
    child
        .child()
        .stdin
        .take()
        .unwrap()
        .write_all(frames.as_bytes())
        .unwrap();
    let out = child.output(stdout_file, stderr_file);
    assert!(
        out.status.success(),
        "ACP transport exited: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let actual: Vec<_> = replies
        .iter()
        .map(|reply| (reply["id"].clone(), reply["error"]["code"].clone()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (json!("wrong-version"), json!(-32600)),
            (json!(-7), json!(-32600)),
            (json!("mixed"), json!(-32600)),
            (json!(8), json!(-32600)),
            (Value::Null, json!(-32600)),
            (Value::Null, json!(-32600)),
            (Value::Null, json!(-32600)),
            (Value::Null, json!(-32600)),
            (Value::Null, json!(-32700)),
            (json!("not-initialized"), json!(-32000)),
        ],
        "malformed envelopes must preserve valid ids, not reply to valid notifications or responses"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
