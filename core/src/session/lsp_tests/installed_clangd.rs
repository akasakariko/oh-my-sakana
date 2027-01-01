//! Native product admission, using real compiler diagnostics and the ordinary
//! session's actual edit tools. There is no fallback to the framed test peer.
use super::*;
use crate::lsp::tests::installed_default;

#[tokio::test]
async fn installed_clangd_reports_real_c_edits_in_the_diagnostic_sandbox() {
    // A developer without clangd/namespace support can run the regular
    // suite. CI supplies its authenticated distribution's installed clangd
    // executable explicitly; once supplied, any diagnostic failure is fatal.
    let Some(program) = std::env::var_os("OMS_TEST_REQUIRED_CLANGD") else {
        return;
    };
    let program = Path::new(&program);
    assert!(program.is_absolute() && program.is_file(), "{program:?}");

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    let agent = AgentState::new(LlmClient::new_null(), &root)
        .with_policy(policy.clone())
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        })
        .with_approved_rules(
            super::super::trusted_repos::ensure_trusted(&root, "installed-c-diagnostics").unwrap(),
        );
    let mut s = Session::new("installed-c-diagnostics", Arc::new(agent));
    s.lsp = Some(
        installed_default(&s.agent_state(), program)
            .expect("default diagnostic launcher in approved workspace"),
    );

    std::fs::write(root.join("value.h"), "#define OMS_FIXTURE_VALUE 17\n").unwrap();
    let clean = "#include \"value.h\"\nint main(void) { return OMS_FIXTURE_VALUE; }\n";
    let cancel = CancellationToken::new();
    // Start with a *new* file. Otherwise an existing missing-header error
    // could cancel out of the before/after delta and evade this positive test.
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":clean}),
        &cancel,
    )
    .await;
    assert!(out.contains("[LSP demo.c: 0 new, 0 cleared]"), "{out}");

    let bad = clean.replace("OMS_FIXTURE_VALUE", "oms_native_missing_one");
    let out = dispatch(
        &s,
        "write_file",
        json!({"path":"demo.c","content":bad}),
        &cancel,
    )
    .await;
    assert!(
        out.contains("[LSP demo.c: 1 new, 0 cleared]")
            && out.contains("error:")
            && out.contains("oms_native_missing_one"),
        "{out}"
    );

    let out = dispatch(
        &s,
        "edit_file",
        json!({"file_path":"demo.c","old_string":"oms_native_missing_one","new_string":"OMS_FIXTURE_VALUE"}),
        &cancel,
    )
    .await;
    assert!(out.contains("[LSP demo.c: 0 new, 1 cleared]"), "{out}");
    assert_eq!(std::fs::read_to_string(root.join("demo.c")).unwrap(), clean);

    let replacement = clean.replace("OMS_FIXTURE_VALUE", "oms_native_missing_two");
    let patch = "*** Begin Patch\n*** Update File: demo.c\n@@\n-int main(void) { return OMS_FIXTURE_VALUE; }\n+int main(void) { return oms_native_missing_two; }\n*** Add File: second.c\n+#include \"value.h\"\n+int another(void) { return OMS_FIXTURE_VALUE; }\n*** End Patch";
    let out = dispatch(&s, "apply_patch", json!({"input":patch}), &cancel).await;
    assert!(
        out.contains("[LSP demo.c: 1 new, 0 cleared]")
            && out.contains("error:")
            && out.contains("oms_native_missing_two")
            && out.contains("[LSP second.c: 0 new, 0 cleared]"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("demo.c")).unwrap(),
        replacement
    );
    assert_eq!(
        std::fs::read_to_string(root.join("second.c")).unwrap(),
        "#include \"value.h\"\nint another(void) { return OMS_FIXTURE_VALUE; }\n"
    );
    check_header_edits(&s, &root, &cancel).await;
    check_inactive_dependencies(&s, &cancel).await;
    check_ordinary_syntax_errors(&s, &cancel).await;
    s.lsp.as_ref().unwrap().shutdown().await;
    assert!(s.lsp.as_ref().unwrap().observer().is_none());
}

// A header edited in isolation must compile as C, with its nested dependency
// in the private in-memory view rather than the host project filesystem.
async fn check_header_edits(s: &Session, root: &Path, cancel: &CancellationToken) {
    std::fs::write(root.join("z-native.h"), "#define OMS_HEADER_VALUE 17\n").unwrap();
    let content = "#include \"z-native.h\"\nint use_c_keyword(int * restrict value) { return *value + OMS_HEADER_VALUE + oms_native_header_missing; }\n";
    let out = dispatch(
        s,
        "write_file",
        json!({"path":"a-native.h","content":content}),
        cancel,
    )
    .await;
    assert!(
        out.contains("[LSP a-native.h: 1 new, 0 cleared]")
            && out.contains("a-native.h:2:")
            && out.contains("error:")
            && out.contains("oms_native_header_missing"),
        "{out}"
    );
    let out = dispatch(
        s,
        "edit_file",
        json!({"file_path":"a-native.h","old_string":"oms_native_header_missing","new_string":"1"}),
        cancel,
    )
    .await;
    assert!(out.contains("[LSP a-native.h: 0 new, 1 cleared]"), "{out}");
}

// Actual clangd must still diagnose the real C symbol after the projection
// discards missing dependencies that the preprocessor cannot reach.
async fn check_inactive_dependencies(s: &Session, cancel: &CancellationToken) {
    let content = concat!(
        "/*\n#include \"unused.h\"\n*/\n",
        "#if 0\n#include \"unused.h\"\n#if UNKNOWN\n#include HEADER_MACRO\n#endif\n",
        "#elif 1\n#inc\\\nlude \"value.h\"\n#else\n#include \"unused.h\"\n#endif\n",
        "int use_active_header(void) {return OMS_FIXTURE_VALUE + oms_native_comment_missing;}\n",
    );
    let out = dispatch(
        s,
        "write_file",
        json!({"path":"inactive.c","content":content}),
        cancel,
    )
    .await;
    assert!(
        out.contains("[LSP inactive.c: 1 new, 0 cleared]")
            && out.contains("error:")
            && out.contains("oms_native_comment_missing"),
        "{out}"
    );
}

async fn check_ordinary_syntax_errors(s: &Session, cancel: &CancellationToken) {
    for (path, good, malformed) in SYNTAX_FIXTURES {
        let (introduced, repaired) = syntax_edit_roundtrip(s, cancel, path, good, malformed).await;
        // Clangd can report more than one diagnostic for an unfinished string.
        // Verify the new/cleared counts without hardcoding a compiler-specific
        // warning count or relying on a synthetic marker.
        let prefix = format!("[LSP {path}: ");
        let count: usize = introduced
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .and_then(|line| line.strip_suffix(" new, 0 cleared]"))
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("{introduced}"));
        assert!(
            count > 0
                && introduced.contains("error:")
                && !introduced.contains("diagnostics unavailable"),
            "{introduced}"
        );
        assert!(
            repaired.contains(&format!("[LSP {path}: 0 new, {count} cleared]"))
                && !repaired.contains("diagnostics unavailable"),
            "{repaired}"
        );
    }
}
