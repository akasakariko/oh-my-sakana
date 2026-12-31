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

// Exact benign syntax fixtures shared by the real dispatcher and native
// compiler exercise. The framed peer returns no diagnostic for their fixes.
pub const SYNTAX_STRING_GOOD: &str = "const char *s = \"fixed\";\n";
pub const SYNTAX_STRING_BAD: &str = "const char *s = \"unterminated;\n";
pub const SYNTAX_COMMENT_GOOD: &str = "int n;\n/* note */\n";
pub const SYNTAX_COMMENT_BAD: &str = "int n;\n/* note\n";
pub const SYNTAX_GUARD_GOOD: &str =
    "#ifndef GUARD\n#define GUARD\n/* edited annotation */\n#endif\n";
pub const SYNTAX_GUARD_BAD: &str = "#ifndef GUARD\n#define GUARD\n/* edited annotation \n#endif\n";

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
    // Genuine clangd may put this fatal only on the open dependency;
    // its including source can publish an empty set.
    if uri.ends_with("/view.h") && value.contains("oms_uninstalled_sdk_detail.h") {
        problems.push(json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},
            "severity":1,"source":"clang","code":"pp_file_not_found","message":"'oms_uninstalled_sdk_detail.h' file not found"}));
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
    let syntax = if uri.ends_with("/syntax-string.c") && value == SYNTAX_STRING_BAD {
        Some((0, "unterminated string literal"))
    } else if uri.ends_with("/syntax-comment.c") && value == SYNTAX_COMMENT_BAD {
        Some((1, "unterminated block comment"))
    } else if uri.ends_with("/syntax-guard.h") && value == SYNTAX_GUARD_BAD {
        Some((2, "unterminated guard annotation comment"))
    } else {
        None
    };
    if let Some((line, message)) = syntax {
        problems.push(
            json!({"range":{"start":{"line":line,"character":0},"end":{"line":line,"character":1}},
            "severity":1,"message":message}),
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

/// Exercise the exact default discovery, with no operator pin or global-env
/// mutation. The CI caller requires the installed distribution executable.
#[cfg(target_os = "linux")]
pub fn installed_default(agent: &AgentState, required: &Path) -> Option<Diagnostics> {
    let expected = required.canonicalize().ok()?;
    assert_eq!(
        discover_installed(std::time::Instant::now() + Duration::from_secs(2)).as_ref(),
        Some(&expected)
    );
    // Prove the production routing/discovery path, not merely a fixture
    // closure resolving to the same installed program.
    let diag = Diagnostics::configured(agent)?;
    assert_eq!(
        diag.registry.as_ref()?.status_with(Language::C, || true),
        Status::Ready(expected)
    );
    Some(diag)
}

pub fn missing_default(agent: &AgentState, calls: Arc<AtomicUsize>) -> Option<Diagnostics> {
    Diagnostics::configured_with(agent, Settings::from_values(None, None, None), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        None
    })
}

pub(super) fn approved_agent(root: &Path) -> AgentState {
    AgentState::new(crate::client::LlmClient::new_null(), root)
        .with_policy(Policy::workspace_write([root.to_owned()]))
        .with_approved_rules(Arc::new(
            crate::project_instructions::RuleSnapshot::Approved {
                origin: Arc::new(Workspace::open(root).unwrap()),
                parents: Vec::new(),
                local: None,
            },
        ))
}

#[tokio::test]
async fn default_requires_approved_origin_and_discovery_is_lazy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let unchecked = AgentState::new(crate::client::LlmClient::new_null(), &root)
        .with_policy(Policy::workspace_write([root.clone()]));
    let calls = Arc::new(AtomicUsize::new(0));
    assert!(missing_default(&unchecked, Arc::clone(&calls)).is_none());
    let trusted = Arc::new(approved_agent(&root));
    let child = trusted.fork_for_subagent("child").unwrap();
    assert!(missing_default(&child, Arc::clone(&calls)).is_none());
    let disabled = Settings::from_values(Some("0".into()), None, None);
    assert!(
        Diagnostics::configured_with(&trusted, disabled, |_| panic!("disabled discovery"))
            .is_none()
    );
    let scoped = Settings::from_values(
        None,
        Some(root.parent().unwrap().as_os_str().to_owned()),
        None,
    );
    assert!(Diagnostics::configured_with(&trusted, scoped, |_| panic!(
        "wrong workspace discovery"
    ))
    .is_none());
    let lsp = missing_default(&trusted, Arc::clone(&calls)).expect("approved default");
    assert!(lsp.observer().is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(lsp
        .start(
            &CancellationToken::new(),
            Instant::now() + DEADLINE,
            Arc::default()
        )
        .await
        .is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deferred_default_trust_waits_for_a_real_eligible_write_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::File::create(root.join("CLAUDE.md"))
        .unwrap()
        .set_len((crate::project_instructions::LIMIT + 1) as u64)
        .unwrap();
    let rules = Arc::new(
        crate::project_instructions::RuleSnapshot::DeferredDynamicLeaf {
            origin: Arc::new(Workspace::open(&root).unwrap()),
        },
    );
    let agent = AgentState::new(crate::client::LlmClient::new_null(), &root)
        .with_policy(Policy::workspace_write([root.clone()]))
        .with_approved_rules(Arc::clone(&rules));
    let calls = Arc::new(AtomicUsize::new(0));
    let disabled = Settings::from_values(Some("0".into()), None, None);
    assert!(
        Diagnostics::configured_with(&agent, disabled, |_| panic!("disabled discovery")).is_none()
    );
    let read_only = AgentState::new(crate::client::LlmClient::new_null(), &root)
        .with_policy(Policy::planning(&root))
        .with_approved_rules(rules);
    assert!(missing_default(&read_only, Arc::clone(&calls)).is_none());
    let diagnostics = missing_default(&agent, Arc::clone(&calls)).unwrap();
    let observation = diagnostics.observer().unwrap();
    assert!(observation.verification().is_none());
    assert!(observation
        .prepare(&root.join("plain.txt"), agent.policy(), b"ok")
        .is_none());
    assert!(observation.verification().is_none());
    let pending = observation
        .prepare(&root.join("main.c"), agent.policy(), b"int x;")
        .unwrap();
    assert_eq!(observation.verification(), Some(Verification::Unavailable));
    // A preflight alone is not a reported edit and launches no peer.
    assert_eq!(
        diagnostics
            .report(&observation, agent.policy(), &CancellationToken::new())
            .await,
        ""
    );
    observation.committed(pending);
    let out = diagnostics
        .report(&observation, agent.policy(), &CancellationToken::new())
        .await;
    assert!(out.contains("workspace trust could not be verified") && out.contains("edit kept"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn explicit_bad_server_never_triggers_auto_fallback_and_unsafe_auto_binary_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let executable = root.join("clangd");
    std::fs::write(&executable, b"fixture only").unwrap();
    let agent = approved_agent(&root);
    for input in [
        std::ffi::OsString::from("clangd"),
        executable.as_os_str().to_owned(),
        root.join("missing").as_os_str().to_owned(),
    ] {
        let settings = Settings::from_values(None, None, Some(input));
        let diag = Diagnostics::configured_with(&agent, settings, |_| {
            panic!("explicit selection must not fall back")
        })
        .expect("eligible edit gets unavailable");
        assert!(diag
            .start(
                &CancellationToken::new(),
                Instant::now() + DEADLINE,
                Arc::default()
            )
            .await
            .is_err());
    }
    let diag =
        Diagnostics::configured_with(&agent, Settings::from_values(None, None, None), move |_| {
            Some(executable.clone())
        })
        .unwrap();
    assert!(diag
        .start(
            &CancellationToken::new(),
            Instant::now() + DEADLINE,
            Arc::default()
        )
        .await
        .is_err());
}

#[cfg(unix)]
#[test]
fn replacing_the_approved_workspace_disables_default_observation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    let agent = approved_agent(&root);
    let diag = missing_default(&agent, Arc::new(AtomicUsize::new(0))).unwrap();
    std::fs::rename(&root, tmp.path().join("retained")).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    assert!(diag.observer().is_none());
    assert!(missing_default(&agent, Arc::new(AtomicUsize::new(0))).is_none());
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

pub fn deferred_fixture(root: &Path) -> (Diagnostics, Arc<Probe>) {
    let (mut diag, probe) = fixture(root, false, DEADLINE);
    let origin = Arc::new(Workspace::open(root).unwrap());
    diag.origin = Some(Arc::clone(&origin));
    diag.trust = Some(Arc::new(move || {
        crate::session::verify_fixture_workspace(Arc::clone(&origin))
    }));
    (diag, probe)
}

#[tokio::test]
async fn prompt_changed_after_receipt_never_reaches_the_diagnostic_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    let (diag, probe) = deferred_fixture(&root);
    let observation = diag.observer().unwrap();
    let path = root.join("main.c");
    let pending = observation.prepare(&path, &policy, b"BAD").unwrap();
    assert_eq!(observation.verification(), Some(Verification::Approved));
    std::fs::write(&path, "BAD").unwrap();
    // Simulate a compound patch or concurrent writer changing the dynamic
    // rules after the source before-snapshot but before tool completion.
    std::fs::write(root.join("AGENTS.md"), "unchecked synthetic fixture").unwrap();
    observation.committed(pending);
    let out = diag
        .report(&observation, &policy, &CancellationToken::new())
        .await;
    assert!(out.is_empty(), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 0);
    assert!(probe.received.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "BAD");
}

#[tokio::test]
async fn silent_initialize_reports_the_active_phase_without_leaking_source_or_extending_the_budget()
{
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    let path = root.join("private-filename.c");
    let policy = Policy::workspace_write([root.clone()]);
    let (a, b) = tokio::io::duplex(4096);
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let wire = Mutex::new(Some(Wire::fixture(Box::pin(ar), Box::pin(aw))));
    let mut peer = Wire::fixture(Box::pin(br), Box::pin(bw));
    let diag = Diagnostics::new(
        root,
        Arc::new(move || Ok(wire.lock().unwrap().take().unwrap())),
        DEADLINE,
    );
    let receipt = diag.observer().unwrap();
    let content = b"int private_source_token;";
    let pending = receipt.prepare(&path, &policy, content).unwrap();
    std::fs::write(&path, content).unwrap();
    receipt.committed(pending);
    let cancel = CancellationToken::new();
    let (out, ()) = tokio::join!(diag.report(&receipt, &policy, &cancel), async {
        let init = tokio::time::timeout(DEADLINE, peer.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(init["method"], "initialize");
        // Wait for a real frame before advancing this test's virtual
        // clock. No sensitivity to scheduling of the blocking launch.
        tokio::time::pause();
        tokio::time::advance(DEADLINE + Duration::from_secs(1)).await;
    });
    assert!(out.starts_with("\n[LSP diagnostics unavailable: language server timed out; edit kept]\n[LSP timeout timing (ms): active=peer-startup,"), "{out}");
    assert!(!out.contains("private-filename") && !out.contains("private_source_token"));
    assert_eq!(std::fs::read(path).unwrap(), content);
}

#[tokio::test]
async fn failed_launch_and_failed_handshake_report_distinct_fixed_stages() {
    for (fail_launch, reason) in [
        (true, "could not start sandboxed language server"),
        (false, "language server initialization did not complete"),
    ] {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let path = root.join("main.c");
        let policy = Policy::workspace_write([root.clone()]);
        let launch = move || {
            ensure!(!fail_launch, "synthetic private detail");
            Ok(Wire::fixture(
                Box::pin(tokio::io::empty()),
                Box::pin(tokio::io::sink()),
            ))
        };
        let diag = Diagnostics::new(root, Arc::new(launch), DEADLINE);
        let receipt = diag.observer().unwrap();
        let content = b"int example;";
        let pending = receipt.prepare(&path, &policy, content).unwrap();
        std::fs::write(&path, content).unwrap();
        receipt.committed(pending);
        assert_eq!(
            diag.report(&receipt, &policy, &CancellationToken::new())
                .await,
            format!("\n[LSP diagnostics unavailable: {reason}; edit kept]")
        );
        assert_eq!(std::fs::read(&path).unwrap(), content);
    }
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

/// Status-only injection covers frontend signalling; installed compiler and
/// namespace tests are separate and must never treat this as native evidence.
pub fn status_fixture(agent: &AgentState, case: &str) -> Option<Diagnostics> {
    let diag = Diagnostics::configured_registry(agent)?;
    let status = match case {
        "missing" | "missing_backend_rejected" => Status::ConfirmedMissing,
        "unsupported" => Status::Unsupported,
        "unsafe" => Status::UnsafeOrWrongPin,
        "unavailable" => Status::Unavailable,
        "launch" => Status::Ready(PathBuf::from("/nonexistent-oms-diagnostic-fixture")),
        _ => panic!("invalid test fixture"),
    };
    diag.support_probe.seed(case != "missing_backend_rejected");
    diag.registry.as_ref()?.seed_test(Language::Python, status);
    Some(diag)
}

#[test]
fn compiler_phase_or_position_uncertainty_never_formats_numeric_new_and_cleared_counts() {
    use serde_json::json;
    let item = |char_index: u32| -> wire::Diagnostic {
        serde_json::from_value(json!({"severity":1,"message":"incompatible types","range":{"start":{"line":0,"character":char_index},"end":{"line":0,"character":char_index+1}}})).unwrap()
    };
    let mut a = wire::Findings::default();
    a.rows.insert(item(0));
    let mut b = wire::Findings::default();
    b.rows.insert(item(1));
    b.incomplete = true;
    for (old, new) in [(&a, &b), (&b, &a)] {
        let mut out = String::new();
        let mut remaining = 2;
        append_comparison(
            &mut out,
            "sample.go",
            Language::Go,
            ("xx", "yy"),
            (old, new),
            &mut remaining,
        );
        assert!(
            out.contains("partial compiler analysis; new and cleared not determined")
                && out.contains("error: incompatible types"),
            "{out}"
        );
        assert!(!out.contains("1 new") && !out.contains("1 cleared"));
        assert_eq!(remaining, 1);
    }
    let mut ambiguous = String::new();
    let mut rows = 1;
    append_new(
        &mut ambiguous,
        "sample.py",
        correlate::Delta {
            counts: correlate::Counts::Uncertain,
            new: b.rows.iter().collect(),
        },
        &mut rows,
    );
    assert!(
        ambiguous.contains("diagnostic locations ambiguous; new and cleared not determined")
            && ambiguous.contains("showing 1 current findings")
            && ambiguous.contains("error: incompatible types")
    );
    assert!(!ambiguous.contains("confirmed rows"));
}
#[test]
fn truncated_non_clang_reports_always_show_the_actual_current_sample_without_delta_claims() {
    let item = |index: u32, message: &'static str| -> wire::Diagnostic {
        serde_json::from_value(json!({"severity":1,"message":message,"range":{
            "start":{"line":index,"character":5}, "end":{"line":index,"character":12}
        }}))
        .unwrap()
    };
    let old = wire::Findings {
        rows: std::iter::once(item(0, "unknown MissingType")).collect(),
        ..wire::Findings::default()
    };
    let many = wire::Findings {
        rows: (1..=256).map(|i| item(i, "invalid argument")).collect(),
        omitted: 1,
        incomplete: false,
    };
    let empty = wire::Findings::default();
    for (a, b, notice, count, row) in [
        (
            &old,
            &many,
            "current report truncated",
            8,
            Some("invalid argument"),
        ),
        (
            &many,
            &old,
            "baseline truncated",
            1,
            Some("unknown MissingType"),
        ),
        (
            &empty,
            &many,
            "current report truncated",
            8,
            Some("invalid argument"),
        ),
        (&many, &empty, "baseline truncated", 0, None),
    ] {
        let mut out = String::new();
        let mut left = 8;
        append_comparison(
            &mut out,
            "cap.py",
            Language::Python,
            ("x", "y"),
            (a, b),
            &mut left,
        );
        assert!(out.contains(&format!("{notice} (1 entries omitted); new and cleared not determined; showing {count} current diagnostics")));
        assert!(!out.contains("at least") && !out.contains("confirmed rows"));
        assert_eq!(8 - left, count);
        if let Some(message) = row {
            assert!(out.contains(message));
        }
    }
}
#[tokio::test]
async fn mixed_missing_languages_share_only_the_current_successful_receipts_capability_proof() {
    use std::sync::atomic::AtomicBool;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    let (mut diag, _) = fixture(&root, false, DEADLINE);
    let registry = Arc::new(Registry::new(&root, Settings::from_values(None, None, None)).unwrap());
    for lang in [Language::Python, Language::Rust] {
        registry.seed_test(lang, Status::ConfirmedMissing);
    }
    diag.registry = Some(registry);
    let able = Arc::new(AtomicBool::new(true));
    let runs = Arc::new(AtomicUsize::new(0));
    let (a, n) = (Arc::clone(&able), Arc::clone(&runs));
    diag.support_probe.seed_with(move || {
        n.fetch_add(1, Ordering::SeqCst);
        a.load(Ordering::SeqCst)
    });
    for (index, working) in [true, false, true].into_iter().enumerate() {
        able.store(working, Ordering::SeqCst);
        let receipt = diag.observer().unwrap();
        for name in ["check.py", "check.rs"] {
            let path = root.join(name);
            let content = format!("fixture {index}");
            let pending = receipt.prepare(&path, &policy, content.as_bytes()).unwrap();
            std::fs::write(path, content).unwrap();
            receipt.committed(pending);
        }
        let (out, notices) = diag
            .report_with_notices(&receipt, &policy, &CancellationToken::new())
            .await;
        assert_eq!(
            out.contains("not installed in a supported system location"),
            working
        );
        assert_eq!(notices.iter().count(), if working { 2 } else { 0 });
        assert_eq!(runs.load(Ordering::SeqCst), index + 1);
    }
}

#[tokio::test]
async fn expired_idle_package_is_not_reused_after_it_is_known_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    let (mut diag, probe) = fixture(&root, false, DEADLINE);
    let observe = |d: &Diagnostics, name: &str| {
        let receipt = d.observer().unwrap();
        let path = root.join(name);
        let source = b"int s;";
        let pending = receipt.prepare(&path, &policy, source).unwrap();
        std::fs::write(path, source).unwrap();
        receipt.committed(pending);
        receipt
    };
    let cancel = CancellationToken::new();
    let first = observe(&diag, "first.c");
    let _ = diag.report(&first, &policy, &cancel).await;
    assert!(diag.idle.lock().unwrap().is_some());
    let launched = probe.launches.load(Ordering::SeqCst);
    let registry = Arc::new(Registry::new(&root, Settings::from_values(None, None, None)).unwrap());
    registry.seed_test(Language::C, Status::Ready("/inert/clangd".into()));
    registry.failed(Language::C, Status::Unavailable);
    diag.registry = Some(registry);
    let next = observe(&diag, "later.c");
    let (out, offers) = diag.report_with_notices(&next, &policy, &cancel).await;
    assert!(out.contains("unavailable") && offers.is_empty());
    assert!(diag.idle.lock().unwrap().is_none());
    assert_eq!(probe.launches.load(Ordering::SeqCst), launched);
}
