use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::tests::{agent, session_code};
use crate::middleware::audit::MiddlewarePointAudit;
use crate::middleware::{
    Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState, MiddlewareTurnContext,
    POINT_TOOL_AFTER_EXECUTE, POINT_TOOL_BEFORE_EXECUTE,
};
use crate::project_config::MiddlewareActivation;
use crate::session::Session;

type ObserverMailbox = std::sync::Mutex<std::sync::mpsc::Receiver<(String, bool, String)>>;

struct ReloadOnce(Arc<AtomicBool>);

impl Middleware for ReloadOnce {
    fn id(&self) -> &str {
        "@test/code-state-live-reload"
    }
    fn handles(&self, point: &str) -> bool {
        matches!(point, POINT_TOOL_AFTER_EXECUTE | POINT_TOOL_BEFORE_EXECUTE)
    }
    fn priority(&self) -> i64 {
        0
    }
    fn description(&self) -> &str {
        "Reloads parameters once after a synthetic code call"
    }
    fn invoke_one(
        &self,
        _point: &str,
        _turn: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
        _state: &mut MiddlewareState,
        _audit: &mut MiddlewarePointAudit,
    ) -> Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
        let mut actions = Vec::new();
        if matches!(&payload, MiddlewareEventPayload::ToolBeforeExecutePayload(p) if p.tool_name == "read_file")
        {
            actions.push(MiddlewareAction::tool_input_rewrite(
                r#"{"path":"sample-b"}"#,
            ));
        }
        if let MiddlewareEventPayload::ToolAfterExecutePayload(p) = payload {
            if p.tool_name == "code" && self.0.swap(false, Ordering::AcqRel) {
                crate::middleware::reload_middleware_parameters();
                if !p.success {
                    actions.push(MiddlewareAction::tool_result_rewrite(
                        "fixture reformatted a failed result",
                    ));
                }
            }
        }
        Box::pin(async move { actions })
    }
}

fn expect_observer(rx: &ObserverMailbox, success: bool, output: &str) {
    let (first, extra) = {
        let guard = rx.lock().unwrap();
        (guard.try_recv(), guard.try_recv())
    };
    let (id, ok, value) = first.expect("real read-before-write observer");
    assert_eq!(
        (id.as_str(), ok, value.as_str()),
        ("@std/read-before-write", success, output)
    );
    assert!(extra.is_err(), "unexpected duplicate observer");
}

#[tokio::test]
async fn session_json_invalidates_live_middleware_reload_and_pending_update() {
    const CHILD: &str = "OMS_TEST_SESSION_JSON_RELOAD_CHILD";
    const NAME: &str = "tools::builtins::code::reload_tests::session_json_invalidates_live_middleware_reload_and_pending_update";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env("SAKANA_HOME", home.path())
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("1 passed"));
        return;
    }
    check_live_reload().await;
}

async fn check_live_reload() {
    let reload = Arc::new(AtomicBool::new(false));
    crate::middleware::register_builtin_middleware(ReloadOnce(Arc::clone(&reload))).unwrap();
    let root = tempfile::tempdir().unwrap();
    let profile =
        agent(root.path()).with_middleware_activation_config(MiddlewareActivation::default());
    let session = Session::new("live-reload", Arc::new(profile));
    let token = CancellationToken::new();
    let use_data = |code| json!({"state":"use","code":code});
    let inspect = json!({"state":"inspect"});
    assert_eq!(
        session_code(&session, use_data("state.rows = 3; return 3"), &token).await,
        "3"
    );
    assert_eq!(
        session_code(&session, inspect.clone(), &token).await,
        r#"{"rows":3}"#
    );

    // The real guest has returned. Change the live filter in a mutating
    // hook, deterministically before the session can publish the proposal.
    let (tx, rx) = std::sync::mpsc::channel();
    let rx = ObserverMailbox::new(rx);
    session.middleware_host().observer_tap.set(tx).unwrap();
    fs::write(
        crate::project_config::global_config_path().unwrap(),
        "[runtime.component_parameters.components.\"@std/output-limit\"]\nmax_bytes = 1024\n",
    )
    .unwrap();
    reload.store(true, Ordering::Release);
    let late = session_code(&session, use_data("state.rows = 4; return 4"), &token).await;
    assert!(late.contains("code state binding changed"), "{late}");
    expect_observer(&rx, false, &late);
    assert_eq!(session_code(&session, inspect.clone(), &token).await, "{}");
    // Smaller than the 16 KiB guest cap, but the now-active outer filter
    // truncates it. No staged value may survive that final filter.
    expect_observer(&rx, true, "{}");
    let filtered = session_code(
        &session,
        use_data("state.rows = 9; return 'x'.repeat(2048)"),
        &token,
    )
    .await;
    assert!(filtered.contains("state not saved"), "{filtered}");
    expect_observer(&rx, false, &filtered);
    assert_eq!(session_code(&session, inspect.clone(), &token).await, "{}");
    expect_observer(&rx, true, "{}");
    assert_eq!(
        session_code(&session, use_data("state.rows = 5; return 5"), &token).await,
        "5"
    );
    expect_observer(&rx, true, "5");
    reload.store(true, Ordering::Release);
    let stale = session_code(&session, inspect.clone(), &token).await;
    assert!(
        stale.contains("code state binding changed") && !stale.contains("rows"),
        "{stale}"
    );
    expect_observer(&rx, false, &stale);
    check_failed_publication(&session, &reload, &rx, &token, root.path()).await;
    session_code(&session, use_data("state.rows = 6; return 6"), &token).await;
    check_nested_audit(&session, &token, root.path()).await;
    crate::middleware::reload_user_middlewares();
    assert_eq!(session_code(&session, inspect, &token).await, "{}");
}

async fn check_failed_publication(
    session: &Session,
    reload: &AtomicBool,
    rx: &ObserverMailbox,
    token: &CancellationToken,
    root: &std::path::Path,
) {
    // Ordinary diagnostics on an unchanged binding remain useful. Neither
    // program uses or prints any stored data.
    let args = |source| json!({"state":"use","code":source});
    let normal = session_code(
        session,
        args("throw Error('ordinary fixture error')"),
        token,
    )
    .await;
    assert!(normal.contains("ordinary fixture error"), "{normal}");
    expect_observer(rx, false, &normal);
    reload.store(true, Ordering::Release);
    let failed = session_code(
        session,
        args("throw Error('provisional fixture error')"),
        token,
    )
    .await;
    assert!(failed.contains("code state binding changed"), "{failed}");
    expect_observer(rx, false, &failed);
    let path = crate::transcript::session_file_path(root, session.id());
    let records = crate::transcript::read_records(&path).unwrap();
    let changes: Vec<_> = records
        .iter()
        .filter_map(|r| {
            if let crate::transcript::Record::Middleware { audit, .. } = r {
                Some(&audit.applied)
            } else {
                None
            }
        })
        .flatten()
        .filter(|a| {
            a.module_id == "@test/code-state-live-reload" && a.action == "tool.result.rewrite"
        })
        .collect();
    assert_eq!(changes.len(), 1);
    assert!(changes[0].before.is_none() && changes[0].after.is_none());
    let saved = fs::read_to_string(path).unwrap();
    assert!(
        !saved.contains("provisional fixture error")
            && !saved.contains("fixture reformatted a failed result")
    );
}

async fn check_nested_audit(session: &Session, token: &CancellationToken, root: &std::path::Path) {
    let script = "return await tools.read({path:'sample-a'})";
    for args in [json!({"state":"use","code":script}), json!({"code":script})] {
        let result = session_code(session, args, token).await;
        assert!(
            result.contains("nested read denied or modified"),
            "{result}"
        );
    }
    // Identical nested input gates decline both calls before any file opens.
    // The explicit state operation keeps only the action metadata; ordinary
    // isolated mode retains the existing before/after audit for the same input.
    let records =
        crate::transcript::read_records(&crate::transcript::session_file_path(root, session.id()))
            .unwrap();
    let changes: Vec<_> = records
        .iter()
        .filter_map(|r| {
            if let crate::transcript::Record::Middleware {
                audit,
                call_id: Some(id),
                ..
            } = r
            {
                (id == "code-call:0").then_some(&audit.applied)
            } else {
                None
            }
        })
        .flatten()
        .filter(|a| {
            a.module_id == "@test/code-state-live-reload" && a.action == "tool.input.rewrite"
        })
        .collect();
    assert_eq!(changes.len(), 2);
    assert!(changes[0].before.is_none() && changes[0].after.is_none());
    assert!(changes[1]
        .before
        .as_deref()
        .is_some_and(|s| s.contains("sample-a")));
    assert!(changes[1]
        .after
        .as_deref()
        .is_some_and(|s| s.contains("sample-b")));
}
