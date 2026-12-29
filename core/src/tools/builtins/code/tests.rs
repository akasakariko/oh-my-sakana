use std::fs;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::*;
use crate::agent::AgentState;
use crate::client::protocol::{FunctionCall, ToolCall};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::{MiddlewareActivation, ToolActivation};
use crate::session::Session;

fn enabled() -> ToolActivation {
    let mut activation = ToolActivation::default();
    activation.set_module_enabled("@std/codemode".into(), true);
    activation
}

pub(super) fn agent(cwd: &Path) -> AgentState {
    AgentState::new(LlmClient::new_null(), cwd)
        .with_policy(Policy::full_access())
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        })
        .with_tool_activation(&enabled())
}

async fn run(agent: AgentState, script: &str) -> Result<String> {
    let args = json!({"code": script}).to_string();
    Ok(Arc::new(agent)
        .dispatch_tool("code", &args, &CancellationToken::new(), "test")
        .await?
        .output)
}

#[tokio::test]
async fn quickjs_reuses_compiled_module_but_not_guest_state() {
    let tmp = tempfile::tempdir().unwrap();
    let before = vm::compile().unwrap();
    for _ in 0..2 {
        let out = run(
            agent(tmp.path()),
            "globalThis.count = (globalThis.count || 0) + 1; return globalThis.count",
        )
        .await
        .unwrap();
        assert_eq!(out, "1");
    }
    assert!(std::ptr::eq(before, vm::compile().unwrap()));
}

#[tokio::test]
async fn fresh_default_offers_read_only_code_with_optional_working_data() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = AgentState::new(LlmClient::new_null(), tmp.path())
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        });
    let specs = profile.tool_specs();
    assert!(
        specs.iter().any(|spec| spec.name() == "code"),
        "fresh profile without module overrides must offer read-only code"
    );
    assert!(!specs.iter().any(|spec| spec.name() == "code_edit"));
    assert_eq!(
        profile.declared_tool_capabilities("code"),
        [ToolCapability::FsRead]
    );
    let profile = Arc::new(profile);
    let cancel = CancellationToken::new();
    let off = Arc::clone(&profile)
        .dispatch_tool("code_edit", "{}", &cancel, "default-off")
        .await
        .unwrap_err();
    assert!(off.to_string().contains("unknown tool"), "{off}");
    let session = Session::new("fresh-default-code", profile);
    assert_eq!(
        session_code(
            &session,
            json!({"state":"use","code":"state.n = 2; return state.n"}),
            &cancel
        )
        .await,
        "2"
    );
    assert_eq!(
        session_code(&session, json!({"code":"return typeof state"}), &cancel).await,
        "undefined"
    );
    assert_eq!(
        session_code(&session, json!({"state":"inspect"}), &cancel).await,
        r#"{"n":2}"#
    );
}

#[tokio::test]
async fn explicit_opt_out_and_planning_never_offer_code() {
    let tmp = tempfile::tempdir().unwrap();
    let mut off = ToolActivation::default();
    off.set_module_enabled("@std/codemode".into(), false);
    for profile in [
        agent(tmp.path()).with_tool_activation(&off),
        AgentState::planner(LlmClient::new_null(), tmp.path()).with_tool_activation(&enabled()),
    ] {
        assert!(!profile
            .tool_specs()
            .iter()
            .any(|spec| spec.name() == "code"));
        assert!(run(profile, "return 1")
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown tool"));
    }
    let on = agent(tmp.path());
    assert_eq!(
        on.declared_tool_capabilities("code"),
        [ToolCapability::FsRead]
    );
    assert_eq!(run(on, "return 1").await.unwrap(), "1");
}

#[tokio::test]
async fn promise_batch_returns_only_the_aggregate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    for i in 0..4 {
        fs::write(
            root.join(format!("src/{i}.rs")),
            format!("private {i}\nfn f{i}()\n"),
        )
        .unwrap();
    }
    let output = run(
        agent(root),
        r#"
        const names = await tools.ls({path:"src"});
        const files = await Promise.all(names.map(path => tools.read({path:"src/"+path})));
        let count = 0;
        for (const file of files) if(file.includes("fn ")) count++;
        text({count});
        return await tools.grep({path:"src/2.rs",pattern:"fn "});
    "#,
    )
    .await
    .unwrap();
    assert_eq!(output, "{\"count\":4}\n[\"fn f2()\"]");
}

#[tokio::test]
async fn explicit_line_ranges_read_large_files_without_silent_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = "synthetic filler\n".repeat(9_000);
    fs::write(tmp.path().join("input"), format!("{lines}桜\r\nlast")).unwrap();
    fs::write(tmp.path().join("clipped"), "a".repeat(3_000)).unwrap();
    fs::write(tmp.path().join("far"), vec![b'x'; 4 * 1024 * 1024 + 2]).unwrap();
    let result = run(
        agent(tmp.path()),
        r#"
        const input = {path: "input"};
        const checks = await Promise.allSettled([
            tools.read({...input, offset: 9001, limit: 1}),
            tools.read_file({...input, offset: 9002}),
            tools.read({...input, offset: 9003}),
            tools.read(input), tools.read({...input, limit: 49}),
            tools.read({path: "clipped", limit: 1}), tools.read({path: "far", offset: 2}),
        ]);
        return checks.map(c => c.status === "fulfilled" ? c.value : false);
    "#,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result).unwrap(),
        json!(["桜\r\n", "last", "", false, false, false, false])
    );
}

#[tokio::test]
async fn file_queries_reject_results_truncated_by_middleware() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("short"),
        "TODO: short\nWarning: tool output truncated\n",
    )
    .unwrap();
    let padding = "sample line\n".repeat(2_500);
    fs::write(
        root.join("large"),
        format!("{padding}TODO: in the middle\n{padding}"),
    )
    .unwrap();
    let script = r#"
        const [short, noMatch, large, read, alias] = await Promise.allSettled([
            tools.grep({path:"short", pattern:"TODO"}),
            tools.grep({path:"short", pattern:"missing"}),
            tools.grep({path:"large", pattern:"TODO"}),
            tools.read({path:"large"}),
            tools.read_file({path:"large"}),
        ]);
        const hasTodo = ({value, reason}) => reason?.message ?? value.includes("TODO");
        return [
            short.value,
            noMatch.value,
            large.status,
            large.reason?.message ?? large.value,
            hasTodo(read),
            hasTodo(alias),
        ];
    "#;
    let full = run(agent(root), script).await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&full).unwrap(),
        json!([
            ["TODO: short"],
            [],
            "fulfilled",
            ["TODO: in the middle"],
            true,
            true
        ])
    );
    let filtered = run(
        agent(root).with_middleware_activation_config(MiddlewareActivation::default()),
        script,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&filtered).unwrap(),
        json!([
            ["TODO: short"],
            [],
            "rejected",
            "cannot grep a truncated file result",
            "cannot read a truncated file result",
            "cannot read a truncated file result"
        ])
    );
}

#[tokio::test]
async fn read_is_text_and_partial_failure_can_be_handled() {
    let tmp = tempfile::tempdir().unwrap();
    let value = "引号\" \0\nitem\u{2028}line";
    fs::write(tmp.path().join("local"), value).unwrap();
    let output = run(agent(tmp.path()), r#"
        const [ok, fail] = await Promise.allSettled(["local","missing"].map(path => tools.read_file({path})));
        return [ok.value, fail.status];
    "#).await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap(),
        json!([value, "rejected"])
    );
}

#[tokio::test]
async fn grep_with_empty_pattern_counts_only_actual_lines() {
    let tmp = tempfile::tempdir().unwrap();
    for (path, contents) in [
        ("empty", ""),
        ("blank", "\n"),
        ("lf", "one\n\n"),
        ("crlf", "one\r\ntwo\r\n"),
        ("no-newline", "one\ntwo"),
    ] {
        fs::write(tmp.path().join(path), contents).unwrap();
    }
    let output = run(
        agent(tmp.path()),
        r#"
        return await Promise.all(
            ["empty", "blank", "lf", "crlf", "no-newline"].map(
                path => tools.grep({path, pattern: ""})
            )
        );
        "#,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap(),
        json!([[], [""], ["one", ""], ["one", "two"], ["one", "two"]])
    );
}

#[tokio::test]
async fn read_argument_and_budget_errors_are_individual_rejections() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("plain"), "test").unwrap();
    let output = run(
        agent(tmp.path()),
        r#"
        const good = {path: "plain"};
        const args = await Promise.allSettled(
            [good, {path: null}, null, good].map(input => tools.read_file(input))
        );
        const limit = await Promise.allSettled(
            Array.from({length: 31}, () => tools.read(good))
        );
        return [
            args.map(entry => entry.status),
            limit.filter(entry => entry.status === "fulfilled").length,
            limit.at(-1).reason?.message,
        ];
        "#,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap(),
        json!([
            ["fulfilled", "rejected", "rejected", "fulfilled"],
            30,
            "code call limit exceeded"
        ])
    );
}

#[tokio::test]
async fn no_host_globals_or_shared_guest_state() {
    let root = tempfile::tempdir().unwrap();
    let output = run(
        agent(root.path()),
        r#"
        globalThis.local = 1;
        return [typeof process, typeof fetch, typeof require, typeof setTimeout, typeof tools.bash,
            typeof tools.write_file, typeof tools.apply_patch, typeof tools.code];
    "#,
    )
    .await
    .unwrap();
    assert_eq!(output, json!(vec!["undefined"; 8]).to_string());
    assert_eq!(
        run(agent(root.path()), "return typeof local")
            .await
            .unwrap(),
        "undefined"
    );
    assert!(run(agent(root.path()), "return await import('missing')")
        .await
        .is_err());
}

#[tokio::test]
async fn session_policy_and_activation_still_apply() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("plain"), "not allowed").unwrap();
    let mut off = enabled();
    off.set_module_enabled("@std/fs".into(), false);
    for profile in [
        agent(root.path()).with_policy(Policy::strict()),
        agent(root.path()).without_tool("read_file"),
        agent(root.path()).with_tool_activation(&off),
    ] {
        let result = run(profile, r#"
            const results = await Promise.allSettled([tools.ls(), tools.read({path:'plain'}), tools.read({path:'plain', limit: 1}), tools.grep({path:'plain', pattern:'not'})]);
            return results.every(r => r.status === 'rejected');
        "#).await.unwrap();
        assert_eq!(result, "true");
    }
}

#[tokio::test]
async fn project_floor_even_under_full_access() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(tmp.path().join("sibling"), "outside").unwrap();
    fs::write(cwd.join(".hidden"), "hidden").unwrap();
    fs::write(cwd.join("oversize"), vec![b'a'; 128 * 1024 + 1]).unwrap();
    fs::write(cwd.join("binary"), [0xff]).unwrap();
    let output = run(
        agent(&cwd),
        r#"
        const paths = ["../sibling", "/sibling", ".hidden", "oversize", "binary", "C:\\sibling"];
        const results = await Promise.allSettled(paths.map(path => tools.read({path})));
        return [results.every(r => r.status === "rejected"), await tools.ls()];
    "#,
    )
    .await
    .unwrap();
    assert_eq!(output, r#"[true,["binary","oversize"]]"#);
}

#[cfg(unix)]
#[tokio::test]
async fn skips_links_and_refuses_to_follow_them() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let sibling = tmp.path().join("sibling");
    fs::write(&sibling, "outside").unwrap();
    symlink(&sibling, cwd.join("leaf")).unwrap();
    symlink(tmp.path(), cwd.join("directory")).unwrap();
    let output = run(agent(&cwd), r#"
        const results = await Promise.allSettled([tools.read({path:"leaf"}), tools.read({path:"directory/sibling"}), tools.ls({path:"directory"})]);
        return [results.every(r => r.status === "rejected"), await tools.ls()];
    "#).await.unwrap();
    assert_eq!(output, "[true,[]]");
}

#[tokio::test]
async fn bounded_inputs_outputs_and_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let output = run(agent(root), "return '魚'.repeat(20000)").await.unwrap();
    assert!(output.len() <= LIMIT && output.ends_with("[truncated]"));
    for script in [
        "return await new Promise(()=>{})",
        "throw new Error('oops')",
        "return (",
        "return new Uint8Array(64*1024*1024).length",
        "return Promise.all(Array.from(Array(33), () => tools.ls()))",
        &" ".repeat(LIMIT + 1),
    ] {
        assert!(run(agent(root), script).await.is_err());
    }
}

#[test]
fn interrupts_sync_and_async_loops_and_cancellation() {
    let module = vm::compile().unwrap();
    for script in ["while(true){}", "(async()=>{while(true) await 1;})();"] {
        let result = vm::run(
            module,
            CancellationToken::new(),
            Duration::from_millis(100),
            |vm| {
                vm.eval(script)?;
                vm.drain_jobs()
            },
        );
        assert!(result.is_err());
    }
    let token = CancellationToken::new();
    let result = vm::run(module, token.clone(), TIMEOUT, |vm| {
        token.cancel();
        vm.eval("return 1")
    });
    assert!(result.unwrap_err().to_string().contains("cancelled"));
}

#[tokio::test]
async fn intermediate_reads_do_not_grant_overwrite_or_enter_history() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("original");
    fs::write(&path, "original contents").unwrap();
    let profile = AgentState::new(LlmClient::new_null(), tmp.path())
        .with_tool_activation(&enabled())
        .with_policy(Policy::workspace_write([tmp.path().to_owned()]));
    let session = Session::new("code-middleware", Arc::new(profile));
    let token = CancellationToken::new();
    let call = |name: &str, input: serde_json::Value| {
        session.call_tool(
            "turn",
            ToolCall {
                id: name.to_owned(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.to_owned(),
                    arguments: input.to_string(),
                },
            },
            &token,
        )
    };
    let (result, _) = call(
        "code",
        json!({"code": "return (await tools.read({path:'original'})).length"}),
    )
    .await
    .unwrap();
    assert_eq!(result, "17");
    assert!(!serde_json::to_string(&session.messages())
        .unwrap()
        .contains("original contents"));
    let (result, _) = call(
        "write_file",
        json!({"path":"original","content":"replacement"}),
    )
    .await
    .unwrap();
    assert!(result.contains("read-before-write"), "{result}");
    assert_eq!(fs::read_to_string(path).unwrap(), "original contents");
}

#[tokio::test]
async fn escaped_output_budget_is_cumulative() {
    let tmp = tempfile::tempdir().unwrap();
    let output = run(
        agent(tmp.path()),
        r#"text("\0".repeat(16000)); return "\0".repeat(16000);"#,
    )
    .await
    .unwrap();
    assert!(output.starts_with("\0\0"));
    assert!(output.len() <= LIMIT && output.ends_with("[truncated]"));
}

#[tokio::test]
async fn output_and_diagnostics_preserve_valid_unicode() {
    let tmp = tempfile::tempdir().unwrap();
    let output = run(
        agent(tmp.path()),
        r#"return "a".repeat(16383) + String.fromCodePoint(128512)"#,
    )
    .await
    .unwrap();
    assert!(output.starts_with("aaa") && output.ends_with("[truncated]"));
    let output = run(agent(tmp.path()), r#"return String.fromCharCode(0xd800)"#)
        .await
        .unwrap();
    assert_eq!(output, "\u{fffd}");
    let error = run(
        agent(tmp.path()),
        r#"throw "a".repeat(1023) + String.fromCodePoint(128512)"#,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().starts_with("code: aaa"), "{error:#}");
}

#[tokio::test]
async fn wide_listings_can_be_narrowed_by_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    for i in 0..100 {
        fs::write(
            tmp.path().join(format!("item-{i:02}-{}", "x".repeat(180))),
            "",
        )
        .unwrap();
    }
    let output = run(
        agent(tmp.path()),
        r#"
        const matched = await tools.ls({prefix:"item-9"});
        let message;
        try { await tools.ls(); } catch (e) { message = e.message; }
        return [matched.length, matched.every(name => name.startsWith("item-9")), message];
    "#,
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        r#"[10,true,"listing exceeds 16 KiB; narrow by directory or prefix"]"#
    );
}

pub(super) async fn session_code(
    session: &Session,
    args: serde_json::Value,
    cancel: &CancellationToken,
) -> String {
    session
        .call_tool(
            "turn",
            ToolCall {
                id: "code-call".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "code".into(),
                    arguments: args.to_string(),
                },
            },
            cancel,
        )
        .await
        .unwrap()
        .0
}

#[tokio::test]
async fn session_json_reuses_one_actual_file_read_for_two_aggregates() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("sample"), "2 4 6").unwrap();
    let session = Session::new("working-data", Arc::new(agent(tmp.path())));
    let cancel = CancellationToken::new();
    // Both modes run identical JS against the real read bridge. The counter
    // is incremented only after an awaited project read actually succeeds.
    let query = |operation: &str| {
        format!(
            r#"let reads = 0;
            let values = typeof state === 'undefined' ? null : state.values;
            if (!values) {{
                values = (await tools.read({{path:'sample'}})).split(' ').map(Number);
                reads++;
                if (typeof state !== 'undefined') state.values = values;
            }}
            return [({operation}), reads];"#
        )
    };
    let first = query("values.length");
    let second = query("Math.max(...values)");
    for (script, expected) in [(&first, "[3,1]"), (&second, "[6,1]")] {
        assert_eq!(
            session_code(&session, json!({"code":script}), &cancel).await,
            expected
        );
    }
    for (script, expected) in [(&first, "[3,1]"), (&second, "[6,0]")] {
        assert_eq!(
            session_code(&session, json!({"state":"use","code":script}), &cancel).await,
            expected
        );
    }
}

#[tokio::test]
async fn session_json_is_volatile_and_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let agent = Arc::new(agent(tmp.path()));
    let session = Session::new("first-state", Arc::clone(&agent));
    let other = Session::new("second-state", Arc::clone(&agent));
    let cancel = CancellationToken::new();
    let inspect = json!({"state":"inspect"});
    assert_eq!(session_code(&session, inspect.clone(), &cancel).await, "{}");
    assert_eq!(
        session_code(
            &session,
            json!({"state":"use", "code":"globalThis.ephemeral = 1; state.n = 7; return 1"}),
            &cancel
        )
        .await,
        "1"
    );
    assert_eq!(
        session_code(
            &session,
            json!({"state":"use", "code":"return [state.n, typeof ephemeral]"}),
            &cancel
        )
        .await,
        r#"[7,"undefined"]"#
    );
    assert_eq!(
        session_code(&session, json!({"code":"return typeof state"}), &cancel).await,
        "undefined"
    );
    assert_eq!(session_code(&other, inspect.clone(), &cancel).await, "{}");
    assert_eq!(
        session_code(&session, inspect.clone(), &cancel).await,
        r#"{"n":7}"#
    );
    assert_eq!(
        session_code(&session, json!({"state":"reset"}), &cancel).await,
        "{}"
    );
    assert_eq!(session_code(&session, inspect.clone(), &cancel).await, "{}");
    session_code(
        &session,
        json!({"state":"use", "code":"state.n = 8"}),
        &cancel,
    )
    .await;
    drop(session);
    let resumed = Session::resume("first-state".into(), agent).unwrap();
    assert_eq!(session_code(&resumed, inspect, &cancel).await, "{}");
}

#[tokio::test]
async fn session_json_failure_or_cancel_leaves_committed_data_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let session = Session::new("state-limits", Arc::new(agent(tmp.path())));
    let token = CancellationToken::new();
    let arg = |code| json!({"state":"use","code":code});
    assert_eq!(
        session_code(&session, arg("state.n = 1; return 1"), &token).await,
        "1"
    );
    for (source, diagnostic) in [
        ("state.n = 2; throw Error('stopped')", "stopped"),
        ("state.x = '猫'.repeat(4096)", "8 KiB"),
        ("state.x = 'a'.repeat(8192)", "8 KiB"),
        ("state.fn = tools.read", "JSON values"),
        ("state.n = 2; return 'x'.repeat(16385)", "truncated"),
        ("state.n = 2; return '猫'.repeat(8192)", "truncated"),
    ] {
        let result = session_code(&session, arg(source), &token).await;
        assert!(result.contains(diagnostic), "{result}");
    }
    // Cancel only after the actual dispatch acquired its transactional snapshot.
    // The existing VM tests independently interrupt both sync and async guest loops.
    let current = session.code_state.snapshot(&token).unwrap();
    let baseline = Arc::strong_count(&current);
    let during = CancellationToken::new();
    let cancel_running = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(&current) == baseline {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        during.cancel();
    };
    let (result, ()) = tokio::join!(
        session_code(&session, arg("state.n = 3; for (;;) {}"), &during),
        cancel_running
    );
    assert!(result.contains("cancel"), "{result}");
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    for args in [arg("state.n = 3"), json!({"state":"reset"})] {
        let result = session_code(&session, args, &cancelled).await;
        assert!(result.to_lowercase().contains("cancel"), "{result}");
    }
    assert_eq!(
        session_code(&session, json!({"state":"inspect"}), &token).await,
        r#"{"n":1}"#
    );
}

#[tokio::test]
async fn session_json_does_not_enable_reads_or_store_tool_handles() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("sample"), "benign").unwrap();
    let session = Session::new(
        "state-read-gate",
        Arc::new(agent(tmp.path()).without_tool("read_file")),
    );
    let token = CancellationToken::new();
    let save = json!({"state":"use", "code":"state.path = 'sample'; return 1"});
    assert_eq!(session_code(&session, save, &token).await, "1");
    let read = json!({"state":"use", "code":"try { await tools.read({path:state.path}); return 'ok' } catch(e) {return e.message}"});
    assert!(session_code(&session, read, &token)
        .await
        .contains("project reads disabled"));
    let result = session_code(&session, json!({"state":"reset","code":"return 5"}), &token).await;
    assert!(result.contains("do not take code"), "{result}");
}
