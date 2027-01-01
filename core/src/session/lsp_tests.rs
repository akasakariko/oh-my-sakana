//! Exercise the real session dispatcher, native writer, and shipped WASM
//! edit/patch components. Most cases use a deterministic stdio language
//! server; the opt-in Linux test uses the installed sandboxed compiler.
#[cfg(target_os = "linux")]
mod installed_clangd;
mod trust;
use super::*;
use crate::client::protocol::FunctionCall;
use crate::lsp::tests::{fixture, Probe};
use crate::policy::Policy;
use crate::project_config::MiddlewareActivation;
use serde_json::{json, Value};
use std::path::Path;

fn session(root: &Path, missing: bool, timeout: Duration) -> (Session, Arc<Probe>) {
    let agent = AgentState::new(LlmClient::new_null(), root)
        .with_policy(Policy::workspace_write([root.to_owned()]))
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        });
    let mut session = Session::new("c-diagnostics", Arc::new(agent));
    let (lsp, probe) = fixture(root, missing, timeout);
    session.lsp = Some(lsp);
    (session, probe)
}

async fn dispatch(s: &Session, name: &str, args: Value, cancel: &CancellationToken) -> String {
    let call = ToolCall {
        kind: "function".to_owned(),
        id: format!("case-{}", s.messages().len()),
        function: FunctionCall {
            name: name.to_owned(),
            arguments: args.to_string(),
        },
    };
    s.record(Message::assistant("").with_tool_calls([call.clone()]));
    let (out, code, disposition) = s.run_tool("turn", call, cancel).await.unwrap();
    assert!(code.is_none_or(|v| v == 0), "{name}: {out}");
    assert!(
        !matches!(
            disposition,
            ToolRunDisposition::DispatchFailed | ToolRunDisposition::DispatchCancelled
        ),
        "{name}: {out}"
    );
    assert_eq!(
        s.messages().last().unwrap().content.as_deref(),
        Some(out.as_str())
    );
    out
}

#[tokio::test]
async fn three_real_edits_report_versioned_new_errors_clear_and_reuse_the_session_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("demo.c"), "KEEP\r\nint x; /* 🐟 */\r\n").unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let c = CancellationToken::new();
    assert_eq!(probe.launches.load(Ordering::SeqCst), 0);
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"ignored.txt","content":"unchanged frontend"}),
        &c,
    )
    .await;
    assert!(!out.contains("LSP"));
    assert_eq!(probe.launches.load(Ordering::SeqCst), 0);

    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":"KEEP\r\nint x; /* 🐟 */\r\nBAD\r\n"}),
        &c,
    )
    .await;
    assert!(out.contains("demo.c:3:1-3:2 error: found BAD"), "{out}");
    assert!(
        !out.contains("found KEEP") && !out.contains("STALE"),
        "{out}"
    );

    let out = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"demo.c","old_string":"BAD","new_string":"ok"}),
        &c,
    )
    .await;
    assert!(
        out.contains("0 new, 1 cleared") && !out.contains("STALE"),
        "{out}"
    );

    let out=dispatch(&s,"apply_patch",json!({"input":"*** Begin Patch\n*** Update File: demo.c\n@@\n-ok\n+BAD\n*** Add File: extra.c\n+BAD\n*** End Patch"}),&c).await;
    assert!(
        out.contains("demo.c:3:1-3:2 error: found BAD")
            && out.contains("extra.c:1:1-1:2 error: found BAD")
            && !out.contains("STALE"),
        "{out}"
    );
    assert_eq!(probe.launches.load(Ordering::SeqCst), 1);
    let versions = probe.versions.lock().unwrap().clone();
    assert!(
        versions.len() >= 5 && versions.windows(2).all(|v| v[0] < v[1]),
        "{versions:?}"
    );
    s.lsp.as_ref().unwrap().shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while probe.closed.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(s.lsp.as_ref().unwrap().observer().is_none());
}

fn hang_args(name: &str, marker: &str) -> Value {
    match name {
        "write_file" => json!({"path":"test.c","content":format!("{marker}\nkeep\n")}),
        "edit_file" => json!({"file_path":"test.c","old_string":"OK","new_string":marker}),
        "apply_patch" => {
            json!({"input":format!("*** Begin Patch\n*** Update File: test.c\n@@\n-OK\n+{marker}\n*** End Patch")})
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn missing_timed_out_and_cancelled_diagnostics_leave_all_three_edits_committed() {
    for name in ["write_file", "edit_file", "apply_patch"] {
        for case in ["missing", "timeout", "cancel", "changed"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let file = root.join("test.c");
            std::fs::write(&file, "OK\nkeep\n").unwrap();
            let (s, probe) = session(
                &root,
                case == "missing",
                Duration::from_secs(if case == "timeout" { 1 } else { 8 }),
            );
            let c = CancellationToken::new();
            let collect = dispatch(
                &s,
                name,
                hang_args(
                    name,
                    if case == "changed" {
                        "RACE BAD"
                    } else {
                        "HANG"
                    },
                ),
                &c,
            );
            let trigger = async {
                if case == "cancel" || case == "changed" {
                    tokio::time::timeout(Duration::from_secs(15), probe.stalled.notified())
                        .await
                        .unwrap();
                    if case == "changed" {
                        std::fs::write(&file, "user edit\n").unwrap();
                        probe.resume.notify_one();
                    } else {
                        c.cancel();
                    }
                }
            };
            let (out, ()) = tokio::join!(collect, trigger);
            assert!(
                out.contains("LSP diagnostics unavailable") && out.contains("edit kept"),
                "{name}/{case}: {out}"
            );
            if case == "changed" {
                assert!(
                    !out.contains("found BAD")
                        && !out.contains("cancelled")
                        && !out.contains("timed out"),
                    "{out}"
                );
            }
            if case == "cancel" {
                assert!(out.contains("cancelled"), "{out}");
            }
            if case == "timeout" {
                assert!(
                    out.contains(
                        "[LSP diagnostics unavailable: language server timed out; edit kept]"
                    ),
                    "{out}"
                );
                let timing = out.lines().last().unwrap();
                assert!(timing.starts_with("[LSP timeout timing (ms): "), "{out}");
                assert!(
                    !timing.contains("test.c") && !timing.contains("HANG"),
                    "{out}"
                );
            } else {
                assert!(!out.contains("timeout timing"), "{out}");
            }
            let expected = if case == "changed" {
                "user edit\n"
            } else {
                "HANG\nkeep\n"
            };
            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                expected,
                "{name}/{case}"
            );
        }
    }
}

#[tokio::test]
async fn bounds_new_diagnostics_and_does_not_follow_an_uncommitted_or_unrelated_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let c = CancellationToken::new();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"many.c","content":"BAD\n".repeat(12)}),
        &c,
    )
    .await;
    assert!(
        out.contains("12 new") && out.matches("error: found BAD").count() == 8,
        "{out}"
    );
    let n = probe.versions.lock().unwrap().len();
    let out = dispatch(&s, "read_file", json!({"path":"many.c"}), &c).await;
    assert!(!out.contains("LSP"));
    assert_eq!(n, probe.versions.lock().unwrap().len());
}

#[tokio::test]
async fn prepending_lines_preserves_duplicate_errors_and_tracks_occurrences() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let file = root.join("same.c");
    std::fs::write(&file, "int a; // BAD\nint b; // BAD\n").unwrap();
    for (content, expected) in [
        (
            "// harmless\n\nint a; // BAD\nint b; // BAD\n",
            "0 new, 0 cleared",
        ),
        (
            "// harmless\n\nint a; // BAD\n \t\n/* spacing only */\n\nint b; // BAD\n",
            "0 new, 0 cleared",
        ),
        (
            "// harmless\n\nint a; // BAD\nint c; // BAD\nint b; // BAD\n",
            "1 new, 0 cleared",
        ),
        (
            "\nint a; // BAD\nint c;\nint b; // BAD\n",
            "0 new, 1 cleared",
        ),
    ] {
        let result = dispatch(
            &s,
            "write_file",
            json!({"path":"same.c","content":content}),
            &cancel,
        )
        .await;
        assert!(result.contains(expected), "{result}");
    }
}

#[tokio::test]
async fn earlier_patch_file_changed_while_the_later_file_is_pending_is_not_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let command = json!({"input":"*** Begin Patch\n*** Add File: a.c\n+BAD\n*** Add File: b.c\n+RACE BAD\n*** End Patch"});
    let collect = dispatch(&s, "apply_patch", command, &cancel);
    let replace = async {
        tokio::time::timeout(Duration::from_secs(3), probe.stalled.notified())
            .await
            .unwrap();
        std::fs::write(root.join("a.c"), "new user content\n").unwrap();
        probe.resume.notify_one();
    };
    let (out, ()) = tokio::join!(collect, replace);
    assert!(
        out.contains("LSP diagnostics unavailable") && !out.contains("found BAD"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.c")).unwrap(),
        "new user content\n"
    );
}

#[tokio::test]
async fn nested_admitted_headers_use_virtual_uris_and_change_the_server_epoch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("inc")).unwrap();
    std::fs::write(root.join("api.h"), "#include \"inc/value.h\"\n").unwrap();
    std::fs::write(root.join("inc/value.h"), "int from_first_epoch;\n").unwrap();
    let (s, p) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let main = "#include \"api.h\"\nint a;";
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":main}),
        &cancel,
    )
    .await;
    assert!(out.contains("0 new, 0 cleared"), "{out}");
    assert_eq!(p.launches.load(Ordering::SeqCst), 1);
    std::fs::write(root.join("inc/value.h"), "int from_second_epoch;\n").unwrap();
    let out = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"demo.c","old_string":"int a;","new_string":"int b;"}),
        &cancel,
    )
    .await;
    assert!(out.contains("0 new, 0 cleared"), "{out}");
    assert_eq!(p.launches.load(Ordering::SeqCst), 2);
    {
        let received = p.received.lock().unwrap().clone();
        assert!(received
            .iter()
            .all(|(uri, _)| uri.contains("/__oms_c_lsp_buffers/")
                && !uri.contains(root.to_str().unwrap())));
        assert!(["from_first_epoch", "from_second_epoch"]
            .iter()
            .all(|expected| received
                .iter()
                .any(|(uri, text)| uri.ends_with("/inc/value.h") && text.contains(expected))));
    }
    let stalled = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"demo.c","old_string":"int b;","new_string":"RACE BAD"}),
        &cancel,
    );
    let mutate = async {
        tokio::time::timeout(Duration::from_secs(3), p.stalled.notified())
            .await
            .unwrap();
        std::fs::write(root.join("inc/value.h"), "int changed_while_waiting;\n").unwrap();
        p.resume.notify_one();
    };
    let (out, ()) = tokio::join!(stalled, mutate);
    assert!(
        out.contains("LSP diagnostics unavailable") && !out.contains("found BAD"),
        "{out}"
    );
}

#[tokio::test]
async fn multiply_linked_header_is_not_read_or_sent_and_the_edit_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let benign = root.join("sample.txt");
    std::fs::write(&benign, "harmless test fixture").unwrap();
    std::fs::hard_link(&benign, root.join("alias.h")).unwrap();
    let (s, p) = session(&root, false, Duration::from_secs(5));
    let content = "#include \"alias.h\"\nint a;\n";
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":content}),
        &CancellationToken::new(),
    )
    .await;
    assert!(
        out.contains("LSP diagnostics unavailable") && out.contains("edit kept"),
        "{out}"
    );
    assert_eq!(p.launches.load(Ordering::SeqCst), 0);
    assert!(p.received.lock().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        content
    );
}

#[tokio::test]
async fn foreground_interrupt_stops_diagnostics_after_commit_and_recovers_next_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, p) = session(&root, false, Duration::from_secs(15));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let sub = client::Submitter::new(tx);
    let s = Arc::new(s.with_submitter(sub.clone()));
    let engine = tokio::spawn({
        let s = Arc::clone(&s);
        async move { crate::engine::EngineImpl::Builtin.main_loop(s, rx).await }
    });
    assert!(!s.set_busy());
    let cancel = s.active_cancel_token().unwrap();
    let collect = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":"HANG\n"}),
        &cancel,
    );
    let escape = async {
        p.stalled.notified().await;
        sub.interrupt(); // same frontend operation as Esc in a busy TUI
    };
    let (out, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(collect, escape)
    })
    .await
    .unwrap();
    assert!(
        out.contains("cancelled") && out.contains("edit kept"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        "HANG\n"
    );
    s.unset_busy();
    std::fs::write(root.join("demo.c"), "ok\n").unwrap();
    let reboot = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":"BAD\n"}),
        &CancellationToken::new(),
    )
    .await;
    assert!(
        reboot.contains("1 new") && p.launches.load(Ordering::SeqCst) == 2,
        "{reboot}"
    );
    sub.submit(Op::End);
    engine.await.unwrap();
}

#[tokio::test]
async fn a_large_new_report_keeps_eight_warning_rows_across_the_whole_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    let patch = format!(
        "*** Begin Patch\n*** Add File: a.c\n{}*** Add File: z.c\n{}*** End Patch",
        "+#warning KEEP\n".repeat(300),
        "+#warning KEEP\n".repeat(10)
    );
    let out = dispatch(
        &s,
        "apply_patch",
        json!({"input":patch}),
        &CancellationToken::new(),
    )
    .await;
    assert!(out.contains("a.c: current report truncated (44 entries omitted); at least 256 new; cleared not determined; showing 8 of 256 confirmed rows"), "{out}");
    assert!(
        out.contains("z.c: 10 new, 0 cleared; showing 0 of 10 confirmed rows"),
        "{out}"
    );
    assert_eq!(out.matches("warning: found KEEP").count(), 8, "{out}");
}

#[tokio::test]
async fn a_partial_baseline_never_promotes_a_shifted_tail_duplicate_to_new() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("tail.c"), "int clean;\n").unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let c = CancellationToken::new();
    let first = format!("{}BAD\n", "#warning KEEP\n".repeat(299));
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"tail.c","content":first}),
        &c,
    )
    .await;
    assert!(
        out.contains("at least 256 new") && out.matches("warning: found KEEP").count() == 8,
        "{out}"
    );
    // The BAD in the unseen tail moves into the sample, and both reports
    // overflow. The before version is reused from the session cache.
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"tail.c","content":format!("BAD\n{}", "#warning KEEP\n".repeat(299))}),
        &c,
    )
    .await;
    assert!(out.contains("baseline truncated (44 entries omitted); current report truncated (44 entries omitted); new and cleared not determined"), "{out}");
    assert!(
        !out.contains("found BAD") && !out.contains("found KEEP"),
        "{out}"
    );
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"tail.c","content":"BAD\n"}),
        &c,
    )
    .await;
    assert!(
        out.contains("baseline truncated (44 entries omitted); new and cleared not determined")
            && !out.contains("found BAD"),
        "{out}"
    );
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"tail.c","content":"int fixed;\n"}),
        &c,
    )
    .await;
    assert!(out.contains("0 new, 1 cleared"), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_partial_report_only_adds_duplicates_if_every_old_occurrence_is_accounted_for() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let c = CancellationToken::new();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    let before = "int a; // KEEP\nint b; // KEEP\n";
    // Truly novel BAD is provable; reformatted KEEP occurrences might be old.
    std::fs::write(root.join("format.c"), before).unwrap();
    let changed = format!(
        "/* notes */\n   int a; // KEEP\n\n   int b; // KEEP\n{}",
        "BAD\n".repeat(298)
    );
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"format.c","content":changed}),
        &c,
    )
    .await;
    assert!(
        out.contains("at least 254 new")
            && !out.contains("found KEEP")
            && out.matches("error: found BAD").count() == 8,
        "{out}"
    );
    // Conversely, reserve both unchanged occurrences first; all remaining
    // same-message diagnostics in the retained sample really are additional.
    std::fs::write(root.join("append.c"), before).unwrap();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"append.c","content":format!("{before}{}", "#warning KEEP\n".repeat(298))}),
        &c,
    )
    .await;
    assert!(
        out.contains("at least 254 new")
            && out.contains("append.c:3:1-3:2 warning")
            && out.matches("warning: found KEEP").count() == 8,
        "{out}"
    );
}

#[tokio::test]
async fn a_mixed_source_header_patch_compares_both_real_epochs_and_reports_the_reverse() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    std::fs::write(root.join("api.h"), "int answer(void);\n").unwrap();
    std::fs::write(
        root.join("use.c"),
        "#include \"api.h\"\nint run(void) {return answer();}\n",
    )
    .unwrap();
    let cancel = CancellationToken::new();
    for (before, after, comment, expected) in [
        ("answer", "alternative", "// one", "1 new, 0 cleared"),
        ("alternative", "answer", "// two", "0 new, 1 cleared"),
    ] {
        let patch = format!("*** Begin Patch\n*** Update File: api.h\n@@\n-int {before}(void);\n+int {after}(void);\n*** Update File: use.c\n@@\n-{line}\n+{comment}\n+{line}\n*** End Patch", line = "int run(void) {return answer();}");
        let out = dispatch(&s, "apply_patch", json!({"input":patch}), &cancel).await;
        assert!(out.contains(&format!("[LSP use.c: {expected}]")), "{out}");
        assert!(out.contains("[LSP api.h: 0 new, 0 cleared]"), "{out}");
        assert_eq!(
            out.contains("error: undeclared function 'answer'"),
            before == "answer",
            "{out}"
        );
    }
    assert_eq!(probe.launches.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn edited_header_standalone_reports_its_own_occurrences_after_all_dependencies_open() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("z.h"), "int helper(void);\n").unwrap();
    let (s, p) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let content = "#include \"z.h\"\nint first; // BAD\nint second; // BAD\n";
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"a.h","content":content}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("[LSP a.h: 2 new, 0 cleared]")
            && out.contains("a.h:2:1-2:2 error: found BAD")
            && out.contains("a.h:3:1-3:2 error: found BAD")
            && !out.contains("file not found")
            && !out.contains("STALE"),
        "{out}"
    );
    // Initial diagnostics of a.h must be ignored; z.h is opened before
    // the second, exact-content a.h diagnostic request.
    let received = p.received.lock().unwrap().clone();
    assert_eq!(received.len(), 3);
    assert!(
        received[0].0.ends_with("/a.h")
            && received[1].0.ends_with("/z.h")
            && received[2].0.ends_with("/a.h")
    );
    assert_eq!(received[0].1, received[2].1);
    let out = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"a.h","old_string":"int first; // BAD","new_string":"int first;"}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("[LSP a.h: 0 new, 1 cleared]") && !out.contains("STALE"),
        "{out}"
    );
    assert_eq!(p.launches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unresolved_rechecked_header_blocks_even_an_empty_parent_diagnostic_set() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    std::fs::write(
        root.join("view.h"),
        "#include <oms_uninstalled_sdk_detail.h>\n",
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let src = "#include \"view.h\"\nint main(void) { return 0; }\n";
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"coverage.c","content":src}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("local or installed header outside the bounded compiler view")
            && !out.contains(" new,")
            && !out.contains("cleared"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("coverage.c")).unwrap(),
        src
    );
    let sent = probe.received.lock().unwrap();
    assert_eq!(
        sent.iter()
            .filter(|(uri, _)| uri.ends_with("/view.h"))
            .count(),
        2
    );
    assert!(!sent.iter().any(|(uri, _)| uri.ends_with("/coverage.c")));
    drop(sent);
}

#[tokio::test]
async fn mixed_new_header_and_source_preserve_same_range_occurrences_and_required_overlay() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    // api.h is alphabetically first. A prior Missing header must not be
    // closed after its admission; otherwise use.c loses answer().
    let patch = "*** Begin Patch\n*** Add File: api.h\n+int answer(void); // BAD\n*** Add File: use.c\n+#include \"api.h\" // BAD\n+int run(void) {return answer();}\n*** End Patch";
    let out = dispatch(
        &s,
        "apply_patch",
        json!({"input":patch}),
        &CancellationToken::new(),
    )
    .await;
    assert!(
        out.contains("[LSP api.h: 1 new, 0 cleared]")
            && out.contains("api.h:1:1-1:2 error: found BAD")
            && out.contains("[LSP use.c: 1 new, 0 cleared]")
            && out.contains("use.c:1:1-1:2 error: found BAD")
            && !out.contains("undeclared function")
            && !out.contains("STALE"),
        "{out}"
    );
}

#[tokio::test]
async fn header_reparse_dependency_race_and_unsupported_include_leave_edits_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("z.h"), "int trusted(void);\n").unwrap();
    let (s, p) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let unsupported = "#include UNSUPPORTED_MACRO\nint a; // BAD\n";
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"macro.h","content":unsupported}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("LSP diagnostics unavailable")
            && out.contains("bounded compiler view")
            && !out.contains("found BAD"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("macro.h")).unwrap(),
        unsupported
    );
    assert_eq!(p.launches.load(Ordering::SeqCst), 0);

    let content = "#include \"z.h\"\nint target; // HEADERWAIT BAD\n";
    let edit = dispatch(
        &s,
        "write_file",
        json!({"path":"a.h","content":content}),
        &cancel,
    );
    let race = async {
        tokio::time::timeout(Duration::from_secs(3), p.stalled.notified())
            .await
            .unwrap();
        std::fs::write(root.join("z.h"), "int changed(void);\n").unwrap();
        p.resume.notify_one();
    };
    let (out, ()) = tokio::join!(edit, race);
    assert!(
        out.contains("source or header changed during diagnostics")
            && out.contains("edit kept")
            && !out.contains("found BAD"),
        "{out}"
    );
    assert_eq!(std::fs::read_to_string(root.join("a.h")).unwrap(), content);
}

#[tokio::test]
async fn header_and_source_share_the_eight_file_and_row_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    let mut patch = String::from("*** Begin Patch\n");
    for n in 0..9 {
        let extension = if n % 2 == 0 { "h" } else { "c" };
        use std::fmt::Write as _;
        writeln!(&mut patch, "*** Add File: {n}.{extension}\n+int a; // BAD").unwrap();
    }
    patch.push_str("*** End Patch");
    let out = dispatch(
        &s,
        "apply_patch",
        json!({"input":patch}),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(out.matches("error: found BAD").count(), 8, "{out}");
    assert!(
        out.contains("additional files not checked (per-edit limit)") && !out.contains("[LSP 8.h:"),
        "{out}"
    );
    for path in ["0.h", "1.c", "2.h", "3.c", "4.h", "5.c", "6.h", "7.c"] {
        assert!(
            out.contains(&format!("[LSP {path}: 1 new, 0 cleared]")),
            "{out}"
        );
    }
}

#[tokio::test]
async fn default_eligible_writes_report_missing_server_without_touching_unsupported_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let agent = AgentState::new(LlmClient::new_null(), &root)
        .with_policy(Policy::workspace_write([root.clone()]))
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        })
        .with_approved_rules(super::trusted_repos::ensure_trusted(&root, "default-c").unwrap());
    let mut s = Session::new("default-c", Arc::new(agent));
    let calls = Arc::new(AtomicUsize::new(0));
    s.lsp = crate::lsp::tests::missing_default(&s.agent_state(), Arc::clone(&calls));
    assert!(s.lsp.is_some());
    let cancel = CancellationToken::new();
    let non_c = dispatch(
        &s,
        "write_file",
        json!({"path":"only.txt","content":"ok"}),
        &cancel,
    )
    .await;
    assert!(!non_c.contains("LSP") && calls.load(Ordering::SeqCst) == 0);
    let content = "#include \"missing-local.h\"\nint x;\n";
    let source = dispatch(
        &s,
        "write_file",
        json!({"path":"test.c","content":content}),
        &cancel,
    )
    .await;
    assert!(
        source.contains("installed language server unavailable") && source.contains("edit kept"),
        "{source}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(root.join("test.c")).unwrap(),
        content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn deleting_a_c_leaf_alias_keeps_the_pointee_and_other_source_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let original = "int original; // KEEP\n";
    let target = root.join("real.c");
    let alias = root.join("alias.c");
    std::fs::write(&target, original).unwrap();
    std::os::unix::fs::symlink("real.c", &alias).unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let patch = "*** Begin Patch\n*** Delete File: alias.c\n*** Add File: other.c\n+int another; // BAD\n*** End Patch";
    let out = dispatch(&s, "apply_patch", json!({"input":patch}), &cancel).await;
    assert!(
        out.contains("[LSP alias.c: deleted]")
            && out.contains("[LSP other.c: 1 new, 0 cleared]")
            && out.contains("other.c:1:1-1:2 error: found BAD")
            && !out.contains("[LSP real.c:")
            && !out.contains("found KEEP"),
        "{out}"
    );
    assert!(alias.symlink_metadata().is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
    assert!(probe
        .received
        .lock()
        .unwrap()
        .iter()
        .all(|(uri, _)| uri.ends_with("/other.c")));

    // Writing the actual file and unlinking its alias in one operation must
    // also keep two distinct receipts, even when the write comes first.
    std::os::unix::fs::symlink("real.c", &alias).unwrap();
    let patch = "*** Begin Patch\n*** Update File: real.c\n@@\n-int original; // KEEP\n+int original; // BAD\n*** Delete File: alias.c\n*** End Patch";
    let out = dispatch(&s, "apply_patch", json!({"input":patch}), &cancel).await;
    assert!(
        out.contains("[LSP alias.c: deleted]")
            && out.contains("[LSP real.c: 1 new, 1 cleared]")
            && out.contains("real.c:1:1-1:2 error: found BAD"),
        "{out}"
    );
    assert!(alias.symlink_metadata().is_err());
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "int original; // BAD\n"
    );
}

#[tokio::test]
async fn oversized_and_non_utf8_c_receipts_do_not_discard_a_valid_sibling_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let invalid = root.join("invalid.c");
    std::fs::write(&invalid, [0xff, 0xfe]).unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let large = format!("/*{}*/", "x".repeat(256 * 1024));
    let patch = format!("*** Begin Patch\n*** Add File: huge.c\n+{large}\n*** Add File: invalid.c\n+#include UNKNOWN_HEADER_MACRO\n+int unreportable; // BAD\n*** Add File: small.c\n+int ok; // BAD\n*** End Patch");
    let out = dispatch(
        &s,
        "apply_patch",
        json!({"input":patch}),
        &CancellationToken::new(),
    )
    .await;
    assert!(
        out.contains("[LSP huge.c: diagnostics unavailable; bounded UTF-8 snapshots required]")
            && out.contains(
                "[LSP invalid.c: diagnostics unavailable; bounded UTF-8 snapshots required]"
            )
            && out.contains("[LSP small.c: 1 new, 0 cleared]")
            && out.contains("small.c:1:1-1:2 error: found BAD")
            && !out.contains("source or header changed during diagnostics"),
        "{out}"
    );
    assert_eq!(out.matches("error: found BAD").count(), 1, "{out}");
    assert_eq!(
        std::fs::read_to_string(root.join("huge.c")).unwrap(),
        format!("{large}\n")
    );
    assert_eq!(
        std::fs::read_to_string(&invalid).unwrap(),
        "#include UNKNOWN_HEADER_MACRO\nint unreportable; // BAD\n"
    );
    assert!(probe
        .received
        .lock()
        .unwrap()
        .iter()
        .all(|(uri, _)| uri.ends_with("/small.c")));
}

#[tokio::test]
async fn deferred_headless_default_keeps_edits_with_bounded_prompt_verification() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::File::create(root.join("CLAUDE.md"))
        .unwrap()
        .set_len((crate::project_instructions::LIMIT + 1) as u64)
        .unwrap();
    let agent = AgentState::new(LlmClient::new_null(), &root)
        .with_policy(Policy::workspace_write([root.clone()]))
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        })
        .with_approved_rules(trusted_repos::headless_rules(&root, "deferred-fixture").unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let mut s = Session::new("deferred-fixture", Arc::new(agent));
    s.lsp = crate::lsp::tests::missing_default(&s.agent_state, Arc::clone(&calls));
    let cancel = CancellationToken::new();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"plain.txt","content":"ok"}),
        &cancel,
    )
    .await;
    assert!(!out.contains("LSP"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"main.c","content":"int x;"}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("workspace trust could not be verified") && out.contains("edit kept"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("main.c")).unwrap(),
        "int x;"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn c_dependency_projection_ignores_comments_and_literal_inactive_branches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("left.h"),
        "#if 0\n#include \"unused.h\"\n#elif 1\n#inc\\\nlude \"leaf.h\"\n#endif\n",
    )
    .unwrap();
    std::fs::write(root.join("right.h"), "int right(void);\n").unwrap();
    std::fs::write(root.join("leaf.h"), "int leaf(void);\n").unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    let content = concat!(
        "/*\n#include \"unused.h\"\n*/\n",
        "// spliced comment \\\n#include \"unused.h\"\n",
        "#if 0 /* definitely inactive */\n#if UNKNOWN\n#include HEADER_MACRO\n#endif\n",
        "#elif 1\n#if UNKNOWN\n#inc\\\nlude /*\ncomment */ \"left.h\"\n",
        "#else\n#include \"right.h\"\n#endif\n",
        "#else\n#include \"unused.h\"\n#endif\n",
        "const char *example = \"/* #include \\\"ignored.h\\\" __has_include\"; char q = '\\'';\n",
        "int run(void) {return BAD;}\n",
    );
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"project.c","content":content}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("[LSP project.c: 1 new, 0 cleared]")
            && out.contains("error: found BAD")
            && !out.contains("diagnostics unavailable")
            && !out.contains("STALE"),
        "{out}"
    );
    let received = probe.received.lock().unwrap().clone();
    for header in ["/leaf.h", "/left.h", "/right.h"] {
        assert!(
            received.iter().any(|(uri, _)| uri.ends_with(header)),
            "{header}"
        );
    }
    assert!(!received.iter().any(|(uri, _)| uri.ends_with("/unused.h")));
}

#[tokio::test]
async fn c_dependency_projection_still_refuses_possible_missing_or_macro_includes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    for (name, content) in [
        ("true.c", "#if 1\n#include \"unused.h\"\n#endif\nint run(void) {return BAD;}\n"),
        ("unknown.c", "#if UNKNOWN\n#include \"unused.h\"\n#endif\nint run(void) {return BAD;}\n"),
        ("macro.c", "#if 0\n#elif UNKNOWN\n#inc\\\nlude HEADER_MACRO\n#endif\nint run(void) {return BAD;}\n"),
        ("broken.c", "#if 0\n#include \"unused.h\"\n#else\n#else\n#endif\n"),
        ("quoted.c", "#include \"unterminated\nint run(void) {return BAD;}\n"),
        ("angle.c", "#include <unterminated\nint run(void) {return BAD;}\n"),
    ] {
        let out = dispatch(&s, "write_file", json!({"path":name,"content":content}), &cancel).await;
        assert!(out.contains("LSP diagnostics unavailable") && out.contains("edit kept") && !out.contains("found BAD"), "{out}");
        assert_eq!(std::fs::read_to_string(root.join(name)).unwrap(), content);
    }
    assert_eq!(probe.launches.load(Ordering::SeqCst), 0);
}

// Use all three real editor entry points, including a patch to the malformed
// file. Both the deterministic stdio peer and the native clangd test reuse
// these exact syntax fixtures.
const SYNTAX_FIXTURES: [(&str, &str, &str); 3] = [
    (
        "syntax-string.c",
        crate::lsp::tests::SYNTAX_STRING_GOOD,
        crate::lsp::tests::SYNTAX_STRING_BAD,
    ),
    (
        "syntax-comment.c",
        crate::lsp::tests::SYNTAX_COMMENT_GOOD,
        crate::lsp::tests::SYNTAX_COMMENT_BAD,
    ),
    (
        "syntax-guard.h",
        crate::lsp::tests::SYNTAX_GUARD_GOOD,
        crate::lsp::tests::SYNTAX_GUARD_BAD,
    ),
];

async fn syntax_edit_roundtrip(
    s: &Session,
    cancel: &CancellationToken,
    path: &str,
    good: &str,
    malformed: &str,
) -> (String, String) {
    let clean = dispatch(s, "write_file", json!({"path":path,"content":good}), cancel).await;
    assert!(
        clean.contains(&format!("[LSP {path}: 0 new, 0 cleared]")),
        "{clean}"
    );
    let introduced = dispatch(
        s,
        "edit_file",
        json!({"file_path":path,"old_string":good,"new_string":malformed}),
        cancel,
    )
    .await;
    let mut patch = format!("*** Begin Patch\n*** Update File: {path}\n@@\n");
    use std::fmt::Write as _;
    for line in malformed.lines() {
        writeln!(&mut patch, "-{line}").unwrap();
    }
    for line in good.lines() {
        writeln!(&mut patch, "+{line}").unwrap();
    }
    patch.push_str("*** End Patch");
    let repaired = dispatch(s, "apply_patch", json!({"input":patch}), cancel).await;
    (introduced, repaired)
}

#[tokio::test]
async fn ordinary_malformed_c_literals_and_comments_reach_the_compiler_and_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (s, _) = session(&root, false, Duration::from_secs(5));
    let cancel = CancellationToken::new();
    for (path, good, malformed) in SYNTAX_FIXTURES {
        let (introduced, repaired) =
            syntax_edit_roundtrip(&s, &cancel, path, good, malformed).await;
        assert!(
            introduced.contains(&format!("[LSP {path}: 1 new, 0 cleared]"))
                && introduced.contains("error: unterminated")
                && !introduced.contains("diagnostics unavailable"),
            "{introduced}"
        );
        assert!(
            repaired.contains(&format!("[LSP {path}: 0 new, 1 cleared]"))
                && !repaired.contains("diagnostics unavailable"),
            "{repaired}"
        );
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), good);
    }
}

#[tokio::test]
async fn inactive_malformed_includes_and_utf8_ucn_guards_admit_possible_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("guard.h"),
        "#ifndef HELLO_世界\n#define HELLO_世界\nint a;\n#endif\n",
    )
    .unwrap();
    std::fs::write(root.join("other.h"), "int a;\n").unwrap();
    let (s, probe) = session(&root, false, Duration::from_secs(5));
    let content = concat!(
        "#if 0\n#include <missing\n#include \"missing\n#if\n#include UNKNOWN_MACRO\n#endif\n#endif\n",
        "#ifndef HELLO_\\u4E16\\u754C\n#include \"guard.h\"\n#else\n#include \"other.h\"\n#endif\n",
        "int value(void) {return BAD;}\n"
    );
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"guards.c","content":content}),
        &CancellationToken::new(),
    )
    .await;
    assert!(
        out.contains("[LSP guards.c: 1 new, 0 cleared]") && out.contains("error: found BAD"),
        "{out}"
    );
    let received = probe.received.lock().unwrap().clone();
    for header in ["/guard.h", "/other.h"] {
        assert!(
            received.iter().any(|(uri, _)| uri.ends_with(header)),
            "{header}"
        );
    }
}

#[tokio::test]
async fn only_a_successful_trusted_edit_with_a_confirmed_missing_server_offers_guidance() {
    use crate::agent::EventSender;
    for (state, trusted, valid, expected) in [
        ("missing", true, true, true),
        ("missing_backend_rejected", true, true, false),
        ("missing", true, false, false),
        ("missing", false, true, false),
        ("unsafe", true, true, false),
        ("unsupported", true, true, false),
        ("unavailable", true, true, false),
        ("launch", true, true, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut agent = AgentState::new(LlmClient::new_null(), &root)
            .with_policy(Policy::workspace_write([root.clone()]))
            .with_event_sender(EventSender::Frontend(tx))
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                module_activation_flags: Default::default(),
            });
        if trusted {
            agent = agent.with_approved_rules(
                trusted_repos::ensure_trusted(&root, "diagnostic-offer").unwrap(),
            );
        }
        let mut s = Session::new("diagnostic-offer", Arc::new(agent));
        s.lsp = crate::lsp::tests::status_fixture(&s.agent_state, state);
        let (name, args) = if valid {
            ("write_file", json!({"path":"demo.py","content":"x=1"}))
        } else {
            (
                "edit_file",
                json!({"file_path":"demo.py","old_string":"absent","new_string":"x=1"}),
            )
        };
        let call = ToolCall {
            kind: "function".into(),
            id: "test-edit".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.to_string(),
            },
        };
        s.record(Message::assistant("").with_tool_calls([call.clone()]));
        s.run_tool("turn", call, &CancellationToken::new())
            .await
            .unwrap();
        let mut end = false;
        while let Ok((event, details)) = rx.try_recv() {
            if matches!(event.msg, EventMsg::ToolCallEnd { .. }) {
                end = true;
                let shown: Vec<_> = details.diagnostic_servers_missing.iter().collect();
                assert_eq!(
                    shown.as_slice(),
                    if expected { &["ty"][..] } else { &[][..] },
                    "{state} {valid} {trusted}"
                );
            } else {
                assert!(details.diagnostic_servers_missing.iter().next().is_none());
            }
            let json = serde_json::to_string(&event).unwrap();
            assert!(!json.contains("diagnostic_servers_missing"));
        }
        assert!(end);
        assert_eq!(root.join("demo.py").is_file(), valid);
    }
}

#[test]
fn edit_and_shell_receipts_are_independent_and_hidden_from_generic_message_json() {
    use crate::client::message::{HistoricalShellReturn, ShellProcessObservation};
    let mut message = Message::tool_result("fixture", "raw output");
    let shell = HistoricalShellReturn {
        observed: ShellProcessObservation {
            tool: "bash",
            monitored_status: 0,
        },
        binding: "provider".into(),
        model: "model".into(),
    };
    let pristine_json = serde_json::to_value(&message).unwrap();
    message.set_historical_shell_return(Some(Box::new(shell)));
    message.set_edit_file_receipt(Some(Box::new(edit_receipt::EditReceipt::Withheld)));
    assert_eq!(
        message.historical_shell_return().unwrap().observed.tool,
        "bash"
    );
    assert_eq!(serde_json::to_value(&message).unwrap(), pristine_json);
    let encoded = serde_json::to_value(Record::message(message.clone())).unwrap();
    assert!(encoded.get("historical_shell_return").is_none());
    assert_eq!(encoded["edit_file_receipt"], json!({"state":"withheld"}));
    let Record::Message {
        message: restored, ..
    } = serde_json::from_value(encoded).unwrap()
    else {
        panic!()
    };
    assert!(restored.historical_shell_return().is_none());
    assert!(matches!(
        restored.edit_file_receipt(),
        Some(edit_receipt::EditReceipt::Withheld)
    ));
    message.set_historical_shell_return(None);
    assert!(matches!(
        message.edit_file_receipt(),
        Some(edit_receipt::EditReceipt::Withheld)
    ));
    assert!(message.historical_shell_return().is_none());
    assert!(matches!(
        message.take_edit_file_receipt().as_deref(),
        Some(edit_receipt::EditReceipt::Withheld)
    ));
    assert!(message.edit_file_receipt().is_none());
    assert_eq!(serde_json::to_value(&message).unwrap(), pristine_json);
}

fn assert_receipt_codec(saved: &Message, out: &str) {
    let original = serde_json::to_value(Record::message(saved.clone())).unwrap();
    assert!(original.get("edit_file_receipt").is_some());
    // A generic Message/plugin JSON cannot supply a local transcript hint.
    assert!(serde_json::to_value(saved)
        .unwrap()
        .get("edit_file_receipt")
        .is_none());
    let injected: Message = serde_json::from_value(original.clone()).unwrap();
    assert!(injected.edit_file_receipt().is_none());
    for bad in [
        json!("not a hint"),
        json!(null),
        json!({"state":"future-format"}),
    ] {
        let mut malformed = original.clone();
        malformed["edit_file_receipt"] = bad;
        let Record::Message { message, .. } = serde_json::from_value(malformed).unwrap() else {
            panic!()
        };
        assert_eq!(message.content.as_deref(), Some(out));
        assert!(matches!(
            message.edit_file_receipt(),
            Some(edit_receipt::EditReceipt::Withheld)
        ));
    }
    let mut legacy = original;
    legacy.as_object_mut().unwrap().remove("edit_file_receipt");
    let Record::Message { message, .. } = serde_json::from_value(legacy).unwrap() else {
        panic!()
    };
    assert!(message.edit_file_receipt().is_none());
}

/// Real native edit dispatch, event publication and transcript replay. The
/// deterministic stdio peer here exercises receipt/provenance, not acceptance
/// of any installed language server.
#[tokio::test]
async fn edit_receipt_preserves_clean_introduced_missing_and_timed_out_reports() {
    use crate::agent::EventSender;
    for (case, new, expected) in [
        ("clean", "GOOD", "0 new"),
        ("introduced", "BAD", "found BAD"),
        ("missing", "GOOD", "LSP diagnostics unavailable"),
        ("timeout", "HANG", "timed out"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agent = AgentState::new(LlmClient::new_null(), &root)
            .with_policy(Policy::workspace_write([root.clone()]))
            .with_event_sender(EventSender::Frontend(tx))
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                module_activation_flags: Default::default(),
            });
        let mut s = Session::new("edit-display-receipt", Arc::new(agent));
        s.lsp = Some(
            fixture(
                &root,
                case == "missing",
                Duration::from_secs(if case == "timeout" { 1 } else { 8 }),
            )
            .0,
        );
        std::fs::write(root.join("demo.c"), "before [LSP fake]\nOLD\nafter 🐟\n").unwrap();
        let args = json!({"file_path":"demo.c","old_string":"OLD","new_string":new});
        let arguments = args.to_string();
        let out = dispatch(&s, "edit_file", args, &CancellationToken::new()).await;
        let (id, live, hints) = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|(ev, hints)| {
                if let EventMsg::ToolCallEnd {
                    call_id, output, ..
                } = ev.msg
                {
                    Some((call_id, output, hints))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(out, live);
        let end = hints.edit_file_receipt_end(&id, &arguments, &out).unwrap();
        assert!(
            out[..end].contains("     1\tbefore [LSP fake]"),
            "{case}: {out}"
        );
        assert!(
            out[..end].contains(&format!("     2\t{new}")),
            "{case}: {out}"
        );
        assert!(out[end..].contains(expected), "{case}: {out}");
        assert_eq!(
            hints.edit_file_receipt_end("another", &arguments, &out),
            Some(0)
        );
        assert_eq!(hints.edit_file_receipt_end(&id, "{}", &out), Some(0));
        assert_eq!(
            hints.edit_file_receipt_end(&id, &arguments, &format!("{out} extra")),
            Some(0)
        );

        let path = s.transcript.path();
        let saved = s.messages().pop().unwrap();
        assert_eq!(saved.content.as_deref(), Some(out.as_str()));
        assert_receipt_codec(&saved, &out);
        let replay = transcript::history_events_with_annotations(path).unwrap();
        let (replay_out, replay_hint) = replay
            .into_iter()
            .find_map(|(_, ev, hints)| {
                if let EventMsg::ToolCallEnd { output, .. } = ev {
                    Some((output, hints))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(replay_out, out);
        assert_eq!(
            replay_hint.edit_file_receipt_end(&id, &arguments, &replay_out),
            Some(end)
        );
        assert!(replay_hint.diagnostic_servers_missing.is_empty());
        assert!(transcript::history_events(path)
            .unwrap()
            .iter()
            .any(|(_, e)| matches!(e, EventMsg::ToolCallEnd {output,..} if output == &out)));
    }
}
