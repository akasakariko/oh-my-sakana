//! Regression through the real tool dispatcher: dynamic headless prompts
//! cannot inherit an earlier tool call's diagnostic admission.
use super::*;

#[tokio::test]
async fn dynamic_headless_prompt_change_revokes_prior_peer_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let agent = AgentState::new(LlmClient::new_null(), &root)
        .with_policy(Policy::workspace_write([root.clone()]))
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        })
        .with_approved_rules(trusted_repos::headless_rules(&root, "dynamic-trust").unwrap());
    let mut s = Session::new("dynamic-trust", Arc::new(agent));
    let (lsp, probe) = crate::lsp::tests::deferred_fixture(&root);
    s.lsp = Some(lsp);
    let cancel = CancellationToken::new();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":"BAD"}),
        &cancel,
    )
    .await;
    assert!(out.contains("1 new") && out.contains("found BAD"), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 1);
    let messages = probe.received.lock().unwrap().len();
    assert!(messages > 0);
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"AGENTS.md","content":"unchecked synthetic fixture"}),
        &cancel,
    )
    .await;
    assert!(!out.contains("LSP"), "{out}");
    let out = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"demo.c","old_string":"BAD","new_string":"KEEP"}),
        &cancel,
    )
    .await;
    assert!(!out.contains("LSP"), "{out}");
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        "KEEP"
    );
    assert_eq!(probe.received.lock().unwrap().len(), messages);
    assert_eq!(probe.launches.load(Ordering::SeqCst), 1);

    // Trust can return without a new user setting; the retired peer must not
    // be reused, and the next fresh writer obtains a fresh baseline.
    std::fs::remove_file(root.join("AGENTS.md")).unwrap();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":"BAD"}),
        &cancel,
    )
    .await;
    assert!(out.contains("1 new") && out.contains("found BAD"), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn prompt_revocation_while_waiting_for_a_header_never_submits_the_next_header() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (mut s, _) = session(&root, false, Duration::from_secs(5));
    let (lsp, probe) = crate::lsp::tests::deferred_fixture(&root);
    s.lsp = Some(lsp);
    std::fs::write(root.join("a.h"), "RACE").unwrap();
    std::fs::write(root.join("z.h"), "int next_header;").unwrap();
    let source = "#include \"a.h\"\n#include \"z.h\"\nint x;";
    let cancel = CancellationToken::new();
    let pending = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":source}),
        &cancel,
    );
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(3), probe.stalled.notified())
            .await
            .unwrap();
        std::fs::write(root.join("AGENTS.md"), "unchecked synthetic fixture").unwrap();
        probe.resume.notify_one();
    };
    let (out, ()) = tokio::join!(pending, revoke);
    assert!(!out.contains("LSP"), "{out}");
    let received = probe.received.lock().unwrap();
    assert!(received.iter().any(|(uri, _)| uri.ends_with("/a.h")));
    assert!(!received
        .iter()
        .any(|(uri, _)| uri.ends_with("/z.h") || uri.ends_with("/demo.c")));
    drop(received);
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        source
    );
}

#[tokio::test]
async fn prompt_revocation_during_last_source_reply_precedes_final_snapshot_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (mut s, _) = session(&root, false, Duration::from_secs(5));
    let (lsp, probe) = crate::lsp::tests::deferred_fixture(&root);
    s.lsp = Some(lsp);
    let original_header = "int stable;";
    let changed_header = "int changed;";
    std::fs::write(root.join("stable.h"), original_header).unwrap();
    let source = "#include \"stable.h\"\nint x; // RACE BAD\n";
    let cancel = CancellationToken::new();
    let pending = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":source}),
        &cancel,
    );
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(3), probe.stalled.notified())
            .await
            .unwrap();
        // The only stalled reply is the final source's compiler findings.
        // Both revocation and a header change precede its delivery.
        std::fs::write(root.join("AGENTS.md"), "unchecked synthetic fixture").unwrap();
        std::fs::write(root.join("stable.h"), changed_header).unwrap();
        probe.resume.notify_one();
    };
    let (out, ()) = tokio::join!(pending, revoke);
    assert!(!out.contains("LSP"), "{out}");
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        source
    );
    assert_eq!(
        std::fs::read_to_string(root.join("stable.h")).unwrap(),
        changed_header
    );
    assert!(probe
        .received
        .lock()
        .unwrap()
        .iter()
        .any(|(uri, content)| uri.ends_with("/demo.c") && content == source));
    assert_eq!(probe.launches.load(Ordering::SeqCst), 1);

    // A restored admission may start a new peer, but never reuse the one
    // whose last response arrived after trust was revoked.
    std::fs::remove_file(root.join("AGENTS.md")).unwrap();
    std::fs::write(root.join("stable.h"), original_header).unwrap();
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"later.c","content":"#include \"stable.h\"\nint y; // BAD\n"}),
        &cancel,
    )
    .await;
    assert!(out.contains("1 new") && out.contains("found BAD"), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn compound_writer_revocation_is_sticky_even_if_prompt_is_removed_before_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    let (lsp, probe) = crate::lsp::tests::deferred_fixture(&root);
    let receipt = lsp.observer().unwrap();
    let first = root.join("first.c");
    let second = root.join("second.h");

    let pending = receipt.prepare(&first, &policy, b"int x;").unwrap();
    policy.confined_write(&first, b"int x;").unwrap();
    receipt.committed(pending);
    std::fs::write(root.join("AGENTS.md"), "unchecked synthetic fixture").unwrap();
    assert!(receipt.prepare(&second, &policy, b"int y;").is_none());
    policy.confined_write(&second, b"int y;").unwrap();
    std::fs::remove_file(root.join("AGENTS.md")).unwrap();

    let out = lsp
        .report(&receipt, &policy, &CancellationToken::new())
        .await;
    assert!(out.is_empty(), "{out}");
    assert_eq!(probe.launches.load(Ordering::SeqCst), 0);
    assert!(probe.received.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(first).unwrap(), "int x;");
    assert_eq!(std::fs::read_to_string(second).unwrap(), "int y;");
}
