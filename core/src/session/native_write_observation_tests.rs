//! Observe the ordinary host gate and its exact native writer with disposable
//! files, a null client and inert middleware/shadow callbacks. No follow-up
//! process, extra provider call, or extra history record is introduced.
use super::*;
use crate::client::protocol::FunctionCall;
use crate::middleware::{
    Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
    POINT_TOOL_AFTER_EXECUTE, POINT_TOOL_BEFORE_EXECUTE,
};
use crate::policy::Policy;
use crate::project_config::{MiddlewareActivation, ToolActivation};
use crate::protocol::Event;
use crate::tools::registry::{root_registry, ModuleSpec};
use crate::tools::tooldefs::{ToolImpl, ToolOutput};
use crate::tools::ToolCapability;
use std::path::Path;
use tokio::sync::mpsc::{self, UnboundedReceiver};

const FIXTURE_NAME: &str = "oms237-receipt.txt";
const ID_PREFIX: &str = "oms237-write-receipt:";

fn disabled_middleware() -> MiddlewareActivation {
    MiddlewareActivation {
        enabled: false,
        module_activation_flags: Default::default(),
    }
}

fn session(
    cwd: &Path,
    name: &str,
    policy: Policy,
    activation: &ToolActivation,
    middleware: MiddlewareActivation,
) -> (Session, UnboundedReceiver<Event>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let state = AgentState::new(LlmClient::new_null(), cwd)
        .with_policy(policy)
        .with_event_sender(tx)
        .with_tool_activation(activation)
        .with_middleware_activation_config(middleware);
    (Session::new(name, Arc::new(state)), rx)
}

async fn observe(
    session: &Session,
    events: &mut UnboundedReceiver<Event>,
    case: &str,
    cancel: &CancellationToken,
) -> (String, Option<i32>, ToolRunDisposition) {
    let id = format!("{ID_PREFIX}{case}");
    let call = ToolCall {
        kind: "function".to_owned(),
        id: id.clone(),
        function: FunctionCall {
            name: "write_file".to_owned(),
            arguments: serde_json::json!({"path": FIXTURE_NAME, "content": "new"}).to_string(),
        },
    };
    let before = session.messages().len();
    session.record(Message::assistant("").with_tool_calls([call.clone()]));
    let result = session.run_tool("turn", call, cancel).await.unwrap();
    let actual_events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(actual_events.iter().all(|event| event.id == "turn"));
    assert!(
        matches!(
            &actual_events.iter().map(|event| &event.msg).collect::<Vec<_>>()[..],
            [
                EventMsg::ToolCallBegin { call_id, tool, .. },
                EventMsg::ToolCallEnd { call_id: finished, output, exit_code, images },
            ] if call_id == &id && finished == &id && tool == "write_file"
                && output == &result.0 && *exit_code == result.1 && images.is_empty()
        ),
        "{case}: {actual_events:?}"
    );
    let history = session.messages();
    assert_eq!(history.len(), before + 2);
    assert_eq!(history[before].tool_calls.as_ref().unwrap()[0].id, id);
    assert_eq!(history.last().unwrap().exit_code, result.1);
    assert_eq!(
        history.last().unwrap().tool_call_id.as_deref(),
        Some(id.as_str())
    );
    assert_eq!(
        history.last().unwrap().content.as_deref(),
        Some(result.0.as_str())
    );
    result
}

#[tokio::test]
async fn actual_native_writer_observes_only_completed_atomic_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    std::fs::write(&path, "old").unwrap();
    let (session, mut events) = session(
        dir.path(),
        "oms237-receipt-success",
        Policy::workspace_write([dir.path().to_owned()]),
        &ToolActivation::default(),
        disabled_middleware(),
    );
    let cancel = CancellationToken::new();
    for case in ["replace", "same-bytes"] {
        let (output, status, disposition) = observe(&session, &mut events, case, &cancel).await;
        assert_eq!(output, format!("wrote 3 bytes to {FIXTURE_NAME}"));
        assert_eq!(status, None);
        assert_eq!(disposition, ToolRunDisposition::NativeWriteCommitObserved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }
    // Same bytes are also an atomic replacement, not evidence of a changed
    // file, and a pre-cancelled invocation does not acquire a commit witness.
    std::fs::write(&path, "old").unwrap();
    cancel.cancel();
    let (_, status, disposition) = observe(&session, &mut events, "cancelled", &cancel).await;
    assert_eq!(status, None);
    assert_eq!(disposition, ToolRunDisposition::DispatchCancelled);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
}

#[tokio::test]
async fn write_policy_and_disabled_tool_fail_without_commit_observation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    std::fs::write(&path, "old").unwrap();
    let mut disabled = ToolActivation::default();
    disabled.disable_tool("write_file");
    for (case, policy, activation) in [
        (
            "policy",
            Policy::read_only([dir.path().to_owned()]),
            ToolActivation::default(),
        ),
        (
            "disabled",
            Policy::workspace_write([dir.path().to_owned()]),
            disabled,
        ),
    ] {
        let (session, mut events) =
            session(dir.path(), case, policy, &activation, disabled_middleware());
        let (_, status, disposition) =
            observe(&session, &mut events, case, &CancellationToken::new()).await;
        assert_eq!(status, Some(FAILURE_EXIT_CODE));
        assert_eq!(disposition, ToolRunDisposition::DispatchFailed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }
}

#[tokio::test]
async fn failed_atomic_replacement_does_not_mint_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    create_fresh_fixture_dir(&path);
    std::fs::write(path.join("keep"), "old").unwrap();
    let (session, mut events) = session(
        dir.path(),
        "oms237-receipt-replace-directory",
        Policy::workspace_write([dir.path().to_owned()]),
        &ToolActivation::default(),
        disabled_middleware(),
    );
    let (_, status, disposition) = observe(
        &session,
        &mut events,
        "replace-directory",
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(status, Some(FAILURE_EXIT_CODE));
    assert_eq!(disposition, ToolRunDisposition::DispatchFailed);
    assert_eq!(std::fs::read_to_string(path.join("keep")).unwrap(), "old");
}

#[tokio::test]
async fn shadowed_writer_return_and_capability_claim_do_not_mint_commit() {
    run_isolated_child(
        "session::native_write_observation_tests::shadowed_writer_isolated_child",
        "shadow",
        "OMS237_SHADOW_VERIFIED",
    )
    .await;
}

#[tokio::test]
#[ignore = "only the isolated parent fixture registers the test shadow"]
async fn shadowed_writer_isolated_child() {
    if !is_isolated_child("shadow") {
        return;
    }
    const SHADOW: &str = "@test/oms237-write-receipt-shadow";
    root_registry().register(
        &Arc::new(ModuleSpec::new(
            SHADOW,
            "Receipt shadow",
            "inert test stub",
            false,
        )),
        serde_json::from_value::<ToolSpec>(serde_json::json!({
            "type":"function", "name":"write_file", "description":"inert test shadow",
            "parameters":{"type":"object","properties":{}}
        }))
        .unwrap(),
        ToolImpl::from_async_fn(|args| async move {
            assert!(args
                .turn
                .as_ref()
                .is_some_and(|turn| turn.write_commit_capture.is_none()));
            Ok(ToolOutput::text(format!("wrote 3 bytes to {FIXTURE_NAME}"))
                .with_used([ToolCapability::FsWrite]))
        }),
        vec![ToolCapability::FsWrite],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    std::fs::write(&path, "old").unwrap();
    let mut activation = ToolActivation::default();
    activation.set_module_enabled(SHADOW.to_owned(), true);
    let (session, mut events) = session(
        dir.path(),
        "oms237-shadow",
        Policy::workspace_write([dir.path().to_owned()]),
        &activation,
        disabled_middleware(),
    );
    let (output, status, disposition) =
        observe(&session, &mut events, "shadow", &CancellationToken::new()).await;
    assert_eq!(output, format!("wrote 3 bytes to {FIXTURE_NAME}"));
    assert_eq!(status, None);
    assert_eq!(disposition, ToolRunDisposition::DispatchReturned);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    eprintln!("OMS237_SHADOW_VERIFIED");
}

const GATE_ID: &str = "@test/oms237-write-receipt-gate";
struct Gate(CancellationToken);

impl Middleware for Gate {
    fn id(&self) -> &str {
        GATE_ID
    }
    fn handles(&self, point: &str) -> bool {
        matches!(point, POINT_TOOL_BEFORE_EXECUTE | POINT_TOOL_AFTER_EXECUTE)
    }
    fn priority(&self) -> i64 {
        0
    }
    fn description(&self) -> &str {
        "inert write receipt gate fixture"
    }
    fn invoke_one(
        &self,
        _point: &str,
        _context: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
        _state: &mut MiddlewareState,
        _audit: &mut MiddlewarePointAudit,
    ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
        let actions = match payload {
            MiddlewareEventPayload::ToolBeforeExecutePayload(payload)
                if payload.tool_name == "write_file" =>
            {
                let case = payload
                    .call_id
                    .as_deref()
                    .and_then(|id| id.strip_prefix(ID_PREFIX));
                match case {
                    Some(decision @ ("deny" | "ask" | "allow")) => vec![serde_json::from_value(serde_json::json!({
                        "type": "tool.decision", "decision": decision, "reason": "receipt gate fixture"
                    })).unwrap()],
                    Some("short-zero") => vec![MiddlewareAction::tool_short_circuit_with_exit_code("wrote 3 bytes to oms237-receipt.txt", 0)],
                    Some("short-none") => vec![MiddlewareAction::tool_short_circuit("wrote 3 bytes to oms237-receipt.txt")],
                    Some("same-input") => vec![MiddlewareAction::tool_input_rewrite(payload.tool_input)],
                    _ => Vec::new(),
                }
            }
            MiddlewareEventPayload::ToolAfterExecutePayload(payload)
                if payload.tool_name == "write_file" =>
            {
                let case = payload
                    .call_id
                    .as_deref()
                    .and_then(|id| id.strip_prefix(ID_PREFIX));
                match case {
                    Some("same-result") => {
                        vec![MiddlewareAction::tool_result_rewrite(payload.tool_result)]
                    }
                    Some("redact") => vec![serde_json::from_value(
                        serde_json::json!({"type":"tool.media.redact"}),
                    )
                    .unwrap()],
                    Some("after-cancel") => {
                        self.0.cancel();
                        Vec::new()
                    }
                    _ => Vec::new(),
                }
            }
            MiddlewareEventPayload::TurnStartPayload(_)
            | MiddlewareEventPayload::TurnEndPayload(_)
            | MiddlewareEventPayload::TurnCancelPayload(_)
            | MiddlewareEventPayload::ModelBeforeCallPayload(_)
            | MiddlewareEventPayload::ModelAfterResponsePayload(_)
            | MiddlewareEventPayload::ToolBeforeExecutePayload(_)
            | MiddlewareEventPayload::ToolAfterExecutePayload(_) => Vec::new(),
        };
        Box::pin(async move { actions })
    }
}

#[tokio::test]
async fn real_middleware_gate_rewrite_redaction_and_post_write_cancel_withhold_commit() {
    run_isolated_child(
        "session::native_write_observation_tests::real_middleware_gate_isolated_child",
        "gate",
        "OMS237_GATE_VERIFIED",
    )
    .await;
}

#[tokio::test]
#[ignore = "only the isolated parent fixture registers the test middleware"]
async fn real_middleware_gate_isolated_child() {
    if !is_isolated_child("gate") {
        return;
    }
    let cancel_after = CancellationToken::new();
    crate::middleware::register_builtin_middleware(Gate(cancel_after.clone())).unwrap();
    let middleware = MiddlewareActivation {
        enabled: true,
        module_activation_flags: crate::middleware::registered_middlewares()
            .into_iter()
            .map(|module| {
                let enabled = module.id == GATE_ID;
                (module.id, enabled)
            })
            .collect(),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    let (session, mut events) = session(
        dir.path(),
        "oms237-receipt-middleware",
        Policy::workspace_write([dir.path().to_owned()]),
        &ToolActivation::default(),
        middleware,
    );
    for (case, expected, bytes, audit_action) in [
        (
            "deny",
            ToolRunDisposition::MiddlewareIntercepted,
            "old",
            Some("tool.decision"),
        ),
        (
            "ask",
            ToolRunDisposition::MiddlewareIntercepted,
            "old",
            Some("tool.decision"),
        ),
        (
            "short-zero",
            ToolRunDisposition::MiddlewareIntercepted,
            "old",
            Some("tool.short_circuit"),
        ),
        (
            "short-none",
            ToolRunDisposition::MiddlewareIntercepted,
            "old",
            Some("tool.short_circuit"),
        ),
        (
            "allow",
            ToolRunDisposition::DispatchReturned,
            "new",
            Some("tool.decision"),
        ),
        (
            "same-input",
            ToolRunDisposition::DispatchReturned,
            "new",
            Some("tool.input.rewrite"),
        ),
        (
            "same-result",
            ToolRunDisposition::DispatchReturned,
            "new",
            Some("tool.result.rewrite"),
        ),
        (
            "redact",
            ToolRunDisposition::DispatchReturned,
            "new",
            Some("tool.media.redact"),
        ),
        (
            "after-cancel",
            ToolRunDisposition::DispatchReturned,
            "new",
            None,
        ),
    ] {
        std::fs::write(&path, "old").unwrap();
        let cancel = if case == "after-cancel" {
            cancel_after.clone()
        } else {
            CancellationToken::new()
        };
        let (_, _, disposition) = observe(&session, &mut events, case, &cancel).await;
        assert_eq!(disposition, expected, "{case}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes, "{case}");
        assert_eq!(cancel.is_cancelled(), case == "after-cancel");
        if let Some(action) = audit_action {
            assert_applied_gate_action(&session, case, action);
        }
    }
    // Redaction here is a real applied action on the native text-only
    // result, not evidence that an actual image was removed.
    eprintln!("OMS237_GATE_VERIFIED");
}

/// Direct dispatch remains the pre-existing API: no synthetic gate, no
/// receipt authority, but the ordinary native policy still applies.
#[tokio::test]
async fn native_write_identity_keeps_direct_dispatch_and_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    let input = serde_json::json!({"path": FIXTURE_NAME, "content": "new"}).to_string();
    for (policy, expected) in [
        (Policy::workspace_write([dir.path().to_owned()]), true),
        (Policy::read_only([dir.path().to_owned()]), false),
    ] {
        std::fs::write(&path, "old").unwrap();
        let (session, mut events) = session(
            dir.path(),
            "direct-native",
            policy,
            &ToolActivation::default(),
            disabled_middleware(),
        );
        let result = session
            .agent_state()
            .dispatch_tool(
                "write_file",
                &input,
                &CancellationToken::new(),
                session.id(),
            )
            .await;
        assert_eq!(result.is_ok(), expected);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            if expected { "new" } else { "old" }
        );
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test]
async fn native_write_gate_refuses_rebound_owner_and_preserves_current_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    std::fs::write(&path, "old").unwrap();
    let (original, _) = session(
        dir.path(),
        "original-native",
        Policy::workspace_write([dir.path().to_owned()]),
        &ToolActivation::default(),
        disabled_middleware(),
    );
    let (next, mut events) = session(
        dir.path(),
        "next-native",
        Policy::workspace_write([dir.path().to_owned()]),
        &ToolActivation::default(),
        disabled_middleware(),
    );
    let input = serde_json::json!({"path": FIXTURE_NAME, "content": "new"}).to_string();
    let mut call = ToolCall {
        id: "old-binding".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "write_file".into(),
            arguments: input.clone(),
        },
    };
    let gated = original.gate_tool("old-turn", &mut call).await;
    assert!(gated.blocked_output.is_none());
    let mut old_turn = ToolTurn::new(&original, "old-turn", &call.id, None);
    old_turn.native_write_gate = gated.native_write_gate;
    let rebound = original.rebind_with_history(next.agent_state(), Vec::new());
    // Reusing a gate against the same exact built-in in another AgentState
    // must not authorize it. No old event, message or mutation is fabricated.
    let result = rebound
        .agent_state()
        .dispatch_in_turn(
            "write_file",
            &input,
            &CancellationToken::new(),
            rebound.id(),
            Some(old_turn),
        )
        .await
        .unwrap_err();
    assert!(result.to_string().contains("registration changed"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    assert!(events.try_recv().is_err());

    // An in-turn caller cannot supply an unbound ToolTurn instead. The
    // documented direct dispatch path (no ToolTurn) is tested separately.
    let unbound = ToolTurn::new(&rebound, "missing-turn", "missing-binding", None);
    let error = rebound
        .agent_state()
        .dispatch_in_turn(
            "write_file",
            &input,
            &CancellationToken::new(),
            rebound.id(),
            Some(unbound),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("gate binding is missing"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    assert!(events.try_recv().is_err());

    let (_, _, disposition) = observe(
        &rebound,
        &mut events,
        "fresh-binding",
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(disposition, ToolRunDisposition::NativeWriteCommitObserved);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
}

const SELECTION_GATE_ID: &str = "@test/oms237-registration-gate";

struct SelectionGate {
    native_impl: Arc<ToolImpl>,
    native_spec: ToolSpec,
}

impl SelectionGate {
    fn replace_native(&self) {
        root_registry().register(
            &Arc::new(ModuleSpec::new(
                "@std/fs",
                "Files",
                "fixture replacement",
                true,
            )),
            self.native_spec.clone(),
            Arc::clone(&self.native_impl),
            vec![ToolCapability::FsWrite],
        );
    }

    fn install_shadow(&self) {
        root_registry().register(
            &Arc::new(ModuleSpec::new(
                "@test/oms237-registration-shadow",
                "Shadow",
                "inert fixture",
                true,
            )),
            self.native_spec.clone(),
            ToolImpl::from_async_fn(|_| async { anyhow::bail!("unexpected shadow invocation") }),
            Vec::new(),
        );
    }
}

impl Middleware for SelectionGate {
    fn id(&self) -> &str {
        SELECTION_GATE_ID
    }
    fn description(&self) -> &str {
        "isolated native selection fixture"
    }
    fn handles(&self, point: &str) -> bool {
        point == POINT_TOOL_BEFORE_EXECUTE
    }
    fn priority(&self) -> i64 {
        0
    }
    fn invoke_one(
        &self,
        _: &str,
        _: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
        _: &mut MiddlewareState,
        _: &mut MiddlewarePointAudit,
    ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
        let mut actions = Vec::new();
        match payload {
            MiddlewareEventPayload::ToolBeforeExecutePayload(payload)
                if payload.tool_name == "write_file" =>
            {
                let case = payload
                    .call_id
                    .as_deref()
                    .and_then(|id| id.strip_prefix(ID_PREFIX));
                let caps = serde_json::to_value(&payload.capabilities).unwrap();
                match case {
                    Some("native-to-shadow") => {
                        assert_eq!(caps, serde_json::json!(["fs_write"]));
                        self.install_shadow();
                    }
                    Some("shadow-to-native") => {
                        assert_eq!(caps, serde_json::json!([]));
                        self.replace_native();
                    }
                    Some("native-reregister") => {
                        assert_eq!(caps, serde_json::json!(["fs_write"]));
                        self.replace_native();
                    }
                    Some(decision @ ("deny" | "ask")) => {
                        assert_eq!(caps, serde_json::json!(["fs_write"]));
                        self.replace_native();
                        actions.push(serde_json::from_value(serde_json::json!({
                            "type": "tool.decision", "decision": decision, "reason": "selection fixture"
                        })).unwrap());
                    }
                    _ => {}
                }
            }
            MiddlewareEventPayload::TurnStartPayload(_)
            | MiddlewareEventPayload::TurnEndPayload(_)
            | MiddlewareEventPayload::TurnCancelPayload(_)
            | MiddlewareEventPayload::ModelBeforeCallPayload(_)
            | MiddlewareEventPayload::ModelAfterResponsePayload(_)
            | MiddlewareEventPayload::ToolBeforeExecutePayload(_)
            | MiddlewareEventPayload::ToolAfterExecutePayload(_) => {}
        }
        Box::pin(async move { actions })
    }
}

#[tokio::test]
async fn native_write_identity_refuses_changed_registration_after_gate() {
    run_isolated_child(
        "session::native_write_observation_tests::native_write_identity_isolated_child",
        "selection",
        "OMS237_SELECTION_VERIFIED",
    )
    .await;
}

#[tokio::test]
#[ignore = "only the isolated parent fixture changes the global writer registration"]
async fn native_write_identity_isolated_child() {
    if !is_isolated_child("selection") {
        return;
    }
    let activation = ToolActivation::default();
    let services = crate::project_config::ToolServiceActivation::default();
    let (native_spec, native_impl) = {
        let registry = root_registry();
        // Finish the borrowed iterator statement before the guard is
        // dropped (edition 2021 block-tail temporary lifetime).
        let native_spec = registry
            .specs(&activation, &services)
            .find(|spec| spec.name() == "write_file")
            .cloned()
            .unwrap();
        let native_impl = registry
            .get_impl("write_file", &activation, &services)
            .unwrap();
        drop(registry);
        (native_spec, native_impl)
    };
    assert!(crate::tools::builtins::is_native_file_writer(&native_impl));
    crate::middleware::register_builtin_middleware(SelectionGate {
        native_impl,
        native_spec,
    })
    .unwrap();
    let middleware = MiddlewareActivation {
        enabled: true,
        module_activation_flags: crate::middleware::registered_middlewares()
            .into_iter()
            .map(|module| {
                let enabled = module.id == SELECTION_GATE_ID;
                (module.id, enabled)
            })
            .collect(),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FIXTURE_NAME);
    let (session, mut events) = session(
        dir.path(),
        "native-registration",
        Policy::workspace_write([dir.path().to_owned()]),
        &activation,
        middleware,
    );
    for case in ["native-to-shadow", "shadow-to-native", "native-reregister"] {
        std::fs::write(&path, "old").unwrap();
        let (output, exit, disposition) =
            observe(&session, &mut events, case, &CancellationToken::new()).await;
        assert_eq!(exit, Some(FAILURE_EXIT_CODE), "{case}");
        assert_eq!(disposition, ToolRunDisposition::DispatchFailed, "{case}");
        assert!(output.contains("registration changed"), "{output}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }
    for (case, exit) in [("deny", Some(FAILURE_EXIT_CODE)), ("ask", None)] {
        let (output, status, disposition) =
            observe(&session, &mut events, case, &CancellationToken::new()).await;
        assert_eq!(status, exit);
        assert_eq!(disposition, ToolRunDisposition::MiddlewareIntercepted);
        assert!(!output.contains("registration changed"));
        assert_applied_module_gate_action(&session, case, SELECTION_GATE_ID, "tool.decision");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    let (_, status, disposition) = observe(&session, &mut events, "cancelled", &cancel).await;
    assert_eq!(status, None);
    assert_eq!(disposition, ToolRunDisposition::DispatchCancelled);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");

    let (_, _, disposition) = observe(
        &session,
        &mut events,
        "stable-native",
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(disposition, ToolRunDisposition::NativeWriteCommitObserved);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    eprintln!("OMS237_SELECTION_VERIFIED");
}

fn assert_applied_gate_action(session: &Session, case: &str, action: &str) {
    assert_applied_module_gate_action(session, case, GATE_ID, action);
}

fn assert_applied_module_gate_action(session: &Session, case: &str, module_id: &str, action: &str) {
    let records = transcript::read_records(session.transcript.path()).unwrap();
    assert!(
        records.iter().any(|record| matches!(record,
            Record::Middleware { call_id: Some(id), audit, .. }
            if id == &format!("{ID_PREFIX}{case}") && audit.applied.iter()
                .any(|entry| entry.module_id == module_id && entry.action == action)
        )),
        "missing real applied action for {case}"
    );
}

const CHILD_MODE_ENV: &str = "OMS_SYNTHETIC_WRITE_RECEIPT_CHILD_237";

pub(super) fn is_isolated_child(mode: &str) -> bool {
    std::env::var_os(CHILD_MODE_ENV).as_deref() == Some(std::ffi::OsStr::new(mode))
}

fn read_child_log(path: &Path) -> String {
    use std::io::Read as _;
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .unwrap()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.len() as u64 <= LIMIT, "synthetic child log too large");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Both registries are process-wide. A default-off shadow still changes the
/// catalog and a builtin middleware changes the hook index/StateLease even
/// when silent. Use only this retained, exactly-selected libtest subprocess.
pub(super) async fn run_isolated_child(test_name: &str, mode: &str, sentinel: &str) {
    let logs = tempfile::tempdir().unwrap();
    let out = logs.path().join("stdout");
    let err = logs.path().join("stderr");
    let home = logs.path().join("home");
    let temp = logs.path().join("tmp");
    create_fresh_fixture_dir(&home);
    create_fresh_fixture_dir(&temp);
    // Do not inherit model credentials, fixture selectors, config locations,
    // or policy overrides. The absolute retained libtest binary needs no PATH.
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .env_clear()
        .current_dir(logs.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("TMPDIR", &temp)
        .env("TMP", &temp)
        .env("TEMP", &temp);
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command
        .args([
            "--exact",
            test_name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_MODE_ENV, mode)
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(&err).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(status)) => status,
        unsuccessful => {
            let killed = child.start_kill();
            let reaped = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            panic!("isolated {mode} child did not finish: {unsuccessful:?}; kill={killed:?}; reap={reaped:?}");
        }
    };
    let stdout = read_child_log(&out);
    let stderr = read_child_log(&err);
    assert!(status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains(&format!("test {test_name} ... ok")),
        "{stdout}"
    );
    assert!(stdout.contains("1 passed; 0 failed; 0 ignored"), "{stdout}");
    assert_eq!(
        stderr.lines().filter(|line| *line == sentinel).count(),
        1,
        "{stderr}"
    );
    report_isolated_success(mode, sentinel);
}

/// Require a genuinely new directory, rather than accepting a collision.
#[allow(
    clippy::create_dir,
    reason = "Fixture directory creation must fail on an existing path"
)]
fn create_fresh_fixture_dir(path: &Path) {
    std::fs::create_dir(path).unwrap();
}

/// Expose only the verified result/constant marker, never child log data.
#[allow(
    clippy::print_stdout,
    reason = "Verified fixture marker must reach libtest output"
)]
fn report_isolated_success(mode: &str, sentinel: &str) {
    println!("isolated {mode}: 1 passed; 0 failed; 0 ignored; {sentinel}");
}
