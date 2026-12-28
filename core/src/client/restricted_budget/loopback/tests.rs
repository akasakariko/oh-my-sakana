use super::*;
use ::http::header;
use wiremock::{
    matchers::{method, path},
    Mock, Request as Received, Respond, ResponseTemplate,
};

const LIVE: Duration = Duration::from_secs(90);

async fn mount<R: Respond + 'static>(host: &CountedHost, lane: Lane, reply: R) {
    Mock::given(method("POST"))
        .and(path(format!("/v1/{}", lane.path())))
        .respond_with(reply)
        .mount(&Peer::get(host).server)
        .await;
}

fn counted() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "object": "response.input_tokens", "input_tokens": 3
    }))
}

fn completed() -> ResponseTemplate {
    completed_at_tier("default")
}

fn completed_at_tier(tier: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "object": "response","service_tier":tier, "id": "opaque-only-local", "model": MODEL, "status": "completed",
        "output": [{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Fixture reply"}]}],
        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
    }))
}

async fn observed(host: &CountedHost) -> Vec<Received> {
    Peer::get(host).server.received_requests().await.unwrap()
}

fn ledger(host: &CountedHost) -> (u64, u32, u32) {
    let state = host.state.lock().unwrap();
    (state.remaining, state.count_left, state.send_left)
}

async fn attempt(host: &CountedHost) -> Result<Outcome, Error> {
    host.attempt(INSTRUCTIONS, TEXT, CAP, &CancellationToken::new())
        .await
}

#[tokio::test]
async fn restricted_budget_socket_observes_two_prepaid_single_use_lanes() {
    let host = Peer::host(19, 2, 1, LIVE).await;
    let witness = Arc::new(Mutex::new(Vec::new()));
    for (lane, reply) in [(Lane::Count, counted()), (Lane::Generation, completed())] {
        let host_ref = Arc::downgrade(&host);
        let seen = Arc::clone(&witness);
        mount(&host, lane, move |_request: &Received| {
            seen.lock()
                .unwrap()
                .push((lane, ledger(&host_ref.upgrade().unwrap())));
            reply.clone()
        })
        .await;
    }
    let outcome = attempt(&host).await.unwrap();
    assert_eq!(outcome.text.as_deref(), Some("Fixture reply"));
    assert_eq!(outcome.response_id.as_str(), "opaque-only-local");
    assert_eq!(outcome.usage, UsageStatus::Confirmed);
    assert_eq!(
        *witness.lock().unwrap(),
        vec![(Lane::Count, (3, 1, 0)), (Lane::Generation, (0, 1, 0))]
    );
    assert_eq!(ledger(&host), (14, 1, 0));
    let requests = observed(&host).await;
    assert_eq!(requests.len(), 2);
    let InvocationScope::Exact { roles, .. } = &host.scope else {
        panic!("expected exact role scope");
    };
    let approved = roles.get(&SwarmRole::Worker).unwrap();
    assert_eq!(requests[0].body, approved.count);
    assert_eq!(requests[1].body, approved.generation);
    for request in requests {
        assert_eq!(request.headers[header::HOST], "localhost");
        assert!(request.headers.keys().all(|name| [
            header::HOST,
            header::CONTENT_TYPE,
            header::CONTENT_LENGTH
        ]
        .contains(name)));
    }
}

#[tokio::test]
async fn restricted_budget_socket_denies_unapproved_body_budget_expiry_and_revoke_before_disclosure(
) {
    let host = Peer::host(19, 5, 3, LIVE).await;
    let c = CancellationToken::new();
    assert_eq!(
        host.attempt("Different role", TEXT, CAP, &c).await,
        Err(Error::NoConsent)
    );
    assert_eq!(
        host.attempt(INSTRUCTIONS, "Different task", CAP, &c).await,
        Err(Error::NoConsent)
    );
    assert_eq!(
        host.attempt(INSTRUCTIONS, TEXT, CAP + 1, &c).await,
        Err(Error::NoConsent)
    );
    assert_eq!(
        host.attempt(INSTRUCTIONS, TEXT, 20, &c).await,
        Err(Error::NoConsent)
    );
    host.revoke().unwrap();
    assert_eq!(attempt(&host).await, Err(Error::NoConsent));
    assert!(observed(&host).await.is_empty());

    let expired = Peer::host(19, 1, 1, Duration::ZERO).await;
    assert_eq!(attempt(&expired).await, Err(Error::NoConsent));
    assert!(observed(&expired).await.is_empty());
}

#[tokio::test]
async fn restricted_budget_socket_revocation_at_count_suppresses_generation() {
    let host = Peer::host(38, 3, 2, LIVE).await;
    let host_ref = Arc::downgrade(&host);
    mount(&host, Lane::Count, move |_request: &Received| {
        host_ref.upgrade().unwrap().revoke().unwrap();
        counted()
    })
    .await;
    assert_eq!(attempt(&host).await, Err(Error::NoConsent));
    assert_eq!(observed(&host).await.len(), 1);
    assert_eq!(attempt(&host).await, Err(Error::NoConsent));
    assert_eq!(observed(&host).await.len(), 1);
}

#[tokio::test]
async fn restricted_budget_socket_requires_a_new_budgeted_attempt_on_service_failure() {
    let host = Peer::host(80, 4, 2, LIVE).await;
    mount(&host, Lane::Count, counted()).await;
    mount(
        &host,
        Lane::Generation,
        ResponseTemplate::new(503).insert_header("retry-after", "0"),
    )
    .await;
    assert_eq!(attempt(&host).await, Err(Error::UnexpectedHttpStatus(503)));
    assert_eq!(observed(&host).await.len(), 2);
    assert_eq!(ledger(&host), (61, 3, 1));
    assert_eq!(attempt(&host).await, Err(Error::UnexpectedHttpStatus(503)));
    assert_eq!(ledger(&host), (42, 2, 0));
    assert_eq!(attempt(&host).await, Err(Error::SendLimit));
    let paths: Vec<_> = observed(&host)
        .await
        .iter()
        .map(|r| r.url.path().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            "/v1/responses/input_tokens",
            "/v1/responses",
            "/v1/responses/input_tokens",
            "/v1/responses"
        ]
    );
}

#[tokio::test]
async fn restricted_budget_socket_refuses_redirect_encoded_or_oversized_count_replies() {
    for (reply, error) in [
        (
            ResponseTemplate::new(307).insert_header("location", "/must-not-follow"),
            Error::UnexpectedHttpStatus(307),
        ),
        (
            counted().insert_header("content-encoding", "gzip"),
            Error::InvalidResponse,
        ),
        (
            ResponseTemplate::new(200).set_body_raw(vec![b' '; 4097], "application/json"),
            Error::ResponseTooLarge,
        ),
    ] {
        let host = Peer::host(19, 1, 1, LIVE).await;
        mount(&host, Lane::Count, reply).await;
        assert_eq!(attempt(&host).await, Err(error));
        let requests = observed(&host).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/v1/responses/input_tokens");
        assert_eq!(ledger(&host), (19, 0, 1));
    }
}

#[tokio::test]
async fn restricted_budget_socket_cancel_after_peer_observes_generation_keeps_debit() {
    let host = Peer::host(60, 2, 1, LIVE).await;
    mount(&host, Lane::Count, counted()).await;
    let notified = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::clone(&notified);
    mount(&host, Lane::Generation, move |_request: &Received| {
        seen.notify_one();
        completed().set_delay(Duration::from_secs(30))
    })
    .await;
    let cancel = CancellationToken::new();
    let run = host.attempt(INSTRUCTIONS, TEXT, CAP, &cancel);
    tokio::pin!(run);
    tokio::select! {
        () = notified.notified() => {},
        early = &mut run => panic!("generation should still be pending: {early:?}"),
    }
    cancel.cancel();
    assert_eq!(run.await, Err(Error::Cancelled));
    assert_eq!(ledger(&host), (41, 1, 0));
    assert_eq!(observed(&host).await.len(), 2);
}

#[tokio::test]
async fn legitimate_output_cap_and_refusal_keep_metered_tokens_without_a_patch_or_retry() {
    for capped in [true, false] {
        let host = Peer::host(50, 2, 2, LIVE).await;
        mount(&host, Lane::Count, counted()).await;
        let (status, item_status) = if capped {
            ("incomplete", "incomplete")
        } else {
            ("completed", "completed")
        };
        let (details, part) = if capped {
            (
                serde_json::json!({"reason":"max_output_tokens"}),
                serde_json::json!({"type":"output_text","text":"not a complete edit"}),
            )
        } else {
            (
                serde_json::Value::Null,
                serde_json::json!({"type":"refusal","refusal":"inert provider refusal"}),
            )
        };
        let reply = serde_json::json!({"object":"response","id":"terminal-fixture","model":MODEL,"service_tier":"default",
            "status":status,"incomplete_details":details,"output":[{"type":"message","role":"assistant","status":item_status,"content":[part]}],
            "usage":{"input_tokens":3,"output_tokens":16,"total_tokens":19,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}});
        mount(
            &host,
            Lane::Generation,
            ResponseTemplate::new(200).set_body_json(reply),
        )
        .await;
        let got = attempt(&host).await.unwrap();
        assert_eq!(got.usage, UsageStatus::Confirmed);
        let confirmed = got.confirmed_attempt_usage.unwrap();
        assert_eq!((confirmed.input_tokens, confirmed.output_tokens), (3, 16));
        assert_eq!(ledger(&host), (31, 1, 1));
        assert!(got.text.is_none());
        let reason = got.nonproposal_reason.unwrap();
        assert!(reason.contains(if capped { "maximum output" } else { "declined" }));
        assert_eq!(observed(&host).await.len(), 2);
    }
}

#[tokio::test]
async fn restricted_budget_socket_auth_or_quota_denial_freezes_new_admission_without_fallback() {
    for (status, lane) in [
        (401, Lane::Count),
        (403, Lane::Generation),
        (429, Lane::Generation),
    ] {
        let host = Peer::host(100, 5, 4, LIVE).await;
        if lane == Lane::Generation {
            mount(&host, Lane::Count, counted()).await;
        }
        mount(&host, lane, ResponseTemplate::new(status)).await;
        assert_eq!(
            attempt(&host).await,
            Err(Error::UnexpectedHttpStatus(status))
        );
        assert_eq!(attempt(&host).await, Err(Error::Frozen));
        assert_eq!(
            observed(&host).await.len(),
            if lane == Lane::Count { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn restricted_budget_mismatched_tier_settles_only_tokens_and_keeps_first_cause() {
    for earlier_refusal in [false, true] {
        let host = Peer::host(100, 3, 2, LIVE).await;
        mount(&host, Lane::Count, counted()).await;
        let weak = Arc::downgrade(&host);
        mount(&host, Lane::Generation, move |_request: &Received| {
            if earlier_refusal {
                assert_eq!(
                    weak.upgrade().unwrap().observe_wire_result::<()>(
                        SwarmRole::Reviewer,
                        Err(Error::UnexpectedHttpStatus(429))
                    ),
                    Err(Error::UnexpectedHttpStatus(429))
                );
            }
            completed_at_tier("priority")
        })
        .await;
        let first = if earlier_refusal {
            Error::UnexpectedHttpStatus(429)
        } else {
            Error::ServiceTierMismatch
        };
        let error = attempt(&host).await.unwrap_err();
        assert_eq!(
            error,
            if earlier_refusal {
                Error::Frozen
            } else {
                first
            }
        );
        assert_eq!(attempt(&host).await, Err(Error::Frozen));
        assert_eq!(observed(&host).await.len(), 2);
        let state = host.state.lock().unwrap();
        let worker = state.roles.get(&SwarmRole::Worker).unwrap();
        assert_eq!(
            (
                worker.confirmed_input,
                worker.confirmed_output,
                worker.confirmed_sends,
                worker.held_or_spent_tokens,
                state.remaining
            ),
            (3, 2, 1, 5, 95)
        );
        assert_eq!(state.first_freeze.unwrap().error, first);
    }
}

#[tokio::test]
async fn restricted_budget_settles_an_already_handed_off_receipt_after_shared_quota_freeze() {
    let host = Peer::host(100, 4, 3, LIVE).await;
    mount(&host, Lane::Count, counted()).await;
    let weak = Arc::downgrade(&host);
    // Deterministic interleaving: this generation has reached the independent
    // local peer. Another lane reports a refusal before its valid response
    // returns. The freeze itself is also exercised with real HTTP elsewhere.
    mount(&host, Lane::Generation, move |_request: &Received| {
        assert_eq!(
            weak.upgrade().unwrap().observe_wire_result::<()>(
                SwarmRole::Reviewer,
                Err(Error::UnexpectedHttpStatus(429))
            ),
            Err(Error::UnexpectedHttpStatus(429))
        );
        completed()
    })
    .await;
    // Neither an answer nor a new disclosure is admissible after the freeze.
    assert_eq!(attempt(&host).await, Err(Error::Frozen));
    assert_eq!(attempt(&host).await, Err(Error::Frozen));
    assert_eq!(observed(&host).await.len(), 2);
    let state = host.state.lock().unwrap();
    let worker = state.roles.get(&SwarmRole::Worker).unwrap();
    // The unaltered, same-exchange actual receipt is not lost or counted twice.
    assert_eq!(
        (
            worker.confirmed_sends,
            worker.confirmed_input,
            worker.confirmed_output
        ),
        (1, 3, 2)
    );
    assert_eq!(
        (
            worker.held_or_spent_tokens,
            state.remaining,
            state.first_freeze.is_some()
        ),
        (5, 95, true)
    );
}

#[tokio::test]
async fn restricted_budget_socket_another_run_cannot_spend_an_identical_fixture_request() {
    let source = Peer::host(19, 1, 1, LIVE).await;
    let other = Peer::host(19, 1, 1, LIVE).await;
    let cancel = CancellationToken::new();
    let mut held = source
        .reserve_count(SwarmRole::Worker, CAP, &cancel)
        .unwrap();
    let (count, _) = CountedHost::prepare_bodies(INSTRUCTIONS, TEXT, CAP).unwrap();
    let request = source
        .wire
        .build(held.count.take().unwrap(), count)
        .unwrap();
    assert!(matches!(
        other.wire.count(&other, request, None, &cancel).await,
        Err(Error::NoConsent)
    ));
    assert!(observed(&source).await.is_empty());
    assert!(observed(&other).await.is_empty());
    assert_eq!(ledger(&other), (19, 1, 1));
}

#[tokio::test]
async fn restricted_budget_role_accounts_share_budget_without_mixing_unknown_usage() {
    let host = Peer::host(38, 4, 3, LIVE).await;
    mount(&host, Lane::Count, counted()).await;
    let calls = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&calls);
    mount(&host, Lane::Generation, move |_request: &Received| {
        if seen.fetch_add(1, Ordering::Relaxed) == 0 {
            ResponseTemplate::new(503)
        } else {
            completed()
        }
    })
    .await;

    // Worker committed the full amount and its usage is uncertain.
    assert_eq!(attempt(&host).await, Err(Error::UnexpectedHttpStatus(503)));
    // Reviewer has a different exact approved context, but the same run budget.
    let reviewer = host
        .attempt_role(
            SwarmRole::Reviewer,
            REVIEW_INSTRUCTIONS,
            TEXT,
            CAP,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(reviewer.usage, UsageStatus::Confirmed);
    // Only 14 tokens remain. The worker cannot retry the 16-token reservation.
    assert_eq!(attempt(&host).await, Err(Error::InsufficientBudget));
    assert_eq!(observed(&host).await.len(), 4);

    let state = host.state.lock().unwrap();
    let worker = state.roles.get(&SwarmRole::Worker).unwrap();
    assert_eq!(
        *worker,
        RoleLedger {
            count_slots: 1,
            committed_sends: 1,
            held_or_spent_tokens: 19,
            ..Default::default()
        }
    );
    let reviewer = state.roles.get(&SwarmRole::Reviewer).unwrap();
    assert_eq!(
        *reviewer,
        RoleLedger {
            count_slots: 1,
            committed_sends: 1,
            held_or_spent_tokens: 5,
            confirmed_input: 3,
            confirmed_output: 2,
            confirmed_sends: 1
        }
    );
    assert_eq!(
        state.remaining
            + state
                .roles
                .values()
                .map(|m| m.held_or_spent_tokens)
                .sum::<u64>(),
        38
    );
}

#[tokio::test]
async fn restricted_budget_role_context_never_crosses_roles_or_starts_local_verifier() {
    let host = Peer::host(38, 3, 2, LIVE).await;
    let c = CancellationToken::new();
    assert_eq!(
        host.attempt_role(SwarmRole::Reviewer, INSTRUCTIONS, TEXT, CAP, &c)
            .await,
        Err(Error::NoConsent)
    );
    assert_eq!(
        host.attempt_role(SwarmRole::Coordinator, INSTRUCTIONS, TEXT, CAP, &c)
            .await,
        Err(Error::NoConsent)
    );
    assert_eq!(
        host.attempt_role(SwarmRole::Verifier, INSTRUCTIONS, TEXT, CAP, &c)
            .await,
        Err(Error::UnsupportedScope)
    );
    assert_eq!(ledger(&host), (38, 3, 2));
    assert!(observed(&host).await.is_empty());
}

#[tokio::test]
async fn restricted_budget_role_frozen_after_conversion_blocks_pending_generation() {
    let host = Peer::host(40, 2, 2, LIVE).await;
    mount(&host, Lane::Count, counted()).await;
    mount(&host, Lane::Generation, completed()).await;
    let c = CancellationToken::new();
    let (count, generation) = CountedHost::prepare_bodies(INSTRUCTIONS, TEXT, CAP).unwrap();
    let mut permit = host.reserve_count(SwarmRole::Worker, CAP, &c).unwrap();
    let request = host
        .wire
        .build(permit.count.take().unwrap(), count)
        .unwrap();
    let exact = Arc::clone(&request.key);
    let receipt = host.wire.count(&host, request, None, &c).await.unwrap();
    let slot = permit.convert(&host, receipt, &exact, &c).unwrap();
    let request = host.wire.build(slot, generation).unwrap();
    // Another lane reported a provider quota refusal before this handoff.
    assert_eq!(
        host.observe_wire_result::<()>(SwarmRole::Reviewer, Err(Error::UnexpectedHttpStatus(429))),
        Err(Error::UnexpectedHttpStatus(429))
    );
    assert!(matches!(
        host.wire.send_once(&host, request, None, &c).await,
        Err(Error::Frozen)
    ));
    assert_eq!(observed(&host).await.len(), 1);
    assert_eq!(ledger(&host), (21, 1, 1));
}
