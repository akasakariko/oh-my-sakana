use super::*;
use crate::client::restricted_budget::MODEL;
use crate::{
    agent::{AgentState, UiKind},
    client::{HttpClient, LlmClient},
    policy::Policy,
    project_config::MiddlewareActivation,
    providers::Preset,
    session::store::SessionStore,
    swarm::{ProjectEdit, ProjectSelection},
};
use tokio_util::sync::CancellationToken;

fn fixture_login(base: &str, key: &str) -> LlmClient {
    LlmClient::Http(
        HttpClient::new(base, key, "fixture-current-main")
            .with_provider(&Preset::OpenAi.provider()),
    )
    .with_retry()
}

fn native_session(root: &std::path::Path, client: LlmClient) -> Conversation {
    Conversation::spawn_unchecked(
        AgentState::new(client, root)
            .with_policy(Policy::workspace_write([root.to_owned()]))
            .with_ui_kind(&UiKind::Cli)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_session_store(Arc::new(SessionStore::in_memory())),
    )
}

fn fixture_project(
    original: &tempfile::TempDir,
    client: LlmClient,
) -> (Conversation, SwarmHostIntake, PrivateProjectWorktree) {
    let root = original.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "selected fixture\n").unwrap();
    std::fs::write(root.join("b.txt"), "other private content\n").unwrap();
    let conversation = native_session(&root, client);
    let mut host = SwarmHostIntake::default();
    let offer = host
        .prepare_project_worktree(
            &conversation,
            ProjectSelection::new(vec!["a.txt".into(), "b.txt".into()]).unwrap(),
        )
        .unwrap();
    let code = offer.code().to_owned();
    let tree = host
        .confirm_project_worktree(offer, &code, &conversation, soon())
        .unwrap();
    (conversation, host, tree)
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn request() -> ProviderRoleRequest {
    ProviderRoleRequest {
        role: SwarmRole::Worker,
        provider_id: PROFILE.into(),
        model_slug: MODEL.into(),
        selected_files: vec!["a.txt".into()],
        task: "Explain the selected fictional file".into(),
        total_token_limit: 120,
        total_count_requests: 2,
        total_generation_requests: 2,
        output_token_limit: 48,
    }
}

#[tokio::test]
async fn provider_role_native_approval_binds_exact_selected_context_and_never_starts_unenrolled_carrier(
) {
    let original = tempfile::tempdir().unwrap();
    // Synthetic credential string in an isolated conversation, never a real
    // key or real network request. The closed carrier is the actual release path.
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    assert_eq!(offer.role(), SwarmRole::Worker);
    assert_eq!(offer.provider_id(), PROFILE);
    assert_eq!(offer.authority(), AUTHORITY);
    assert_eq!(offer.model(), MODEL);
    assert_eq!(offer.current_session_model(), "fixture-current-main");
    assert_eq!(offer.token_budget(), 120);
    assert_eq!(offer.output_cap(), 48);
    assert_eq!(offer.revision(), tree.revision());
    assert_eq!(offer.tree_sha256(), tree.tree_sha256());

    let counted: serde_json::Value = serde_json::from_str(offer.count_json()).unwrap();
    let generation: serde_json::Value = serde_json::from_str(offer.generation_json()).unwrap();
    assert_eq!(counted["model"], MODEL);
    assert_eq!(counted["input"], generation["input"]);
    assert_eq!(generation["max_output_tokens"], 48);
    let payload: serde_json::Value =
        serde_json::from_str(counted["input"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(payload["task"], "Explain the selected fictional file");
    assert_eq!(
        payload["selected_private_files"].as_array().unwrap().len(),
        1
    );
    assert_eq!(payload["selected_private_files"][0]["name"], "a.txt");
    assert_eq!(
        payload["selected_private_files"][0]["text"],
        "selected fixture\n"
    );
    assert!(!offer.count_json().contains("other private content"));
    assert!(!offer.generation_json().contains("fixture-inert-account"));
    assert!(!offer.generation_json().contains("api-v1:"));

    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let denied = host
        .consume_provider_role(&conversation, &tree, consent)
        .unwrap_err();
    assert!(denied
        .to_string()
        .contains("carrier not enrolled; no model request sent"));
    assert_eq!(
        conversation
            .counted_swarm_session()
            .unwrap()
            .current_model(),
        "fixture-current-main"
    );
    assert_eq!(tree.revision(), 0);
    assert_eq!(
        std::fs::read_to_string(original.path().join("a.txt")).unwrap(),
        "selected fixture\n"
    );
}

#[tokio::test]
async fn provider_role_native_approval_refuses_wrong_profile_model_role_and_context() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    for bad in [
        ProviderRoleRequest {
            role: SwarmRole::Reviewer,
            ..request()
        },
        ProviderRoleRequest {
            provider_id: "wrong-profile".into(),
            ..request()
        },
        ProviderRoleRequest {
            model_slug: "gpt-other".into(),
            ..request()
        },
        ProviderRoleRequest {
            total_token_limit: 1,
            ..request()
        },
        ProviderRoleRequest {
            selected_files: vec!["unapproved.txt".into()],
            ..request()
        },
    ] {
        assert!(host
            .prepare_provider_role(&conversation, &tree, bad)
            .is_err());
    }

    let stale = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let stale_code = stale.code().to_owned();
    let newer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    assert!(host
        .confirm_provider_role(&conversation, &tree, stale, &stale_code, soon())
        .is_err());
    let newer_code = newer.code().to_owned();
    assert!(host
        .confirm_provider_role(&conversation, &tree, newer, &newer_code, soon())
        .is_err());

    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    assert!(host
        .confirm_provider_role(
            &conversation,
            &tree,
            offer,
            "not-native-confirmation",
            soon()
        )
        .is_err());
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    assert!(host
        .confirm_provider_role(&conversation, &tree, offer, &code, Instant::now())
        .is_err());
}

#[tokio::test]
async fn provider_role_native_approval_detects_changed_private_revision_and_owner() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, mut tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let observation = tree.observe(&["a.txt".into()]).unwrap();
    let file = &observation.files()[0];
    let edit = ProjectEdit {
        name: file.name.clone(),
        file_id: file.file_id,
        version: file.version,
        before_sha256: file.sha256.clone(),
        text: Some("changed private revision\n".into()),
        executable: None,
    };
    tree.accept_edits(observation, vec![edit], &CancellationToken::new())
        .unwrap();
    let error = host
        .consume_provider_role(&conversation, &tree, consent)
        .unwrap_err();
    assert!(error.to_string().contains("revision changed"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    host.discard_pending();
    assert!(host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .is_err());
}

#[tokio::test]
async fn provider_role_native_approval_requires_already_selected_credential_bound_official_origin()
{
    for client in [
        LlmClient::Null,
        fixture_login(AUTHORITY, ""),
        fixture_login("https://example.invalid/v1", "fixture-inert-account"),
        LlmClient::Http(HttpClient::new(AUTHORITY, "fixture-inert-account", MODEL)),
    ] {
        let original = tempfile::tempdir().unwrap();
        let (conversation, mut host, tree) = fixture_project(&original, client);
        let Err(error) = host.prepare_provider_role(&conversation, &tree, request()) else {
            panic!("unbound credential unexpectedly admitted");
        };
        assert!(error
            .to_string()
            .contains("eligible credential-bound official OpenAI profile"));
        assert_eq!(tree.revision(), 0);
    }
}

#[tokio::test]
async fn provider_role_native_approval_handoff_serializes_cloned_submission_publication() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, _host, _tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let binding = conversation.idle_scratch_binding().unwrap();
    let account = conversation.counted_swarm_session().unwrap();
    let submitter = conversation.submitter();
    std::thread::scope(|scope| {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let result = conversation.with_counted_swarm_handoff(&binding, &account, soon(), || {
            scope.spawn(move || {
                started_tx.send(()).unwrap();
                done_tx.send(submitter.interrupt()).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // The other submitter cannot publish its new ID while this
            // short handoff owns the native publication lock.
            assert!(matches!(
                done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            "local handoff only"
        });
        assert_eq!(result, Some("local handoff only"));
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(conversation
            .with_counted_swarm_handoff(&binding, &account, soon(), || panic!(
                "stale handoff must not run"
            ))
            .is_none());
    });
}

use crate::client::restricted_budget::NativeRoleFixture;
use wiremock::{
    matchers::{method, path},
    Mock, Request as SeenRequest, ResponseTemplate,
};

fn fixture_count() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "object": "response.input_tokens", "input_tokens": 3
    }))
}

fn fixture_generation() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "object": "response","service_tier":"default", "id": "fixture-response", "model": MODEL, "status": "completed",
        "output": [{"type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"inert private-file proposal"}]}],
        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
    }))
}

#[tokio::test]
async fn provider_role_native_dispatch_one_real_local_pair_from_selected_synthetic_login() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let count_exact = offer.count_json().as_bytes().to_vec();
    let generation_exact = offer.generation_json().as_bytes().to_vec();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(fixture_count())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_generation().insert_header("transfer-encoding", "chunked"))
        .mount(&server)
        .await;
    let output = host
        .execute_provider_role_inner(
            &conversation,
            &tree,
            consent,
            &CancellationToken::new(),
            NativeTransportSelection::Fixture(fixture),
        )
        .await
        .unwrap();
    assert_eq!(output.blocked_reason, None);
    assert_eq!(output.text.as_deref(), Some("inert private-file proposal"));
    assert_eq!(output.reserved_counts, 1);
    assert_eq!(output.committed_generations, 1);
    assert_eq!(output.tokens_held_or_spent, 5);
    assert_eq!(output.confirmed_input_tokens, Some(3));
    assert_eq!(output.confirmed_output_tokens, Some(2));
    let seen = server.received_requests().await.unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, count_exact);
    assert_eq!(seen[1].body, generation_exact);
    for call in seen {
        assert_eq!(call.headers[::http::header::HOST], "localhost");
        assert_eq!(
            call.headers[::http::header::AUTHORIZATION],
            "Bearer fixture-inert-account"
        );
    }
    assert_eq!(tree.revision(), 0);
    assert_eq!(
        conversation
            .counted_swarm_session()
            .unwrap()
            .current_model(),
        "fixture-current-main"
    );
}

#[tokio::test]
async fn provider_role_native_dispatch_new_session_submission_after_count_prevents_generation() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    let submitter = conversation.submitter();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(move |_call: &SeenRequest| {
            submitter.interrupt();
            fixture_count()
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_generation())
        .mount(&server)
        .await;
    let output = host
        .execute_provider_role_inner(
            &conversation,
            &tree,
            consent,
            &CancellationToken::new(),
            NativeTransportSelection::Fixture(fixture),
        )
        .await
        .unwrap();
    assert!(output.blocked_reason.is_some());
    assert!(output.text.is_none());
    assert_eq!(output.reserved_counts, 1);
    assert_eq!(output.committed_generations, 0);
    assert_eq!(output.tokens_held_or_spent, 0);
    assert_eq!(output.confirmed_input_tokens, None);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn provider_role_native_dispatch_cancelled_generation_or_503_preserves_ambiguous_debit() {
    for cancel_on_send in [true, false] {
        let original = tempfile::tempdir().unwrap();
        let (conversation, mut host, tree) =
            fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
        let offer = host
            .prepare_provider_role(&conversation, &tree, request())
            .unwrap();
        let code = offer.code().to_owned();
        let consent = host
            .confirm_provider_role(&conversation, &tree, offer, &code, soon())
            .unwrap();
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(fixture_count())
            .mount(&server)
            .await;
        let cancel = CancellationToken::new();
        if cancel_on_send {
            let trigger = cancel.clone();
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(move |_call: &SeenRequest| {
                    trigger.cancel();
                    fixture_generation().set_delay(Duration::from_secs(20))
                })
                .mount(&server)
                .await;
        } else {
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
                .mount(&server)
                .await;
        }
        let output = host
            .execute_provider_role_inner(
                &conversation,
                &tree,
                consent,
                &cancel,
                NativeTransportSelection::Fixture(fixture),
            )
            .await
            .unwrap();
        assert!(output.blocked_reason.is_some());
        assert!(output.text.is_none());
        assert_eq!(output.reserved_counts, 1);
        assert_eq!(output.committed_generations, 1);
        assert_eq!(output.tokens_held_or_spent, 51);
        assert_eq!(output.confirmed_input_tokens, None);
        assert_eq!(output.confirmed_output_tokens, None);
        assert_eq!(
            output.unconfirmed_attempt,
            Some(crate::swarm::ProviderUnconfirmedUsage {
                reserved_tokens: 51,
                generation_submitted: true
            })
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn provider_role_native_dispatch_project_revocation_during_generation_rejects_late_reply() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    let owner = Arc::clone(&host.project_owner.as_ref().unwrap().0);
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(fixture_count())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_call: &SeenRequest| {
            owner.revoke();
            fixture_generation().set_delay(Duration::from_secs(20))
        })
        .mount(&server)
        .await;
    let output = host
        .execute_provider_role_inner(
            &conversation,
            &tree,
            consent,
            &CancellationToken::new(),
            NativeTransportSelection::Fixture(fixture),
        )
        .await
        .unwrap();
    assert!(output.blocked_reason.is_some());
    assert!(output.text.is_none());
    assert_eq!(output.committed_generations, 1);
    assert_eq!(output.tokens_held_or_spent, 51);
    assert_eq!(output.confirmed_input_tokens, None);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn provider_role_native_dispatch_expired_or_cancelled_approval_never_connects_to_fixture() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(host
        .execute_provider_role_inner(
            &conversation,
            &tree,
            consent,
            &cancel,
            NativeTransportSelection::Fixture(fixture),
        )
        .await
        .is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn provider_role_native_dispatch_fresh_consents_share_original_run_debit_and_cannot_renew_caps(
) {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let limited = || ProviderRoleRequest {
        total_token_limit: 65,
        total_count_requests: 3,
        total_generation_requests: 3,
        ..request()
    };
    for attempt in 0..3 {
        let offer = host
            .prepare_provider_role(&conversation, &tree, limited())
            .unwrap();
        assert_eq!(offer.token_budget(), 65);
        assert_eq!(offer.run_balance().remaining_tokens, [65, 60, 9][attempt]);
        let code = offer.code().to_owned();
        let consent = host
            .confirm_provider_role(&conversation, &tree, offer, &code, soon())
            .unwrap();
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(fixture_count())
            .mount(&server)
            .await;
        if attempt == 0 {
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(fixture_generation())
                .mount(&server)
                .await;
        } else {
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
        }
        let result = host
            .execute_provider_role_inner(
                &conversation,
                &tree,
                consent,
                &CancellationToken::new(),
                NativeTransportSelection::Fixture(fixture),
            )
            .await
            .unwrap();
        assert_eq!(result.run_balance.remaining_tokens, [60, 9, 9][attempt]);
        assert_eq!(
            result.committed_generations,
            if attempt == 0 { 1 } else { 2 }
        );
        assert_eq!(result.confirmed_generations, 1);
        assert_eq!(result.confirmed_input_tokens, Some(3));
        assert_eq!(result.confirmed_output_tokens, Some(2));
        assert_eq!(
            result.confirmed_attempt_usage,
            (attempt == 0).then_some(crate::swarm::ProviderAttemptUsage {
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            })
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if attempt == 2 { 0 } else { 2 }
        );
        assert_eq!(result.blocked_reason.is_some(), attempt != 0);
    }
    // A fresh role selection cannot turn the initial shared allowance into
    // a newly available cap, even with a different explicit user limit.
    let Err(error) = host.prepare_provider_role(&conversation, &tree, request()) else {
        panic!("separate fresh consent must not renew the run budget");
    };
    assert!(error.to_string().contains("cannot change"));
}

#[tokio::test]
async fn provider_role_native_dispatch_count_allowance_also_never_renews_between_consents() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    for attempt in 0..2 {
        let offer = host
            .prepare_provider_role(
                &conversation,
                &tree,
                ProviderRoleRequest {
                    total_count_requests: 1,
                    total_generation_requests: 2,
                    ..request()
                },
            )
            .unwrap();
        let code = offer.code().to_owned();
        let consent = host
            .confirm_provider_role(&conversation, &tree, offer, &code, soon())
            .unwrap();
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let result = host
            .execute_provider_role_inner(
                &conversation,
                &tree,
                consent,
                &CancellationToken::new(),
                NativeTransportSelection::Fixture(fixture),
            )
            .await
            .unwrap();
        assert!(result.blocked_reason.is_some());
        assert_eq!(result.run_balance.remaining_tokens, 120);
        assert_eq!(result.run_balance.remaining_counts, 0);
        assert_eq!(result.run_balance.remaining_generations, 2);
        assert_eq!(result.committed_generations, 0);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if attempt == 0 { 1 } else { 0 }
        );
    }
}

#[tokio::test]
async fn provider_role_native_dispatch_revoked_after_connection_before_count_enqueue_sends_nothing()
{
    for revoke_owner in [false, true] {
        let original = tempfile::tempdir().unwrap();
        let (conversation, mut host, tree) =
            fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
        let offer = host
            .prepare_provider_role(&conversation, &tree, request())
            .unwrap();
        let code = offer.code().to_owned();
        let consent = host
            .confirm_provider_role(&conversation, &tree, offer, &code, soon())
            .unwrap();
        let mut fixture = NativeRoleFixture::start().await;
        let hold = fixture.pause_before_count_enqueue();
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(fixture_count())
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(fixture_generation())
            .mount(&server)
            .await;
        let owner = Arc::clone(&host.project_owner.as_ref().unwrap().0);
        let submitter = conversation.submitter();
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(
            host.execute_provider_role_fixture_for_worker(
                &conversation,
                &tree,
                consent,
                &cancel,
                fixture
            ),
            async {
                tokio::time::timeout(Duration::from_secs(2), hold.entered())
                    .await
                    .unwrap();
                // Connected HTTP driver is paused, but the actual synchronous
                // Hyper enqueue has not happened. No HTTP is at the peer.
                assert!(server.received_requests().await.unwrap().is_empty());
                if revoke_owner {
                    owner.revoke();
                } else {
                    submitter.interrupt();
                }
                hold.release();
            }
        );
        let output = result.unwrap();
        assert!(output.blocked_reason.is_some());
        assert!(output.text.is_none());
        assert!(output.confirmed_attempt_usage.is_none());
        assert_eq!(output.reserved_counts, 1);
        assert_eq!(output.run_balance.remaining_counts, 1);
        assert_eq!(output.committed_generations, 0);
        assert_eq!(output.tokens_held_or_spent, 0);
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn provider_role_native_dispatch_revoked_before_generation_enqueue_does_not_disclose_again() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let mut fixture = NativeRoleFixture::start().await;
    let hold = fixture.pause_before_generation_enqueue();
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(fixture_count())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_generation())
        .mount(&server)
        .await;
    let submitter = conversation.submitter();
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(
        host.execute_provider_role_fixture_for_worker(
            &conversation,
            &tree,
            consent,
            &cancel,
            fixture
        ),
        async {
            tokio::time::timeout(Duration::from_secs(2), hold.entered())
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url.path(), "/v1/responses/input_tokens");
            submitter.interrupt();
            hold.release();
        }
    );
    let output = result.unwrap();
    assert!(output.blocked_reason.is_some());
    assert!(output.text.is_none());
    assert!(output.confirmed_attempt_usage.is_none());
    assert_eq!(output.reserved_counts, 1);
    assert_eq!(output.committed_generations, 1);
    // The converted generation reservation is deliberately conservative,
    // not a claim that the generation reached the provider.
    assert_eq!(
        output.unconfirmed_attempt,
        Some(crate::swarm::ProviderUnconfirmedUsage {
            reserved_tokens: 51,
            generation_submitted: false
        })
    );
    assert_eq!(output.tokens_held_or_spent, 51);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn provider_role_native_dispatch_late_text_rejected_but_settled_attempt_receipt_is_exact() {
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let mut fixture = NativeRoleFixture::start().await;
    let hold = fixture.pause_before_result_acceptance();
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(fixture_count())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_generation())
        .mount(&server)
        .await;
    let owner = Arc::clone(&host.project_owner.as_ref().unwrap().0);
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(
        host.execute_provider_role_fixture_for_worker(
            &conversation,
            &tree,
            consent,
            &cancel,
            fixture
        ),
        async {
            tokio::time::timeout(Duration::from_secs(2), hold.entered())
                .await
                .unwrap();
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
            owner.revoke();
            hold.release();
        }
    );
    let output = result.unwrap();
    assert!(output.blocked_reason.is_some());
    assert!(output.text.is_none());
    assert_eq!(
        output.confirmed_attempt_usage,
        Some(crate::swarm::ProviderAttemptUsage {
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        })
    );
    assert_eq!(output.unconfirmed_attempt, None);
    assert_eq!(output.tokens_held_or_spent, 5);
    assert_eq!(output.confirmed_generations, 1);
}

#[tokio::test]
async fn provider_role_native_dispatch_count_quota_failure_consumes_slot_and_freezes_fresh_grants()
{
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .mount(&server)
        .await;
    let output = host
        .execute_provider_role_fixture_for_worker(
            &conversation,
            &tree,
            consent,
            &CancellationToken::new(),
            fixture,
        )
        .await
        .unwrap();
    assert!(output.blocked_reason.as_deref().unwrap().contains("429"));
    assert_eq!(output.reserved_counts, 1);
    assert_eq!(output.run_balance.remaining_counts, 1);
    assert_eq!(output.run_balance.remaining_tokens, 120);
    assert_eq!(output.committed_generations, 0);
    assert!(output.run_balance.frozen);
    assert!(output.confirmed_attempt_usage.is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let Err(error) = host.prepare_provider_role(&conversation, &tree, request()) else {
        panic!("429 must not allow a fresh grant to reopen the same budget");
    };
    assert!(error.to_string().contains("frozen"));
}

fn change_private_fixture(tree: &mut PrivateProjectWorktree, path: &str, text: &str) {
    let old = tree.observe(&[path.to_owned()]).unwrap();
    let file = &old.files()[0];
    let edit = ProjectEdit {
        name: file.name.clone(),
        file_id: file.file_id,
        version: file.version,
        before_sha256: file.sha256.clone(),
        text: Some(text.into()),
        executable: None,
    };
    tree.accept_edits(old, vec![edit], &CancellationToken::new())
        .unwrap();
}

#[tokio::test]
async fn provider_role_native_owned_dispatch_keeps_whole_approval_and_selected_dependency_versions()
{
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, mut tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let scope_a = tree
        .capture_role_snapshot(&["a.txt".into()], false)
        .unwrap();
    let scope_b = tree
        .capture_role_snapshot(&["b.txt".into()], false)
        .unwrap();
    let whole = tree.capture_role_snapshot(&[], true).unwrap();
    assert_eq!(scope_a.files[0].name, "a.txt");
    assert_eq!(scope_b.files[0].name, "b.txt");
    assert!(whole.files.is_empty());
    let offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(&conversation, &tree, offer, &code, soon())
        .unwrap();
    let cancel = CancellationToken::new();
    let invocation = host
        .prepare_owned_dispatch(&conversation, &tree, consent, &cancel)
        .unwrap();

    // Owned invocation no longer borrows the mutable host or the tree.
    // The old public approval was globally exact and must still fail
    // after even an independent accepted private-file change.
    change_private_fixture(&mut tree, "b.txt", "new private b\n");
    assert!(scope_a.lease.live().is_ok());
    assert!(scope_b.lease.live().is_err());
    assert!(whole.lease.live().is_err());
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    let result = dispatch_prepared_native_invocation(
        invocation,
        &cancel,
        NativeTransportSelection::Fixture(fixture),
    )
    .await;
    assert!(result.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
    change_private_fixture(&mut tree, "a.txt", "new scoped a\n");
    assert!(scope_a.lease.live().is_err());
    assert_eq!(
        std::fs::read_to_string(original.path().join("a.txt")).unwrap(),
        "selected fixture\n"
    );
}

async fn owned_dispatch_fixture() -> (NativeRoleFixture, Arc<wiremock::MockServer>) {
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(fixture_count())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_generation())
        .mount(&server)
        .await;
    (fixture, server)
}

fn confirmed_owned_invocation(
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    cancel: &CancellationToken,
) -> PreparedNativeInvocation {
    let offer = host
        .prepare_provider_role(conversation, tree, request())
        .unwrap();
    let code = offer.code().to_owned();
    let consent = host
        .confirm_provider_role(conversation, tree, offer, &code, soon())
        .unwrap();
    host.prepare_owned_dispatch(conversation, tree, consent, cancel)
        .unwrap()
}

#[tokio::test]
async fn provider_role_native_two_independently_confirmed_owned_invocations_can_dispatch_together()
{
    let original = tempfile::tempdir().unwrap();
    let (conversation, mut host, tree) =
        fixture_project(&original, fixture_login(AUTHORITY, "fixture-inert-account"));
    let cancel = CancellationToken::new();
    let first = confirmed_owned_invocation(&mut host, &conversation, &tree, &cancel);
    let second = confirmed_owned_invocation(&mut host, &conversation, &tree, &cancel);
    let (fixture_a, server_a) = owned_dispatch_fixture().await;
    let (fixture_b, server_b) = owned_dispatch_fixture().await;
    let (a, b) = tokio::join!(
        dispatch_prepared_native_invocation(
            first,
            &cancel,
            NativeTransportSelection::Fixture(fixture_a)
        ),
        dispatch_prepared_native_invocation(
            second,
            &cancel,
            NativeTransportSelection::Fixture(fixture_b)
        ),
    );
    for (result, server) in [(a, server_a), (b, server_b)] {
        let result = result.unwrap().output;
        assert_eq!(result.blocked_reason, None);
        let receipt = result.confirmed_attempt_usage.unwrap();
        assert_eq!((receipt.input_tokens, receipt.output_tokens), (3, 2));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
    let final_offer = host
        .prepare_provider_role(&conversation, &tree, request())
        .unwrap();
    let balance = final_offer.run_balance();
    assert_eq!(
        (
            balance.remaining_tokens,
            balance.remaining_counts,
            balance.remaining_generations
        ),
        (110, 0, 0)
    );
}
