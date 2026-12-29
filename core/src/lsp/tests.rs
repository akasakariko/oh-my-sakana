//! A deterministic peer on actual framed Tokio pipes (no compiler on PATH,
//! subprocess permission, credentials, network or sleeps needed for feedback).
use super::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
pub struct Probe {
    pub(crate) launches: AtomicUsize,
    pub(crate) closed: AtomicUsize,
    pub(crate) versions: Mutex<Vec<i64>>,
    pub(crate) received: Mutex<Vec<(String, String)>>,
    pub(crate) stalled: Notify,
    pub(crate) resume: Notify,
}

async fn peer(mut peer: Wire, p: Arc<Probe>) -> Result<()> {
    let mut docs = std::collections::BTreeMap::<String, String>::new();
    loop {
        let m = peer.next().await?;
        let args = &m["params"];
        let doc = &args["textDocument"];
        match m["method"].as_str() {
            Some("initialize") => {
                assert_eq!(
                    args["capabilities"]["textDocument"]["publishDiagnostics"]["versionSupport"],
                    true
                );
                assert_eq!(
                    args["initializationOptions"]["fallbackFlags"],
                    json!(["-x", "c"])
                );
                peer.send(&json!({"jsonrpc":"2.0","id":m["id"],"result":{"capabilities":{"textDocumentSync":{"openClose":true,"change":2}}}})).await?;
            }
            Some("initialized") => (),
            Some("textDocument/didClose") => {
                docs.remove(doc["uri"].as_str().unwrap());
            }
            Some("shutdown") => {
                peer.send(&json!({"jsonrpc":"2.0","id":m["id"],"result":null}))
                    .await?;
            }
            Some("exit") => {
                p.closed.fetch_add(1, Ordering::SeqCst);
                break;
            }
            Some("textDocument/didOpen" | "textDocument/didChange") => {
                let uri = doc["uri"].as_str().unwrap();
                let v = doc["version"].as_i64().unwrap();
                let value = if m["method"] == "textDocument/didOpen" {
                    assert!(!docs.contains_key(uri));
                    assert_eq!(doc["languageId"], "c");
                    doc["text"].as_str().unwrap()
                } else {
                    let old = docs.get(uri).expect("change before open");
                    assert_eq!(args["wantDiagnostics"], true);
                    assert_eq!(args["forceRebuild"], uri.ends_with(".h"));
                    if uri.ends_with(".h") {
                        assert_eq!(
                            args["contentChanges"][0]["text"].as_str(),
                            Some(old.as_str())
                        );
                    }
                    let change = &args["contentChanges"][0];
                    let (line, end) = last_position(old);
                    assert_eq!(
                        change["range"],
                        json!({"start":{"line":0,"character":0},"end":{"line":line,"character":end}})
                    );
                    change["text"].as_str().unwrap()
                };
                docs.insert(uri.to_owned(), value.to_owned());
                p.versions.lock().unwrap().push(v);
                p.received
                    .lock()
                    .unwrap()
                    .push((uri.to_owned(), value.to_owned()));
                if value.contains("HANG") {
                    p.stalled.notify_one();
                    continue;
                }
                if value.contains("RACE")
                    || (value.contains("HEADERWAIT") && m["method"] == "textDocument/didChange")
                {
                    p.stalled.notify_one();
                    p.resume.notified().await;
                }
                let problems = fixture_problems(uri, value, &docs);
                let bogus = json!([{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"severity":1,"message":"STALE"}]);
                for (uri, version, ds) in [
                    (uri, Value::Null, &bogus),
                    ("file:///other.c", json!(v), &bogus),
                    (uri, json!(v - 1), &bogus),
                    (uri, json!(v), &json!(problems)),
                ] {
                    let mut params = json!({"uri":uri,"diagnostics":ds});
                    if !version.is_null() {
                        params["version"] = version;
                    }
                    peer.send(&json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":params})).await?;
                }
            }
            other => panic!("unexpected client method {other:?}"),
        }
    }
    Ok(())
}

fn fixture_problems(
    uri: &str,
    value: &str,
    docs: &std::collections::BTreeMap<String, String>,
) -> Vec<Value> {
    let mut problems = value
        .lines()
        .enumerate()
        .flat_map(|(line, text)| {
            ["KEEP","BAD"].into_iter().filter(move |token| text.contains(*token)).map(move |token|
            json!({"range":{"start":{"line":line,"character":0},"end":{"line":line,"character":1}},
                "severity":if token=="BAD"{1}else{2},"message":format!("found {token}")}))
        })
        .collect::<Vec<_>>();
    // Simulate the earlier header's initial parse before its
    // lexically later dependency is open. Only the post-overlay
    // forced reparse may be used as a diagnostic baseline.
    if uri.ends_with("/a.h")
        && value.contains("#include \"z.h\"")
        && !docs.keys().any(|name| name.ends_with("/z.h"))
    {
        problems.push(
            json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},
            "severity":1,"code":"pp_file_not_found","message":"'z.h' file not found"}),
        );
    }
    if uri.ends_with("/use.c")
        && value.contains("answer()")
        && !docs
            .iter()
            .any(|(u, h)| u.ends_with("/api.h") && h.contains("int answer(void);"))
    {
        let line = value
            .lines()
            .position(|line| line.contains("answer()"))
            .unwrap();
        problems.push(
            json!({"range":{"start":{"line":line,"character":0},"end":{"line":line,"character":1}},
            "severity":1,"message":"undeclared function 'answer'"}),
        );
    }
    problems
}

fn last_position(text: &str) -> (usize, usize) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    (
        normalized.matches('\n').count(),
        normalized
            .rsplit('\n')
            .next()
            .unwrap()
            .encode_utf16()
            .count(),
    )
}

/// Use the normal operator-pinned production launcher without mutating the
/// parallel test process's global environment.
#[cfg(target_os = "linux")]
pub fn installed(root: &Path, policy: &Policy, clangd: &Path) -> Option<Diagnostics> {
    Diagnostics::pinned(root, policy, root, clangd)
}

pub fn fixture(root: &Path, missing: bool, timeout: Duration) -> (Diagnostics, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let p = Arc::clone(&probe);
    let launch = move || {
        p.launches.fetch_add(1, Ordering::SeqCst);
        ensure!(!missing, "missing server");
        let (one, two) = tokio::io::duplex(8192);
        let (ar, aw) = tokio::io::split(one);
        let (br, bw) = tokio::io::split(two);
        let peer_io = Wire::fixture(Box::pin(br), Box::pin(bw));
        let p = Arc::clone(&p);
        tokio::spawn(async move {
            let _ = peer(peer_io, p).await;
        });
        Ok(Wire::fixture(Box::pin(ar), Box::pin(aw)))
    };
    (
        Diagnostics::new(root.to_owned(), Arc::new(launch), timeout),
        probe,
    )
}

#[tokio::test]
async fn relative_program_other_workspace_and_project_owned_program_do_not_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let path = cwd.join("clangd");
    std::fs::write(&path, b"not an executable").unwrap();
    let policy = Policy::workspace_write([cwd.clone()]);
    assert!(Diagnostics::pinned(&cwd, &policy, &cwd, Path::new("clangd")).is_none());
    assert!(Diagnostics::pinned(&cwd, &policy, cwd.parent().unwrap(), &path).is_none());
    assert!(Diagnostics::pinned(&cwd, &Policy::strict(), &cwd, &path).is_none());
    let lsp = Diagnostics::pinned(&cwd, &policy, &cwd, &path).unwrap();
    assert!(lsp
        .start(
            &CancellationToken::new(),
            Instant::now() + DEADLINE,
            Arc::default()
        )
        .await
        .is_err());
}

#[tokio::test]
async fn untrusted_server_cannot_allocate_from_an_unbounded_header_or_length() {
    use tokio::io::AsyncWriteExt as _;
    for content in [
        vec![b'A'; 5000],
        b"Content-Length: 3000000\r\n\r\n".to_vec(),
        b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}".to_vec(),
    ] {
        let (one, mut other) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(one);
        let mut wire = Wire::fixture(Box::pin(r), Box::pin(w));
        other.write_all(&content).await.unwrap();
        assert!(wire.next().await.is_err());
    }
}
