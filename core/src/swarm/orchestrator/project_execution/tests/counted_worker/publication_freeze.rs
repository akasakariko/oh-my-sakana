use super::*;
use crate::swarm::orchestrator::project_execution::native_worker_contract::{
    dispatch_owned_worker, PreparedWorkerInvocation,
};
use crate::swarm::orchestrator::provider_admission::NativeTransportSelection;
use crate::swarm::{BoardEntryKind, PauseReason, ProviderUnconfirmedUsage, TaskStatus};

fn other_input() -> WorkerInput {
    let mut input = native_worker_input();
    input.task.id = "task-c".into();
    input.task.worker_name = "fixture-worker-c".into();
    input.task.owned_files = vec!["c.txt".into()];
    input
}

async fn refusal_fixture(status: u16) -> (NativeRoleFixture, Arc<wiremock::MockServer>) {
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "response.input_tokens", "input_tokens": 3
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(status))
        .mount(&server)
        .await;
    (fixture, server)
}

async fn verify_enrollment(server: &wiremock::MockServer, count: Vec<u8>, generation: Vec<u8>) {
    assert_eq!(server.address().ip(), std::net::Ipv4Addr::LOCALHOST);
    verify_scoped_http(server, count, generation).await;
    let seen = server.received_requests().await.unwrap();
    assert_eq!(seen[0].url.path(), "/v1/responses/input_tokens");
    assert_eq!(seen[1].url.path(), "/v1/responses");
    for request in &seen {
        assert_eq!(request.headers["authorization"], "Bearer inert-fixture-key");
    }
}

struct ApprovedRefusal {
    invocation: PreparedWorkerInvocation,
    count: Vec<u8>,
    generation: Vec<u8>,
}

fn approve_refusal(
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
) -> ApprovedRefusal {
    let offer = host
        .prepare_native_project_worker(conversation, tree, &other_input(), worker_settings(2))
        .unwrap();
    let native = offer.approval();
    let count = native.count_json().as_bytes().to_vec();
    let generation = native.generation_json().as_bytes().to_vec();
    let code = native.code().to_owned();
    let consent = host
        .confirm_native_project_worker(conversation, tree, offer, &code, soon())
        .unwrap();
    let invocation = host
        .prepare_owned_worker_dispatch(conversation, tree, consent, &CancellationToken::new())
        .unwrap();
    ApprovedRefusal {
        invocation,
        count,
        generation,
    }
}

impl ApprovedRefusal {
    async fn dispatch(self, status: u16) {
        let (fixture, server) = refusal_fixture(status).await;
        let refused =
            dispatch_owned_worker(self.invocation, NativeTransportSelection::Fixture(fixture))
                .await
                .err()
                .expect("actually refused generation");
        verify_enrollment(&server, self.count, self.generation).await;
        assert!(
            matches!(&refused.kind, BackendError::Paused(PauseReason::ProviderRefused {
            role: SwarmRole::Worker, provider_id, http_status
        }) if provider_id=="openai" && *http_status==status)
        );
        assert_eq!(refused.usage, CallUsage::default());
        assert_eq!(
            refused.unconfirmed_charge(),
            Some(ProviderUnconfirmedUsage {
                reserved_tokens: 51,
                generation_submitted: true
            })
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stamped_worker_freeze_after_disk_staging_prevents_final_revision_swap() {
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    let (mut conversation, mut host, mut tree) = worker_project(&root);
    let digest = tree.tree_sha256();
    std::fs::write(root.join("a.txt"), "outside user edit\n").unwrap();
    let input = native_worker_input();
    let cancel = CancellationToken::new();
    let worker = dispatch_fixture(
        &mut host,
        &conversation,
        &tree,
        &input,
        Case::Applied,
        &cancel,
        worker_settings(2),
    )
    .await
    .unwrap_or_else(|e| panic!("{:?}", e.kind));
    let refusal = approve_refusal(&mut host, &conversation, &tree);
    let (start, go) = tokio::sync::oneshot::channel();
    let (done, wait) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(async move {
        go.await.unwrap();
        refusal.dispatch(401).await;
        done.send(()).unwrap();
    });
    // The original stamp and the first pre-staging check are both already valid.
    // The actual 401 must order before the final private revision pointer swap.
    let wait = Mutex::new(wait);
    tree.fixture_invalidate_before_native_install(move || {
        start.send(()).unwrap();
        wait.into_inner()
            .unwrap()
            .recv_timeout(Duration::from_secs(6))
            .unwrap();
    });
    let reply = worker
        .accept_private_proposal(&mut tree, &input, &cancel)
        .await;
    task.await.unwrap();
    assert_eq!(
        tree.revision(),
        0,
        "staged a.txt became visible despite the intervening authenticated 401"
    );
    let rejected = reply.expect_err("no private edit receipt");
    assert!(
        matches!(rejected.kind, BackendError::Blocked(_)),
        "{:?}",
        rejected.kind
    );
    assert_eq!(rejected.usage, exact_usage());
    assert_eq!(rejected.unconfirmed_charge(), None);
    assert_eq!(tree.tree_sha256(), digest);
    assert_eq!(
        tree.observe(&["a.txt".into()]).unwrap().files()[0]
            .text
            .as_deref(),
        Some("starting original\n")
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "outside user edit\n"
    );
    conversation.shutdown().await;
}

// This exercises the separate public typed decision API, not scheduling a
// Coordinator or Reviewer concurrently in a production Worker round.
#[tokio::test]
async fn previously_stamped_typed_decisions_do_not_publish_after_freeze() {
    for reviewer in [false, true] {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let input = native_worker_input();
        let cancel = CancellationToken::new();
        let checked = tree.verify_current(&mut ExactNativeCheck, &cancel).unwrap();
        let (offer, text) = if reviewer {
            (
                host.prepare_native_project_reviewer(
                    &conversation,
                    &tree,
                    NativeReviewerRequest {
                        round: 1,
                        request: &input.request,
                        checked: &checked,
                        user_corrections: &[],
                    },
                    worker_settings(2),
                )
                .unwrap(),
                review_json(),
            )
        } else {
            (
                host.prepare_native_project_coordinator(
                    &conversation,
                    &tree,
                    &input.request,
                    &[declared_check()],
                    vec![],
                    worker_settings(2),
                )
                .unwrap(),
                plan_json(&input.task),
            )
        };
        let stamped = dispatch_decision_fixture(&mut host, &conversation, &tree, offer, text).await;
        approve_refusal(&mut host, &conversation, &tree)
            .dispatch(429)
            .await;
        let rejected = if reviewer {
            stamped
                .accept_review_analysis(&tree, &checked, &cancel)
                .err()
        } else {
            stamped.accept_plan(&tree, &cancel).err()
        }
        .expect("no first visibility for a stamped decision after freeze");
        assert!(matches!(rejected.kind, BackendError::Blocked(_)));
        assert_eq!(rejected.usage, exact_usage());
        assert_eq!(rejected.unconfirmed_charge(), None);
        assert_eq!(tree.revision(), 0);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }
}

async fn start_two_tasks(
    endpoint: &mut NativeWorkerBrokerHost,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
) -> (BrokerApprovalEvidence, BrokerApprovalEvidence) {
    let Some(NativeProjectBrokerRequest::Decision(plan)) = endpoint.next_role().await else {
        panic!("expected actual Coordinator");
    };
    let offer = plan
        .prepare(host, conversation, vec![], worker_settings(3))
        .unwrap();
    let native = offer.approval().approval();
    let count = native.count_json().as_bytes().to_vec();
    let generation = native.generation_json().as_bytes().to_vec();
    let code = native.code().to_owned();
    let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
    let text = json!({"summary":"two independent fixture tasks","tasks":[native_worker_input().task, other_input().task],"checks":[declared_check()]}).to_string();
    let (fixture, server) = scoped_broker_fixture(&text).await;
    dispatch.execute_fixture(conversation, fixture).await;
    verify_enrollment(&server, count, generation).await;

    let first = endpoint.next().await.unwrap();
    let next = endpoint.next().await.unwrap();
    let (a, c) = if first.task_id() == "task-a" {
        (first, next)
    } else {
        (next, first)
    };
    assert_eq!(a.task_id(), "task-a");
    assert_eq!(c.task_id(), "task-c");
    let mut confirm = |request: NativeWorkerBrokerRequest| {
        let offer = request
            .prepare(host, conversation, worker_settings(3))
            .unwrap();
        let native = offer.approval().approval();
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        BrokerApprovalEvidence {
            dispatch,
            count,
            generation,
        }
    };
    (confirm(a), confirm(c))
}

fn round_route(
    root: &Path,
    tree: &PrivateProjectWorktree,
    registration: NativeWorkerBrokerRegistration,
) -> AuthorizedProjectRoute {
    let mut roles = native_broker_assignments();
    for role in [SwarmRole::Coordinator, SwarmRole::Reviewer] {
        let assignment = roles.roles.get_mut(&role).unwrap();
        assignment.provider_id = "openai".into();
        assignment.model_slug = MODEL.into();
        assignment.reference = MODEL.into();
    }
    AuthorizedProjectRoute {
        owner: tree.fixture_gate(),
        roles: registration.fixture_route(),
        checks: vec![declared_check()],
        verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
            calls: Arc::new(AtomicU32::new(0)),
            original: root.to_owned(),
        })),
        assignments: roles,
        after_accept: None,
    }
}

async fn actual_round(freeze_first: bool) {
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    let (mut conversation, mut host, tree) = worker_project(&root);
    let valid_text = scoped_proposal(&tree, "a.txt");
    let (registration, mut endpoint) = native_worker_broker(3).unwrap();
    let route = round_route(&root, &tree, registration);
    std::fs::write(root.join("a.txt"), "concurrent outside edit\n").unwrap();
    let mut handle = host
        .start_authorized_project(
            &conversation,
            tree,
            route,
            "two independent tasks".into(),
            SwarmRunOverrides {
                max_agents: Some(2),
                max_rounds: Some(1),
                token_budget: Some(120),
                ..Default::default()
            },
        )
        .unwrap();
    let (a, c) = start_two_tasks(&mut endpoint, &mut host, &conversation).await;
    let (mut good, good_server) = scoped_broker_fixture(&valid_text).await;
    let settled = good.pause_before_result_acceptance();
    let good_done = a.dispatch.start_fixture(good);
    settled.entered().await;
    let (mut denied, denied_server) = refusal_fixture(429).await;
    let frozen = denied.pause_before_result_acceptance();
    let mut second = Some((c.dispatch, denied));
    let mut refusal_done = None;
    if freeze_first {
        let (d, f) = second.take().unwrap();
        refusal_done = Some(d.start_fixture(f));
        frozen.entered().await;
    }
    settled.release();
    good_done.wait().await.unwrap();
    // Hold the 429 task's *return* until the scheduler has folded the
    // independently settled 3/2 worker. Thus join order cannot excuse loss
    // of the cause, and the positive control really commits before freeze.
    let task = loop {
        if let SwarmEvent::TaskUpdated { task } = handle.events.recv().await.unwrap() {
            if task.id == "task-a"
                && matches!(
                    task.status,
                    TaskStatus::Completed
                        | TaskStatus::Blocked
                        | TaskStatus::Cancelled
                        | TaskStatus::Failed
                )
            {
                break task;
            }
        }
    };
    if let Some((d, f)) = second {
        refusal_done = Some(d.start_fixture(f));
        frozen.entered().await;
    }
    frozen.release();
    refusal_done.unwrap().wait().await.unwrap();
    drain_fixture(&mut handle).await;
    verify_enrollment(&good_server, a.count, a.generation).await;
    verify_enrollment(&denied_server, c.count, c.generation).await;
    assert_report(&mut handle, &task, freeze_first);
    let limits = crate::client::restricted_budget::ProviderRunLimits {
        tokens: 120,
        count_requests: 3,
        generation_requests: 3,
    };
    let account = conversation.counted_swarm_session().unwrap();
    let ledger = handle
        .project_execution
        .as_ref()
        .unwrap()
        .owner
        .preview_provider_budget(limits, &account)
        .unwrap();
    assert_eq!(
        (
            ledger.frozen,
            ledger.remaining_tokens,
            ledger.remaining_counts,
            ledger.remaining_generations
        ),
        (true, 59, 0, 0)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "concurrent outside edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("c.txt")).unwrap(),
        "NOT_APPROVED_FOR_WORKER\n"
    );
    conversation.shutdown().await;
}

fn assert_report(
    handle: &mut crate::swarm::SwarmHandle,
    task: &crate::swarm::TaskRecord,
    freeze_first: bool,
) {
    let snapshot = handle.snapshot();
    let report = snapshot.report.as_ref().unwrap();
    let revision = handle
        .project_execution
        .as_ref()
        .unwrap()
        .state()
        .unwrap()
        .tree()
        .unwrap()
        .revision();
    let second_task = snapshot
        .tasks
        .iter()
        .find(|task| task.id == "task-c")
        .unwrap();
    assert_ne!(task.assigned_to, second_task.assigned_to);
    assert_eq!(second_task.status, TaskStatus::Blocked);
    assert!(second_task
        .reason
        .as_deref()
        .unwrap_or_default()
        .contains("429"));
    let good = snapshot
        .roster
        .iter()
        .find(|row| row.name == task.assigned_to)
        .unwrap();
    let denied = snapshot
        .roster
        .iter()
        .find(|row| row.name == second_task.assigned_to)
        .unwrap();
    assert_eq!(
        (
            good.usage.input_tokens,
            good.usage.output_tokens,
            good.usage.unconfirmed_submitted
        ),
        (3, 2, 0)
    );
    assert_eq!(
        (
            denied.usage.total_tokens(),
            denied.usage.unconfirmed_submitted,
            denied.usage.held_unconfirmed_tokens
        ),
        (0, 1, 51)
    );
    assert_eq!(
        (
            snapshot.usage.total_input_tokens,
            snapshot.usage.total_output_tokens,
            snapshot.usage.held_unconfirmed_tokens
        ),
        (6, 4, 51)
    );
    assert_eq!(
        revision,
        u64::from(!freeze_first),
        "task A {:?}; real 429; outcome {:?}",
        task.status,
        snapshot.outcome
    );
    let expected = if freeze_first {
        TaskStatus::Blocked
    } else {
        TaskStatus::Completed
    };
    assert_eq!(task.status, expected);
    assert!(
        !task.reason.as_deref().unwrap_or_default().contains("429"),
        "task A received a 200, not a 429"
    );
    assert_eq!(
        report
            .board_entries
            .iter()
            .filter(|e| e.kind == BoardEntryKind::PatchApplied)
            .count(),
        usize::from(!freeze_first)
    );
    assert_eq!(
        snapshot.outcome,
        Some(SwarmOutcome::Paused {
            reason: PauseReason::ProviderRefused {
                role: SwarmRole::Worker,
                provider_id: "openai".into(),
                http_status: 429
            }
        })
    );
    assert!(handle.take_verified_project().is_err());
}

#[tokio::test]
async fn settled_worker_folds_first_after_real_429_no_patch_or_lost_cause() {
    tokio::time::timeout(Duration::from_secs(14), actual_round(true))
        .await
        .unwrap();
}

#[tokio::test]
async fn already_accepted_revision_survives_later_real_429() {
    tokio::time::timeout(Duration::from_secs(14), actual_round(false))
        .await
        .unwrap();
}

// Both independent, actual generation requests arrive at their own fixed
// loopback peers before either response can close the shared run. Wiremock
// owns a separate thread per explicit listener; this synchronous responder
// barrier never holds a host, worker, session, or ledger lock.
async fn gated_wire_response(
    response: ResponseTemplate,
) -> (
    NativeRoleFixture,
    Arc<wiremock::MockServer>,
    Arc<tokio::sync::Notify>,
    std::sync::mpsc::SyncSender<()>,
) {
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"response.input_tokens","input_tokens":3
        })))
        .mount(&server)
        .await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&entered);
    let (release, receive) = std::sync::mpsc::sync_channel(1);
    let wait = Mutex::new(receive);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(4))
                .unwrap();
            response.clone()
        })
        .mount(&server)
        .await;
    (fixture, server, entered, release)
}

async fn wait_task_terminal(handle: &mut crate::swarm::SwarmHandle, id: &str) {
    loop {
        if let SwarmEvent::TaskUpdated { task } = handle.events.recv().await.unwrap() {
            if task.id == id
                && matches!(
                    task.status,
                    TaskStatus::Blocked
                        | TaskStatus::Cancelled
                        | TaskStatus::Failed
                        | TaskStatus::Completed
                )
            {
                break;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum InvalidReceipt {
    CountMismatch,
    TotalMismatch,
    Missing,
}

fn invalid_receipt(tree: &PrivateProjectWorktree, case: InvalidReceipt) -> ResponseTemplate {
    let mut response = json!({
        "object":"response","service_tier":"default","id":"fixture-inconsistent-usage","model":MODEL,"status":"completed",
        "output":[{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":scoped_proposal(tree,"a.txt")}]}],
        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
    });
    match case {
        // Internally consistent but different from the bound count.
        InvalidReceipt::CountMismatch => {
            response["usage"]["input_tokens"] = 4.into();
            response["usage"]["total_tokens"] = 6.into();
        }
        // The same exact count but internally inconsistent total.
        InvalidReceipt::TotalMismatch => response["usage"]["total_tokens"] = 9.into(),
        // A complete 200 with no billable receipt at all.
        InvalidReceipt::Missing => {
            response.as_object_mut().unwrap().remove("usage");
        }
    }
    ResponseTemplate::new(200).set_body_json(response)
}

#[derive(Clone, Copy)]
enum ReplyOrder {
    InvalidFirst,
    RefusalFirst,
    CancelBeforeReplies,
}

impl InvalidReceipt {
    fn expected_reason(self) -> &'static str {
        match self {
            Self::Missing => "UnverifiedUsage: response did not include a usage receipt",
            Self::CountMismatch | Self::TotalMismatch => {
                "UnverifiedUsage: returned usage or receipt binding could not be verified"
            }
        }
    }
}

async fn non_http_and_refusal_round(case: InvalidReceipt, order: ReplyOrder) {
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    let (mut conversation, mut host, tree) = worker_project(&root);
    let invalid = invalid_receipt(&tree, case);
    let (registration, mut endpoint) = native_worker_broker(3).unwrap();
    let route = round_route(&root, &tree, registration);
    std::fs::write(root.join("a.txt"), "outside concurrent edit\n").unwrap();
    let mut handle = host
        .start_authorized_project(
            &conversation,
            tree,
            route,
            "two independent tasks with distinct native HTTP results".into(),
            SwarmRunOverrides {
                max_agents: Some(2),
                max_rounds: Some(1),
                token_budget: Some(120),
                ..Default::default()
            },
        )
        .unwrap();
    let (a, c) = start_two_tasks(&mut endpoint, &mut host, &conversation).await;
    let (mut bad, bad_server, bad_arrived, bad_release) = gated_wire_response(invalid).await;
    let (mut denied, denied_server, deny_arrived, deny_release) =
        gated_wire_response(ResponseTemplate::new(429)).await;
    let bad_pause = bad.pause_before_result_acceptance();
    let deny_pause = denied.pause_before_result_acceptance();
    let a_done = a.dispatch.start_fixture(bad);
    let c_done = c.dispatch.start_fixture(denied);
    tokio::join!(bad_arrived.notified(), deny_arrived.notified());
    // Release only after BOTH generation bodies are physically received.
    if matches!(order, ReplyOrder::CancelBeforeReplies) {
        handle.stop();
        // The cancelled transports must end while the peers still withhold
        // both replies. Only then let the peers finish their responders.
        tokio::join!(bad_pause.entered(), deny_pause.entered());
        bad_release.send(()).unwrap();
        deny_release.send(()).unwrap();
        bad_pause.release();
        deny_pause.release();
        a_done.wait().await.unwrap();
        c_done.wait().await.unwrap();
    } else {
        if matches!(order, ReplyOrder::InvalidFirst) {
            bad_release.send(()).unwrap();
            bad_pause.entered().await;
            deny_release.send(()).unwrap();
            deny_pause.entered().await;
        } else {
            deny_release.send(()).unwrap();
            deny_pause.entered().await;
            bad_release.send(()).unwrap();
            bad_pause.entered().await;
        }
        // Always fold the genuine refusal first, independent of actual
        // freeze order, and keep both native terminal reasons.
        deny_pause.release();
        c_done.wait().await.unwrap();
        wait_task_terminal(&mut handle, "task-c").await;
        bad_pause.release();
        a_done.wait().await.unwrap();
    }
    verify_enrollment(&bad_server, a.count, a.generation).await;
    verify_enrollment(&denied_server, c.count, c.generation).await;
    drain_fixture(&mut handle).await;
    assert_first_freeze_report(&mut handle, case, order);
    assert_round_balance_original(&handle, &conversation, &root);
    conversation.shutdown().await;
}

fn assert_round_balance_original(
    handle: &crate::swarm::SwarmHandle,
    conversation: &Conversation,
    root: &Path,
) {
    let limits = crate::client::restricted_budget::ProviderRunLimits {
        tokens: 120,
        count_requests: 3,
        generation_requests: 3,
    };
    let account = conversation.counted_swarm_session().unwrap();
    let balance = handle
        .project_execution
        .as_ref()
        .unwrap()
        .owner
        .preview_provider_budget(limits, &account)
        .unwrap();
    assert_eq!(
        (
            balance.remaining_tokens,
            balance.remaining_counts,
            balance.remaining_generations,
            balance.frozen
        ),
        (13, 0, 0, true)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "outside concurrent edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("c.txt")).unwrap(),
        "NOT_APPROVED_FOR_WORKER\n"
    );
}

fn assert_first_freeze_report(
    handle: &mut crate::swarm::SwarmHandle,
    case: InvalidReceipt,
    order: ReplyOrder,
) {
    let snapshot = handle.snapshot();
    let (a, b) = (
        snapshot.tasks.iter().find(|t| t.id == "task-a").unwrap(),
        snapshot.tasks.iter().find(|t| t.id == "task-c").unwrap(),
    );
    assert_ne!(a.assigned_to, b.assigned_to);
    if matches!(order, ReplyOrder::CancelBeforeReplies) {
        for task in [a, b] {
            assert_eq!(task.status, TaskStatus::Cancelled);
            let reason = task.reason.as_deref().unwrap_or_default();
            assert!(!reason.contains("UnverifiedUsage") && !reason.contains("429"));
        }
    } else {
        assert_eq!(a.status, TaskStatus::Blocked, "actual receipt {:?}", case);
        assert!(
            a.reason
                .as_deref()
                .unwrap_or_default()
                .contains(case.expected_reason()),
            "{:?}",
            a.reason
        );
        assert!(!a.reason.as_deref().unwrap_or_default().contains("429"));
        assert_eq!(b.status, TaskStatus::Blocked);
        assert!(b.reason.as_deref().unwrap_or_default().contains("429"));
    }
    for name in [&a.assigned_to, &b.assigned_to] {
        let row = snapshot
            .roster
            .iter()
            .find(|row| &row.name == name)
            .unwrap();
        assert_eq!(
            (
                row.usage.total_tokens(),
                row.usage.unconfirmed_submitted,
                row.usage.held_unconfirmed_tokens
            ),
            (0, 1, 51)
        );
    }
    assert_eq!(
        (
            snapshot.usage.total_input_tokens,
            snapshot.usage.total_output_tokens,
            snapshot.usage.held_unconfirmed_tokens
        ),
        (3, 2, 102)
    );
    assert_eq!(
        handle
            .project_execution
            .as_ref()
            .unwrap()
            .state()
            .unwrap()
            .tree()
            .unwrap()
            .revision(),
        0
    );
    assert!(snapshot
        .report
        .as_ref()
        .unwrap()
        .board_entries
        .iter()
        .all(|e| e.kind != BoardEntryKind::PatchApplied));
    assert!(handle.take_verified_project().is_err());
    match order {
        ReplyOrder::InvalidFirst => {
            assert!(
                matches!(snapshot.outcome,Some(SwarmOutcome::Blocked{ref reason}) if reason.contains(case.expected_reason())),
                "earlier unverified receipt froze run: {:?}",
                snapshot.outcome
            );
        }
        ReplyOrder::RefusalFirst => assert_eq!(
            snapshot.outcome,
            Some(SwarmOutcome::Paused {
                reason: PauseReason::ProviderRefused {
                    role: SwarmRole::Worker,
                    provider_id: "openai".into(),
                    http_status: 429
                }
            })
        ),
        ReplyOrder::CancelBeforeReplies => {
            assert_eq!(snapshot.outcome, Some(SwarmOutcome::Cancelled));
        }
    }
}

#[tokio::test]
async fn invalid_receipt_freezes_first_even_if_later_http_refusal_folds_first() {
    tokio::time::timeout(
        Duration::from_secs(14),
        non_http_and_refusal_round(InvalidReceipt::CountMismatch, ReplyOrder::InvalidFirst),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn actual_http_refusal_freezes_first_despite_later_unverified_receipt() {
    tokio::time::timeout(
        Duration::from_secs(14),
        non_http_and_refusal_round(InvalidReceipt::CountMismatch, ReplyOrder::RefusalFirst),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_usage_first_freezes_before_later_http_refusal() {
    tokio::time::timeout(
        Duration::from_secs(14),
        non_http_and_refusal_round(InvalidReceipt::Missing, ReplyOrder::InvalidFirst),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_usage_after_frozen_ledger_is_still_own_unverified_receipt() {
    tokio::time::timeout(
        Duration::from_secs(14),
        non_http_and_refusal_round(InvalidReceipt::Missing, ReplyOrder::RefusalFirst),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn internally_inconsistent_usage_preserves_actual_order_in_both_directions() {
    for order in [ReplyOrder::InvalidFirst, ReplyOrder::RefusalFirst] {
        tokio::time::timeout(
            Duration::from_secs(14),
            non_http_and_refusal_round(InvalidReceipt::TotalMismatch, order),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn explicit_stop_when_both_generation_replies_are_withheld_keeps_cancelled() {
    tokio::time::timeout(
        Duration::from_secs(14),
        non_http_and_refusal_round(InvalidReceipt::Missing, ReplyOrder::CancelBeforeReplies),
    )
    .await
    .unwrap();
}

// Both control paths physically submit the generation, but deliberately
// hold the missing-usage response at the fixture peer until the invocation
// has ended. A cancellation or expiry cannot fabricate observed receipt
// evidence merely because the server would otherwise return such a body.
async fn unreceived_missing_usage(expire: bool) {
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    let (mut conversation, mut host, tree) = worker_project(&root);
    let input = native_worker_input();
    let (fixture, server, received, release) =
        gated_wire_response(invalid_receipt(&tree, InvalidReceipt::Missing)).await;
    let offer = host
        .prepare_native_project_worker(&conversation, &tree, &input, worker_settings(2))
        .unwrap();
    let count = offer.approval().count_json().as_bytes().to_vec();
    let generation = offer.approval().generation_json().as_bytes().to_vec();
    let code = offer.approval().code().to_owned();
    let expires = if expire {
        Instant::now() + Duration::from_secs(2)
    } else {
        soon()
    };
    let consent = host
        .confirm_native_project_worker(&conversation, &tree, offer, &code, expires)
        .unwrap();
    let cancel = CancellationToken::new();
    let invocation = host
        .prepare_owned_worker_dispatch(&conversation, &tree, consent, &cancel)
        .unwrap();
    let dispatched = dispatch_owned_worker(invocation, NativeTransportSelection::Fixture(fixture));
    tokio::pin!(dispatched);
    tokio::select! {
        () = received.notified() => {}
        _ = &mut dispatched => panic!("actual generation did not reach the held loopback response"),
    }
    if !expire {
        cancel.cancel();
    }
    let error = dispatched
        .await
        .err()
        .expect("held response cannot yield a result");
    release.send(()).unwrap();
    verify_enrollment(&server, count, generation).await;
    assert!(!error.observed_provider_failure());
    if expire {
        assert!(
            matches!(error.kind,BackendError::Blocked(ref reason) if reason.contains("NoConsent"))
        );
    } else {
        assert!(matches!(error.kind, BackendError::Cancelled));
    }
    assert_eq!(error.usage, CallUsage::default());
    assert_eq!(
        error.unconfirmed_charge(),
        Some(ProviderUnconfirmedUsage {
            reserved_tokens: 51,
            generation_submitted: true
        })
    );
    assert_eq!(tree.revision(), 0);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "starting original\n"
    );
    conversation.shutdown().await;
}

#[tokio::test]
async fn unreceived_missing_usage_cannot_turn_cancel_or_expiry_into_observed_failure() {
    for expire in [false, true] {
        tokio::time::timeout(Duration::from_secs(8), unreceived_missing_usage(expire))
            .await
            .unwrap();
    }
}
