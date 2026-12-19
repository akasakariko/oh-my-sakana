//! An ordinary local, synthetic catalog; no installed server or account.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use super::Fixture;

#[derive(Clone, Copy)]
enum Reply {
    Catalog,
    Legacy,
    RepeatedCursor,
    OpaqueCursor { bytes: usize, repeat: bool },
    Empty,
    Large,
    Moved,
}

struct Request {
    line: String,
    headers: Vec<String>,
    body: Value,
}

struct LocalServer {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LocalServer {
    fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let worker = thread::spawn({
            let stop = stop.clone();
            let requests = requests.clone();
            move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => respond(stream, reply, &requests),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2))
                        }
                        Err(e) => panic!("loopback accept: {e}"),
                    }
                }
            }
        });
        Self {
            port,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Err(failure) = self.worker.take().unwrap().join() {
            // Keep the original assertion failure if the test is already
            // unwinding. Otherwise fail the test with the worker's panic.
            if !thread::panicking() {
                std::panic::resume_unwind(failure);
            }
        }
    }
}

#[test]
fn fixture_drop_reports_worker_panic_without_replacing_an_existing_panic() {
    let server_with_panicking_worker = || LocalServer {
        port: 0,
        requests: Default::default(),
        stop: Default::default(),
        worker: Some(thread::spawn(|| panic!("fixture worker failure"))),
    };

    let failure = std::panic::catch_unwind(|| drop(server_with_panicking_worker())).unwrap_err();
    assert_eq!(
        failure.downcast_ref::<&str>(),
        Some(&"fixture worker failure")
    );
    let failure = std::panic::catch_unwind(|| {
        let _server = server_with_panicking_worker();
        panic!("test assertion failure");
    })
    .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<&str>(),
        Some(&"test assertion failure")
    );
}

fn respond(mut stream: TcpStream, reply: Reply, requests: &Mutex<Vec<Request>>) {
    // Accepted sockets can inherit O_NONBLOCK (e.g. on macOS). The
    // listener still polls, but this connection uses bounded blocking I/O.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut input = BufReader::new(&mut stream);
    let mut line = String::new();
    if input.read_line(&mut line).unwrap() == 0 {
        return;
    }
    let mut headers = Vec::new();
    let mut length = 0;
    loop {
        let mut header = String::new();
        if input.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
            break;
        }
        if let Some((key, value)) = header.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap()
            }
        }
        headers.push(header);
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes).unwrap();
    let body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let method = body["method"].as_str().unwrap_or_default();
    let id = body["id"].clone();
    let (status, extra, response) = if matches!(reply, Reply::Moved) {
        ("307 Temporary Redirect", "Location: /v2/mcp\r\n", None)
    } else {
        match method {
            "server/discover" if matches!(reply, Reply::Legacy) => (
                "200 OK",
                "",
                Some(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}}),
                ),
            ),
            "server/discover" => (
                "200 OK",
                "",
                Some(json!({"jsonrpc":"2.0","id":id,"result":{
                    "resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},
                    "instructions":"synthetic-server-notes","ttlMs":0,"cacheScope":"private"
                }})),
            ),
            "initialize" => (
                "200 OK",
                "",
                Some(json!({"jsonrpc":"2.0","id":id,"result":{
                    "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                    "serverInfo":{"name":"fixture","version":"1"},"instructions":"synthetic-server-notes"
                }})),
            ),
            "notifications/initialized" => ("202 Accepted", "", None),
            "tools/list" => {
                let (cursor, repeat) = match reply {
                    Reply::OpaqueCursor { bytes, repeat } => (opaque_cursor(bytes), repeat),
                    Reply::RepeatedCursor => ("next".into(), true),
                    _ => ("next".into(), false),
                };
                let second = body["params"]["cursor"].as_str() == Some(cursor.as_str());
                let mut result = json!({"tools":[{"name":if second {"alpha"} else {"zeta"},
                    "description":"synthetic-description-not-printed","inputSchema":{"type":"object"}}]});
                if matches!(reply, Reply::Empty) {
                    result = json!({"tools":[]});
                } else if matches!(reply, Reply::Large) {
                    result["tools"][0]["description"] = json!("x".repeat(256 * 1024));
                } else if !second || repeat {
                    result["nextCursor"] = json!(cursor);
                }
                (
                    "200 OK",
                    "",
                    Some(json!({"jsonrpc":"2.0","id":id,"result":result})),
                )
            }
            _ => ("405 Method Not Allowed", "", None),
        }
    };
    let oversized_catalog = matches!(reply, Reply::Large) && method == "tools/list";
    requests.lock().unwrap().push(Request {
        line,
        headers,
        body,
    });
    let bytes = response
        .map(|v| serde_json::to_vec(&v).unwrap())
        .unwrap_or_default();
    write!(stream, "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
    write_body(&mut stream, &bytes, oversized_catalog).unwrap();
}

fn write_body(out: &mut impl Write, bytes: &[u8], oversized_catalog: bool) -> io::Result<()> {
    match out.write_all(bytes) {
        // After the headers, the client can reject this deliberately large
        // catalog from Content-Length without reading the response body.
        Err(e)
            if oversized_catalog
                && matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
        {
            Ok(())
        }
        result => result,
    }
}

#[test]
fn fixture_only_accepts_expected_early_close_while_writing_the_oversized_catalog() {
    struct Closed(io::ErrorKind);

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
        assert!(write_body(&mut Closed(kind), b"body", true).is_ok());
        assert_eq!(
            write_body(&mut Closed(kind), b"body", false)
                .unwrap_err()
                .kind(),
            kind
        );
    }
    let kind = io::ErrorKind::TimedOut;
    assert_eq!(
        write_body(&mut Closed(kind), b"body", true)
            .unwrap_err()
            .kind(),
        kind
    );
}

fn opaque_cursor(bytes: usize) -> String {
    // Use a multi-byte character so the fixture distinguishes UTF-8 bytes
    // from Unicode scalar values at the client-side resource limit.
    let mut token = "é".repeat(bytes / 2);
    if !bytes.is_multiple_of(2) {
        token.push('x');
    }
    token
}

fn config(port: u16) -> String {
    format!("[runtime.mcp.servers.docs]\ntransport='streamable-http'\nurl='http://127.0.0.1:{port}/mcp'\n")
}

fn run(f: &Fixture, port: u16, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oms"))
        .env("SAKANA_HOME", f.root.path().join("home"))
        .env("SAKANA_PROVIDER", "not-installed")
        .env("SAKANA_API_KEY", "synthetic-provider-key")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("no_proxy", "")
        .env("NO_PROXY", "")
        .args(["mcp", "tools", "docs", "--port", &port.to_string(), "-C"])
        .arg(f.root.path().join("work"))
        .args(options)
        .output()
        .unwrap()
}

#[test]
fn lists_only_sorted_names_across_pages_and_negotiates_legacy_when_needed() {
    for reply in [Reply::Catalog, Reply::Legacy] {
        let server = LocalServer::start(reply);
        let f = Fixture::new();
        f.write("home/config.toml", &config(server.port));
        f.write("work/.sakana/config.toml", &config(1));
        let out = run(&f, server.port, &["--json"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            json!({"server":"docs","tools":["alpha","zeta"]})
        );
        let requests = server.requests.lock().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .map(|r| r.body["method"].as_str().unwrap_or_default())
            .collect();
        let mut expected = vec!["server/discover"];
        if matches!(reply, Reply::Legacy) {
            expected.extend(["initialize", "notifications/initialized"])
        }
        expected.extend(["tools/list", "tools/list"]);
        assert_eq!(methods, expected);
        for r in requests.iter() {
            assert_eq!(r.line.trim(), "POST /mcp HTTP/1.1");
            let headers = r.headers.join("").to_ascii_lowercase();
            assert!(!headers.contains("authorization:") && !headers.contains("cookie:"));
            assert!(
                !headers.contains("synthetic-provider-key")
                    && !r.body.to_string().contains("synthetic-provider-key")
            );
        }
    }
}

#[test]
fn declarations_are_not_consent_and_workspace_cannot_choose_a_server() {
    let server = LocalServer::start(Reply::Catalog);
    let f = Fixture::new();
    f.write("work/.sakana/config.toml", &config(server.port));
    assert!(!run(&f, server.port, &[]).status.success());
    for user in [
        config(1),
        config(server.port).replace("127.0.0.1", "localhost"),
        config(server.port).replace("/mcp'", "/different'"),
        config(server.port) + "headers={Authorization='synthetic-ignored'}",
        "[runtime.mcp.servers.docs]\ntransport='stdio'\ncommand='not-run'".into(),
    ] {
        f.write("home/config.toml", &user);
        assert!(!run(&f, server.port, &[]).status.success());
    }
    f.write("home/config.toml", &config(server.port));
    let out = run(&f, server.port, &["--deny-network"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--deny-network"));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn relative_user_home_is_rejected_with_absolute_path_guidance() {
    let f = Fixture::new();
    // Reserve a synthetic local port so an unexpected request could never
    // reach an installed service. No server is needed for this rejection.
    let reserved = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = reserved.local_addr().unwrap().port();
    f.write("home/config.toml", &config(port));
    let out = Command::new(env!("CARGO_BIN_EXE_oms"))
        .current_dir(f.root.path())
        .env("SAKANA_HOME", "home")
        .args([
            "mcp",
            "tools",
            "docs",
            "--port",
            &port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("set SAKANA_HOME to an absolute path"),
        "{out:?}"
    );
}

#[test]
fn repeated_cursor_oversized_page_and_moved_endpoint_produce_no_partial_catalog() {
    for reply in [Reply::RepeatedCursor, Reply::Large, Reply::Moved] {
        let server = LocalServer::start(reply);
        let f = Fixture::new();
        f.write("home/config.toml", &config(server.port));
        let out = run(&f, server.port, &["--json"]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-"));
        let requests = server.requests.lock().unwrap();
        assert!(!requests.is_empty());
        assert!(requests
            .iter()
            .all(|r| r.line.trim() == "POST /mcp HTTP/1.1"));
        if matches!(reply, Reply::Large) {
            assert!(requests.iter().any(|r| r.body["method"] == "tools/list"));
            assert!(String::from_utf8_lossy(&out.stderr).contains("MCP tool listing failed"));
        }
    }
}

#[test]
fn empty_catalog_is_successful_and_does_not_invent_tools() {
    let server = LocalServer::start(Reply::Empty);
    let f = Fixture::new();
    f.write("home/config.toml", &config(server.port));
    let out = run(&f, server.port, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "MCP server docs: 0 tools (catalog only)"
    );
}

#[test]
fn opaque_cursors_are_returned_unchanged_subject_to_repetition_and_byte_limits() {
    for (bytes, repeat, error) in [
        (0, false, None),
        (0, true, Some("repeated cursor")),
        (1024, false, None),
        (1025, false, Some("cursor exceeds 1024 bytes")),
    ] {
        let server = LocalServer::start(Reply::OpaqueCursor { bytes, repeat });
        let f = Fixture::new();
        f.write("home/config.toml", &config(server.port));
        let out = run(&f, server.port, &["--json"]);
        if let Some(error) = error {
            assert!(!out.status.success(), "{out:?}");
            assert!(out.stdout.is_empty(), "{out:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(error),
                "{out:?}"
            );
        } else {
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                json!({"server":"docs","tools":["alpha","zeta"]})
            );
        }
        let requests = server.requests.lock().unwrap();
        let list: Vec<_> = requests
            .iter()
            .filter(|r| r.body["method"] == "tools/list")
            .collect();
        assert_eq!(list.len(), if bytes > 1024 { 1 } else { 2 });
        assert!(list[0].body["params"].get("cursor").is_none());
        if let Some(second) = list.get(1) {
            assert_eq!(second.body["params"]["cursor"], opaque_cursor(bytes));
        }
    }
}
