use super::*;
use crate::agent::{AgentState, UiKind};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::MiddlewareActivation;
use crate::session::{client::Conversation, store::SessionStore};
use crate::swarm::{
    FindingSeverity, ProjectSelection, ReviewFinding, ReviewVerdict, RoleAssignment,
    RoleExecutionKind, SwarmEvent, SwarmHostIntake, SwarmOutcome, SwarmPlan, SwarmRole,
    SwarmRunOverrides,
};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

fn session(root: &Path) -> Conversation {
    Conversation::spawn_unchecked(
        AgentState::new(LlmClient::new_null(), root)
            .with_policy(Policy::workspace_write([root.to_owned()]))
            .with_ui_kind(&UiKind::Cli)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_session_store(Arc::new(SessionStore::in_memory())),
    )
}
fn assignments() -> ResolvedAssignments {
    let roles = SwarmRole::ALL
        .into_iter()
        .map(|role| {
            let assignment = if role == SwarmRole::Verifier {
                RoleAssignment::local_checks()
            } else {
                RoleAssignment {
                    role,
                    execution_kind: RoleExecutionKind::Model,
                    provider_id: "offline-fixture".into(),
                    model_slug: format!("fixture-{}", role.as_str()),
                    reference: "fixture".into(),
                    effort: None,
                    inherited_from_session: false,
                    cross_provider: false,
                }
            };
            (role, assignment)
        })
        .collect();
    ResolvedAssignments {
        session_provider_id: "offline-fixture".into(),
        session_model: "fixture".into(),
        roles,
    }
}
fn declared_check() -> PlannedCheck {
    PlannedCheck {
        name: "private fixture".into(),
        command: "native equality check".into(),
    }
}

struct InertRoleRoute {
    bad_plan: bool,
    stale_review: bool,
    workers: AtomicU32,
    reviews: AtomicU32,
    hold_proposal: Option<Arc<AcceptBarrier>>,
    hold_aborted_repair: Option<Arc<AcceptBarrier>>,
}
impl InertRoleRoute {
    fn new(
        bad_plan: bool,
        stale_review: bool,
        hold_aborted_repair: Option<Arc<AcceptBarrier>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            bad_plan,
            stale_review,
            workers: AtomicU32::new(0),
            reviews: AtomicU32::new(0),
            hold_proposal: None,
            hold_aborted_repair,
        })
    }
}
impl ProjectRoles for InertRoleRoute {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        scope: &'a [String],
        checks: &'a [PlannedCheck],
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            assert_eq!(scope, &["a.txt", "b.txt"]);
            let tasks = ["alpha", "beta"]
                .into_iter()
                .map(|id| PlannedTask {
                    id: id.into(),
                    worker_name: id.into(),
                    title: id.into(),
                    instructions: "inspect selected private file".into(),
                    context_files: vec!["b.txt".into()],
                    owned_files: vec!["a.txt".into()],
                })
                .collect();
            let mut requested = checks.to_vec();
            if self.bad_plan {
                requested[0].command = "unapproved synthetic check".into();
            }
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "two overlapping private edits".into(),
                    tasks,
                    checks: requested,
                },
                usage: CallUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }
    fn propose<'a>(
        &'a self,
        input: ProjectWorkerRequest,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>> {
        Box::pin(async move {
            self.workers.fetch_add(1, Ordering::SeqCst);
            if let Some(held) = self
                .hold_aborted_repair
                .as_ref()
                .filter(|_| input.round == 2)
            {
                held.entered.notify_one();
                held.release.notified().await;
                return Err(BackendError::Blocked("private repair cannot finish".into()).into());
            }
            if let Some(held) = &self.hold_proposal {
                held.entered.notify_one();
                held.release.notified().await;
            }
            assert_eq!(input.owned.len(), 1);
            let file = &input.owned[0];
            assert_eq!(file.name, "a.txt");
            assert!(!file.text.as_deref().unwrap().contains("outside user edit"));
            assert_eq!(input.context[0].name, "b.txt");
            assert_eq!(
                input.context[0].text.as_deref(),
                Some("unchanged contextual record\n")
            );
            if input.round == 2 {
                assert!(input.repair_feedback.is_some());
            }
            let text = format!(
                "{}{} round {}\n",
                file.text.as_deref().unwrap(),
                input.task.id,
                input.round
            );
            let edit = ProjectEdit {
                name: file.name.clone(),
                file_id: file.file_id,
                version: file.version,
                before_sha256: file.sha256.clone(),
                text: Some(text),
                executable: None,
            };
            Ok(ProjectWorkerReply {
                edits: vec![edit],
                summary: "inert typed proposal".into(),
                handoff_note: Some("fixture handoff".into()),
                usage: CallUsage {
                    input_tokens: 2,
                    output_tokens: 2,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
                publication: None,
            })
        })
    }
    fn review<'a>(
        &'a self,
        mut call: IndependentReviewCall,
        input: ReviewInput,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>> {
        Box::pin(async move {
            self.reviews.fetch_add(1, Ordering::SeqCst);
            assert_eq!(input.diff.changed_files, vec!["a.txt"]);
            assert!(!input.diff.unified_diff.contains("outside user edit"));
            assert!(!input.diff.unified_diff.contains("inert typed proposal"));
            assert_eq!(input.checks.len(), 1);
            let passed = input.round == 2;
            assert_eq!(
                input.checks[0].status,
                if passed {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                }
            );
            let verdict = ReviewVerdict {
                approved: passed,
                summary: if passed {
                    "verified exact private diff".into()
                } else {
                    "fixture requires another repair".into()
                },
                findings: if passed {
                    Vec::new()
                } else {
                    vec![ReviewFinding {
                        id: "first-finding".into(),
                        severity: FindingSeverity::Blocking,
                        file: Some("a.txt".into()),
                        summary: "second repair markers are absent".into(),
                        suggestion: Some("finish both private markers".into()),
                    }]
                },
            };
            assert_eq!(call.round, input.round);
            assert_eq!(call.reviewer, "offline-fixture:fixture-reviewer");
            assert_eq!(call.evidence_sha256.len(), 64);
            if self.stale_review {
                call.nonce = Arc::new(());
            }
            Ok(IndependentReviewReply {
                call,
                output: ReviewOutput {
                    verdict,
                    usage: CallUsage {
                        input_tokens: 3,
                        output_tokens: 2,
                        cached_input_tokens: 0,
                        ..Default::default()
                    },
                },
            })
        })
    }
}
struct ReadFixtureCheck {
    calls: Arc<AtomicU32>,
    original: std::path::PathBuf,
}
impl ApprovedCheckRunner for ReadFixtureCheck {
    fn verify(
        &mut self,
        check: &PlannedCheck,
        input: &mut ProjectCheckInput<'_>,
        cancel: &ProjectCheckCancellation<'_>,
    ) -> Result<CheckRecord> {
        ensure!(
            !cancel.is_cancelled() && input.fixture_source_path() != self.original,
            "native fixture check is cancelled or on original"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        let text = input
            .read_selected("a.txt")?
            .context("missing fixture source")?;
        let context = input
            .read_selected("b.txt")?
            .context("missing fixture context")?;
        let passed = [
            "alpha round 1",
            "beta round 1",
            "alpha round 2",
            "beta round 2",
        ]
        .iter()
        .all(|marker| text.contains(marker))
            && context == "unchanged contextual record\n";
        Ok(CheckRecord {
            name: check.name.clone(),
            command: check.command.clone(),
            status: if passed {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            },
            exit_code: Some(if passed { 0 } else { 1 }),
            output: "synthetic typed immutable-source equality".into(),
            duration_ms: 0,
        })
    }
}

fn admitted_test_project() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Conversation,
    SwarmHostIntake,
    PrivateProjectWorktree,
) {
    let original = tempfile::tempdir().unwrap();
    let original_path = original.path().canonicalize().unwrap();
    std::fs::write(original_path.join("a.txt"), "starting working-copy bytes\n").unwrap();
    std::fs::write(original_path.join("b.txt"), "unchanged contextual record\n").unwrap();
    let conversation = session(&original_path);
    let mut host = SwarmHostIntake::default();
    let scope = ProjectSelection::new(vec!["a.txt".into(), "b.txt".into()]).unwrap();
    let offer = host.prepare_project_worktree(&conversation, scope).unwrap();
    let code = offer.code().to_owned();
    let tree = host
        .confirm_project_worktree(
            offer,
            &code,
            &conversation,
            Instant::now() + Duration::from_secs(15),
        )
        .unwrap();
    (original, original_path, conversation, host, tree)
}

async fn run_fixture(bad_plan: bool, stale_review: bool, abort_repair: Option<bool>) {
    let (_original, original_path, conversation, mut host, tree) = admitted_test_project();
    let held = abort_repair.map(|_| AcceptBarrier::new());
    let route = InertRoleRoute::new(bad_plan, stale_review, held.clone());
    let checked = Arc::new(AtomicU32::new(0));
    // Test-only issuance. No release function can mint this enrollment or
    // interpret an ordinary provider key as such a route.
    let enrolled = AuthorizedProjectRoute {
        owner: tree.fixture_gate(),
        roles: Arc::clone(&route) as Arc<dyn ProjectRoles>,
        checks: vec![declared_check()],
        verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
            calls: Arc::clone(&checked),
            original: original_path.clone(),
        })),
        assignments: assignments(),
        after_accept: None,
    };
    std::fs::write(original_path.join("a.txt"), "outside user edit\n").unwrap();
    let expected_run = tree.run_id().to_owned();
    let mut handle = host
        .start_authorized_project(
            &conversation,
            tree,
            enrolled,
            "synthetic bounded repairs".into(),
            SwarmRunOverrides {
                max_agents: Some(if abort_repair.is_some() { 1 } else { 2 }),
                max_rounds: Some(2),
                token_budget: Some(100),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(handle.run_id, expected_run);
    if let (Some(cancelled), Some(held)) = (abort_repair, held.as_ref()) {
        tokio::time::timeout(Duration::from_secs(5), held.entered.notified())
            .await
            .unwrap();
        let live = handle.snapshot();
        assert!(live.active);
        assert_eq!(live.round, 2);
        assert!(live.checks.is_empty());
        assert_eq!(live.last_reviewed_round, Some(1));
        assert_eq!(live.findings.len(), 1);
        if cancelled {
            handle.stop();
        }
        held.release.notify_one();
    }
    let events = drain_fixture(&mut handle).await;
    let snap = handle.snapshot();
    assert!(!snap.active);
    let count_patches=events.iter().filter(|e| matches!(e,SwarmEvent::BoardPosted {entry} if entry.kind == crate::swarm::BoardEntryKind::PatchApplied)).count();
    if bad_plan {
        assert!(matches!(snap.outcome, Some(SwarmOutcome::Blocked { .. })));
        assert_eq!(route.workers.load(Ordering::SeqCst), 0);
        assert_eq!(checked.load(Ordering::SeqCst), 0);
        assert_eq!(count_patches, 0);
        assert!(handle.take_verified_project().is_err());
    } else if stale_review {
        assert!(
            matches!(snap.outcome,Some(SwarmOutcome::Blocked{ref reason}) if reason.contains("fresh independent reviewer"))
        );
        assert_eq!(route.workers.load(Ordering::SeqCst), 2);
        assert_eq!(route.reviews.load(Ordering::SeqCst), 1);
        assert_eq!(
            snap.last_reviewed_round, None,
            "a rejected review ticket is not provenance"
        );
        assert_eq!(snap.report.as_ref().unwrap().last_reviewed_round, None);
        assert_eq!(checked.load(Ordering::SeqCst), 1);
        assert_eq!(count_patches, 2);
        assert!(handle.take_verified_project().is_err());
    } else if let Some(cancelled) = abort_repair {
        assert_aborted_round(&snap, &events, &route, &checked, count_patches, cancelled);
        assert!(handle.take_verified_project().is_err());
    } else {
        assert_eq!(snap.outcome, Some(SwarmOutcome::Verified));
        assert_eq!(route.workers.load(Ordering::SeqCst), 4);
        assert_eq!(route.reviews.load(Ordering::SeqCst), 2);
        assert_eq!(checked.load(Ordering::SeqCst), 2);
        assert_eq!(count_patches, 4);
        let report = snap.report.unwrap();
        assert_eq!(report.rounds_completed, 2);
        assert_eq!(report.last_reviewed_round, Some(2));
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].status, CheckStatus::Passed);
        assert!(report.unresolved_findings.is_empty());
        assert_eq!(report.usage.total_tokens, 29);
        assert_confirmed_export(&mut handle, &mut host, &conversation);
    }
    assert_eq!(
        std::fs::read_to_string(original_path.join("a.txt")).unwrap(),
        "outside user edit\n"
    );
}

fn assert_aborted_round(
    snap: &crate::swarm::SwarmSnapshot,
    events: &[SwarmEvent],
    route: &InertRoleRoute,
    checked: &AtomicU32,
    count_patches: usize,
    cancelled: bool,
) {
    let report = snap.report.as_ref().unwrap();
    if cancelled {
        assert_eq!(report.outcome, SwarmOutcome::Cancelled);
    } else {
        assert!(
            matches!(report.outcome, SwarmOutcome::Blocked { .. }),
            "{:?}",
            report.outcome
        );
    }
    assert_eq!(report.rounds_completed, 2);
    assert_eq!(report.last_reviewed_round, Some(1));
    assert_eq!(report.unresolved_findings.len(), 1);
    assert_eq!(report.unresolved_findings[0].id, "first-finding");
    assert_eq!(report.checks.len(), 1);
    assert_eq!(report.checks[0].status, CheckStatus::Skipped);
    assert!(report.checks[0].output.contains("not executed"));
    assert_eq!(snap.checks, report.checks);
    assert_eq!(snap.last_reviewed_round, Some(1));
    assert_eq!(snap.findings, report.unresolved_findings);
    assert_eq!(route.reviews.load(Ordering::SeqCst), 1);
    assert_eq!(checked.load(Ordering::SeqCst), 1);
    assert_eq!(count_patches, 2);
    assert!(events.iter().any(|e| matches!(e, SwarmEvent::CheckCompleted {round:1,check} if check.status == CheckStatus::Failed)));
    assert!(events.iter().any(|e| matches!(e, SwarmEvent::ReviewCompleted {round:1, verdict} if verdict.has_blocking_findings())));
    assert!(events.iter().all(|e| !matches!(
        e,
        SwarmEvent::CheckCompleted { round: 2, .. } | SwarmEvent::ReviewCompleted { round: 2, .. }
    )));
    assert!(report
        .board_entries
        .iter()
        .any(|e| e.round == 1 && e.kind == crate::swarm::BoardEntryKind::VerificationFailed));
    assert!(report
        .render_text()
        .contains("Round 2 review: no completed review recorded (last review: round 1)"));
    assert!(report
        .render_text()
        .contains("Round 2 verification checks (1):"));
}

async fn drain_fixture(handle: &mut crate::swarm::SwarmHandle) -> Vec<SwarmEvent> {
    drain_fixture_with_timeout(handle, Duration::from_secs(15)).await
}
async fn drain_fixture_with_timeout(
    handle: &mut crate::swarm::SwarmHandle,
    timeout: Duration,
) -> Vec<SwarmEvent> {
    tokio::time::timeout(timeout, async {
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let done = matches!(event, SwarmEvent::Finished { .. });
            events.push(event);
            if done {
                break;
            }
        }
        handle.reap().await.unwrap();
        events
    })
    .await
    .unwrap()
}

fn assert_confirmed_export(
    handle: &mut crate::swarm::SwarmHandle,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
) {
    let (tree, reviewed) = handle.take_verified_project().unwrap();
    assert!(handle.take_verified_project().is_err());
    assert_eq!(tree.revision(), 4);
    let approval = host
        .prepare_project_patch_export(conversation, &tree, &reviewed)
        .unwrap();
    let code = approval.code().to_owned();
    let patch = host
        .confirm_project_patch_export(
            conversation,
            &tree,
            approval,
            &code,
            Instant::now() + Duration::from_secs(15),
        )
        .unwrap();
    for marker in [
        "+alpha round 1",
        "+beta round 1",
        "+alpha round 2",
        "+beta round 2",
    ] {
        assert!(patch.text().contains(marker), "{marker}");
    }
    assert_eq!(
        std::fs::read(patch.destination()).unwrap(),
        patch.text().as_bytes()
    );
    patch.discard_fixture();
}

#[tokio::test]
async fn private_project_pipeline_runs_fresh_checks_reviews_and_bounded_overlapping_repairs() {
    run_fixture(false, false, None).await;
}

#[tokio::test]
async fn private_project_pipeline_blocks_unapproved_check_before_any_worker() {
    run_fixture(true, false, None).await;
}

#[tokio::test]
async fn aborted_private_repair_keeps_historical_review_and_skips_final_checks() {
    for cancelled in [false, true] {
        run_fixture(false, false, Some(cancelled)).await;
    }
}

#[tokio::test]
async fn private_project_pipeline_stop_orders_real_acceptance_without_exporting_a_cancelled_run() {
    for accepted in [false, true] {
        let original = tempfile::tempdir().unwrap();
        let path = original.path().canonicalize().unwrap();
        std::fs::write(path.join("a.txt"), "starting working-copy bytes\n").unwrap();
        std::fs::write(path.join("b.txt"), "unchanged contextual record\n").unwrap();
        let conversation = session(&path);
        let mut host = SwarmHostIntake::default();
        let scope = ProjectSelection::new(vec!["a.txt".into(), "b.txt".into()]).unwrap();
        let offer = host.prepare_project_worktree(&conversation, scope).unwrap();
        let code = offer.code().to_owned();
        let tree = host
            .confirm_project_worktree(
                offer,
                &code,
                &conversation,
                Instant::now() + Duration::from_secs(15),
            )
            .unwrap();
        let barrier = AcceptBarrier::new();
        let route = Arc::new(InertRoleRoute {
            bad_plan: false,
            stale_review: false,
            workers: AtomicU32::new(0),
            reviews: AtomicU32::new(0),
            hold_proposal: (!accepted).then(|| Arc::clone(&barrier)),
            hold_aborted_repair: None,
        });
        let checks = Arc::new(AtomicU32::new(0));
        let enrolled = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: Arc::clone(&route) as Arc<dyn ProjectRoles>,
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::clone(&checks),
                original: path.clone(),
            })),
            assignments: assignments(),
            after_accept: accepted.then(|| Arc::clone(&barrier)),
        };
        let mut handle = host
            .start_authorized_project(
                &conversation,
                tree,
                enrolled,
                "inert stop fixture".into(),
                SwarmRunOverrides {
                    max_agents: Some(1),
                    max_rounds: Some(1),
                    token_budget: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), barrier.entered.notified())
            .await
            .unwrap();
        handle.stop();
        barrier.release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), handle.reap())
            .await
            .unwrap()
            .unwrap();
        let snap = handle.snapshot();
        assert!(!snap.active);
        assert_eq!(snap.outcome, Some(SwarmOutcome::Cancelled));
        let events: Vec<_> = std::iter::from_fn(|| handle.events.try_recv().ok()).collect();
        let receipt_count=events.iter().filter(|e| matches!(e,SwarmEvent::BoardPosted {entry} if entry.kind==crate::swarm::BoardEntryKind::PatchApplied)).count();
        assert_eq!(receipt_count, usize::from(accepted));
        let completed = snap
            .tasks
            .iter()
            .filter(|task| task.status == crate::swarm::TaskStatus::Completed)
            .count();
        assert_eq!(completed, usize::from(accepted));
        assert_eq!(route.workers.load(Ordering::SeqCst), 1);
        assert_eq!(route.reviews.load(Ordering::SeqCst), 0);
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        assert!(handle.take_verified_project().is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("a.txt")).unwrap(),
            "starting working-copy bytes\n"
        );
    }
}

#[tokio::test]
async fn private_project_pipeline_does_not_accept_a_stale_independent_review_ticket() {
    run_fixture(false, true, None).await;
}

mod counted_worker {
    mod parallel_approval;
    mod publication_freeze;
    use super::*;
    use crate::client::{
        restricted_budget::{NativeRoleFixture, AUTHORITY, MODEL},
        HttpClient,
    };
    use crate::providers::Preset;
    use crate::swarm::MessageBoard;
    use serde_json::json;
    use wiremock::{
        matchers::{method, path},
        Mock, ResponseTemplate,
    };

    #[derive(Clone, Copy)]
    enum Case {
        Applied,
        DirectApplied,
        ForeignFile,
        OmittedText,
        StaleTask,
        UnobservableContext,
        ReassignedWorker,
        CancelledBeforeScheduler,
        QueuedBeforeEntry,
        StaleProject,
        StaleSession,
        LateBeforeSwap,
        OriginalCancellation,
        MissingUsage,
    }

    fn native_worker_input() -> WorkerInput {
        WorkerInput {
            round: 1,
            request: "synthetic minimal worker request".into(),
            task: PlannedTask {
                id: "task-a".into(),
                worker_name: "fixture-worker".into(),
                title: "fixture edit".into(),
                instructions: "replace one selected private text file".into(),
                context_files: vec!["b.txt".into()],
                owned_files: vec!["a.txt".into()],
            },
            scoped_files_context: "IGNORED_LEGACY_CONTEXT".into(),
            board_updates: vec![],
            repair_feedback: None,
            board: MessageBoard::new(),
        }
    }

    fn worker_project(original: &Path) -> (Conversation, SwarmHostIntake, PrivateProjectWorktree) {
        std::fs::write(original.join("a.txt"), "starting original\n").unwrap();
        std::fs::write(original.join("b.txt"), "context only\n").unwrap();
        std::fs::write(original.join("c.txt"), "NOT_APPROVED_FOR_WORKER\n").unwrap();
        let client = LlmClient::Http(
            HttpClient::new(AUTHORITY, "inert-fixture-key", "fixture-current-main")
                .with_provider(&Preset::OpenAi.provider()),
        )
        .with_retry();
        let conversation = Conversation::spawn_unchecked(
            AgentState::new(client, original)
                .with_policy(Policy::workspace_write([original.to_owned()]))
                .with_ui_kind(&UiKind::Cli)
                .with_middleware_activation_config(MiddlewareActivation {
                    enabled: false,
                    ..Default::default()
                })
                .with_session_store(Arc::new(SessionStore::in_memory())),
        );
        let mut host = SwarmHostIntake::default();
        let offer = host
            .prepare_project_worktree(
                &conversation,
                ProjectSelection::new(vec!["a.txt".into(), "b.txt".into(), "c.txt".into()])
                    .unwrap(),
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

    fn proposal(tree: &PrivateProjectWorktree, case: Case) -> String {
        let target = if matches!(case, Case::ForeignFile) {
            "b.txt"
        } else {
            "a.txt"
        };
        let observation = tree.observe(&[target.into()]).unwrap();
        let file = &observation.files()[0];
        let mut edit = json!({
            "name": file.name, "file_id": file.file_id,
            "version":file.version, "before_sha256":file.sha256,
            "text":"validated private proposal\n"
        });
        if matches!(case, Case::OmittedText) {
            edit.as_object_mut().unwrap().remove("text");
        }
        json!({"summary":"one typed proposal","handoff_note":null,"edits":[edit]}).to_string()
    }

    fn worker_settings(attempts: u32) -> NativeProjectWorkerSettings {
        NativeProjectWorkerSettings {
            provider_id: "openai".into(),
            model_slug: MODEL.into(),
            total_token_limit: 120,
            total_count_requests: attempts,
            total_generation_requests: attempts,
            output_token_limit: 48,
        }
    }

    async fn dispatch_fixture(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
        case: Case,
        original_cancel: &CancellationToken,
        settings: NativeProjectWorkerSettings,
    ) -> Result<NativeProjectWorkerContractor, StepError> {
        let offer = host
            .prepare_native_project_worker(conversation, tree, input, settings)
            .unwrap();
        let count_exact = offer.approval().count_json().as_bytes().to_vec();
        let generation_exact = offer.approval().generation_json().as_bytes().to_vec();
        let approved = offer.approval().generation_json();
        for excluded in [
            "IGNORED_LEGACY_CONTEXT",
            "NOT_APPROVED_FOR_WORKER",
            "inert-fixture-key",
        ] {
            assert!(!approved.contains(excluded));
        }
        assert!(approved.contains("starting original") && approved.contains("context only"));
        let code = offer.approval().code().to_owned();
        let consent = host
            .confirm_native_project_worker(conversation, tree, offer, &code, soon())
            .unwrap();
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "response.input_tokens", "input_tokens": 3
            })))
            .mount(&server)
            .await;
        let mut generation = json!({
            "object":"response","service_tier":"default","id":"fixture-response","model":MODEL,"status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":proposal(tree,case)}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
        });
        if matches!(case, Case::MissingUsage) {
            generation.as_object_mut().unwrap().remove("usage");
        }
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(generation))
            .mount(&server)
            .await;
        let worker = host
            .execute_native_project_worker_fixture(
                conversation,
                tree,
                consent,
                original_cancel,
                fixture,
            )
            .await;
        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body, count_exact);
        assert_eq!(seen[1].body, generation_exact);
        worker
    }

    async fn run_counted_worker(case: Case) {
        let original = tempfile::tempdir().unwrap();
        let original_path = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, mut tree) = worker_project(&original_path);
        let mut input = native_worker_input();
        // The actual outside worktree changes while the independent snapshot
        // is held. The native Worker may never overwrite these user bytes.
        std::fs::write(original_path.join("a.txt"), "outside user edit\n").unwrap();
        let original_cancel = CancellationToken::new();
        let worker = dispatch_fixture(
            &mut host,
            &conversation,
            &tree,
            &input,
            case,
            &original_cancel,
            worker_settings(2),
        )
        .await;
        if matches!(case, Case::MissingUsage) {
            assert!(worker.is_err(), "missing settlement admitted a worker");
            assert_eq!(tree.revision(), 0);
            conversation.shutdown().await;
            return;
        }
        let worker = worker.unwrap_or_else(|error| panic!("{:?}", error.kind));
        match case {
            Case::StaleTask => input.task.instructions = "changed instruction".into(),
            Case::UnobservableContext => input.task.context_files.push("unselected.txt".into()),
            Case::ReassignedWorker => input.task.worker_name = "replacement-worker".into(),
            Case::StaleProject => {
                let observed = tree.observe(&["b.txt".into()]).unwrap();
                let file = &observed.files()[0];
                let edit = ProjectEdit {
                    name: file.name.clone(),
                    file_id: file.file_id,
                    version: file.version,
                    before_sha256: file.sha256.clone(),
                    text: Some("changed private context\n".into()),
                    executable: None,
                };
                tree.accept_edits(observed, vec![edit], &CancellationToken::new())
                    .unwrap();
            }
            Case::StaleSession => {
                // Interrupt publishes an ordinary session operation, but
                // never initiates a model request.
                conversation.submitter().interrupt();
            }
            Case::LateBeforeSwap => {
                let submitter = conversation.submitter();
                tree.fixture_invalidate_before_native_install(move || {
                    submitter.interrupt();
                });
            }
            Case::OriginalCancellation => original_cancel.cancel(),
            Case::Applied
            | Case::DirectApplied
            | Case::ForeignFile
            | Case::OmittedText
            | Case::MissingUsage
            | Case::CancelledBeforeScheduler
            | Case::QueuedBeforeEntry => {}
        }
        if matches!(case, Case::DirectApplied) {
            verify_direct_proposal(worker, &mut tree, &input, &original_path).await;
            conversation.shutdown().await;
            return;
        }
        assert!(worker
            .plan(
                &input.request,
                &input.task.owned_files,
                &[declared_check()],
                &CancellationToken::new()
            )
            .await
            .is_err());
        verify_scheduler_proposal(worker, tree, input, &original_path, case).await;
        assert_eq!(
            std::fs::read_to_string(original_path.join("a.txt")).unwrap(),
            "outside user edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(original_path.join("b.txt")).unwrap(),
            "context only\n"
        );
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_worker_direct_wrong_identity_cannot_steal_settled_receipt() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, mut tree) = worker_project(&root);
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
        .unwrap_or_else(|error| panic!("{:?}", error.kind));
        let mut wrong_round = input.clone();
        wrong_round.round += 1;
        let mut wrong_task = input.clone();
        wrong_task.task.id = "another task".into();
        let mut wrong_worker = input.clone();
        wrong_worker.task.worker_name = "replacement-worker".into();
        for wrong in [wrong_round, wrong_task, wrong_worker] {
            let result = worker
                .accept_private_proposal(&mut tree, &wrong, &cancel)
                .await;
            assert_eq!(result.unwrap_err().usage, CallUsage::default());
            assert_eq!(tree.revision(), 0);
        }
        let foreign = tempfile::tempdir().unwrap();
        let foreign_root = foreign.path().canonicalize().unwrap();
        let (mut foreign_conversation, _foreign_host, mut foreign_tree) =
            worker_project(&foreign_root);
        assert_eq!(
            worker
                .accept_private_proposal(&mut foreign_tree, &input, &cancel)
                .await
                .unwrap_err()
                .usage,
            CallUsage::default()
        );
        assert_eq!(foreign_tree.revision(), 0);
        foreign_conversation.shutdown().await;
        let (receipt, output) = worker
            .accept_private_proposal(&mut tree, &input, &cancel)
            .await
            .unwrap();
        assert_eq!(receipt.changed_files, vec!["a.txt"]);
        assert_eq!(output.usage, exact_usage());
        assert_eq!(
            worker
                .accept_private_proposal(&mut tree, &input, &cancel)
                .await
                .unwrap_err()
                .usage,
            CallUsage::default()
        );
        assert_eq!(tree.revision(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    async fn verify_direct_proposal(
        worker: NativeProjectWorkerContractor,
        tree: &mut PrivateProjectWorktree,
        input: &WorkerInput,
        original_path: &Path,
    ) {
        let (receipt, output) = worker
            .accept_private_proposal(tree, input, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(receipt.changed_files, vec!["a.txt"]);
        assert_eq!(
            output.usage,
            CallUsage {
                input_tokens: 3,
                output_tokens: 2,
                cached_input_tokens: 0,
                ..Default::default()
            }
        );
        assert_eq!(
            tree.observe(&["a.txt".into()]).unwrap().files()[0]
                .text
                .as_deref(),
            Some("validated private proposal\n")
        );
        assert_eq!(
            std::fs::read_to_string(original_path.join("a.txt")).unwrap(),
            "outside user edit\n"
        );
    }

    async fn cancel_queued_round(
        execution: &Arc<ProjectExecution>,
        input: &WorkerInput,
        original_path: &Path,
    ) -> Result<WorkerOutput, StepError> {
        use crate::swarm::orchestrator::worker_round::WorkerRound;
        use crate::swarm::WriteCoordinator;
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let (starts, mut start_rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let round = WorkerRound {
            // This fixture is an initial cancelled same-account run, not a foreign repair.
            repair_recipients: None,
            semaphore: Arc::new(tokio::sync::Semaphore::new(0)),
            writes: WriteCoordinator::new(original_path.to_owned()),
            cancel,
            backend: Arc::clone(execution) as Arc<dyn SwarmBackend>,
            cwd: original_path.to_owned(),
            policy: Policy::workspace_write([original_path.to_owned()]),
            baseline: None,
            board: input.board.clone(),
            request: input.request.clone(),
            feedback: None,
            round: input.round,
            events,
            starts,
        };
        let ((_, task, result), held) = round.execute(0, input.task.clone()).await;
        assert!(held.is_none() && start_rx.try_recv().is_err());
        let rejected = result.unwrap_err();
        assert!(matches!(rejected.kind, BackendError::Cancelled));
        assert_eq!(rejected.usage, CallUsage::default());

        // An unrelated task/round must not consume this settled receipt.
        let mut unrelated = task.clone();
        unrelated.id = "another task".into();
        assert!(execution
            .reconcile_worker_usage(input.round, &unrelated)
            .is_none());
        assert!(execution
            .reconcile_worker_usage(input.round + 1, &task)
            .is_none());
        // The coordinator's exact fold reconciles only the original assignee.
        let settled = execution
            .reconcile_worker_usage(input.round, &task)
            .expect("matching settled receipt");
        assert_eq!(settled.worker_name, task.worker_name);
        assert!(execution
            .reconcile_worker_usage(input.round, &task)
            .is_none());
        Err(StepError::new(rejected.kind, settled.usage))
    }

    async fn verify_scheduler_proposal(
        worker: NativeProjectWorkerContractor,
        tree: PrivateProjectWorktree,
        input: WorkerInput,
        original_path: &Path,
        case: Case,
    ) {
        let unchanged_revision = tree.revision();
        let enrolled = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: Arc::new(worker),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: original_path.to_owned(),
            })),
            assignments: assignments(),
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, enrolled, 120).unwrap();
        let cancel = CancellationToken::new();
        if matches!(case, Case::CancelledBeforeScheduler) {
            cancel.cancel();
        }
        let result = if matches!(case, Case::QueuedBeforeEntry) {
            cancel_queued_round(&execution, &input, original_path).await
        } else {
            execution
                .run_worker(input.clone(), original_path, &cancel)
                .await
        };
        let expected_usage = CallUsage {
            input_tokens: 3,
            output_tokens: 2,
            cached_input_tokens: 0,
            ..Default::default()
        };
        {
            let state = execution.state().unwrap();
            let tree = state.tree().unwrap();
            if matches!(case, Case::Applied) {
                assert_eq!(result.unwrap().usage, expected_usage);
                let receipt = &state.receipts[&(1, input.task.id.clone())];
                assert_eq!(receipt.changed_files, vec!["a.txt"]);
                assert_eq!(tree.revision(), unchanged_revision + 1);
                assert_eq!(
                    tree.observe(&["a.txt".into()]).unwrap().files()[0]
                        .text
                        .as_deref(),
                    Some("validated private proposal\n")
                );
            } else {
                let rejected = result.unwrap_err();
                if matches!(case, Case::ReassignedWorker) {
                    assert_eq!(rejected.usage, CallUsage::default());
                    let settled = execution
                        .reconcile_worker_usage(input.round, &input.task)
                        .expect("coordinator retires original assignee receipt");
                    assert_eq!(settled.worker_name, "fixture-worker");
                    assert_eq!(settled.usage, expected_usage);
                    assert!(execution
                        .reconcile_worker_usage(input.round, &input.task)
                        .is_none());
                } else {
                    assert_eq!(rejected.usage, expected_usage);
                }
                assert!(state.receipts.is_empty());
                assert_eq!(tree.revision(), unchanged_revision);
                assert_eq!(
                    tree.observe(&["a.txt".into()]).unwrap().files()[0]
                        .text
                        .as_deref(),
                    Some("starting original\n")
                );
            }
            drop(state);
        }
        let mut repeated_input = input;
        if matches!(case, Case::ReassignedWorker) {
            repeated_input.task.worker_name = "fixture-worker".into();
        }
        let repeated = execution
            .run_worker(repeated_input, original_path, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(repeated.usage, CallUsage::default());
    }

    #[tokio::test]
    async fn native_counted_worker_dispatches_exact_pair_and_commits_only_private_version() {
        run_counted_worker(Case::Applied).await;
        run_counted_worker(Case::DirectApplied).await;
    }
    #[tokio::test]
    async fn native_counted_worker_rejects_unowned_and_malformed_proposals() {
        for case in [Case::ForeignFile, Case::OmittedText, Case::MissingUsage] {
            run_counted_worker(case).await;
        }
    }
    #[tokio::test]
    async fn native_counted_worker_refuses_stale_task_project_session_and_original_cancellation() {
        for case in [
            Case::StaleTask,
            Case::UnobservableContext,
            Case::ReassignedWorker,
            Case::CancelledBeforeScheduler,
            Case::QueuedBeforeEntry,
            Case::StaleProject,
            Case::StaleSession,
            Case::LateBeforeSwap,
            Case::OriginalCancellation,
        ] {
            run_counted_worker(case).await;
        }
    }

    struct ExactNativeCheck;

    impl ProjectLocalVerifier for ExactNativeCheck {
        fn verify(
            &mut self,
            input: &mut ProjectCheckInput<'_>,
            cancel: &ProjectCheckCancellation<'_>,
        ) -> Result<Vec<CheckRecord>> {
            ensure!(!cancel.is_cancelled(), "synthetic check cancelled");
            let passed = input.read_selected("a.txt")? == Some("validated private proposal\n");
            let declared = declared_check();
            Ok(vec![CheckRecord {
                name: declared.name,
                command: declared.command,
                status: if passed {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                },
                exit_code: Some(i32::from(!passed)),
                output: "actual typed synthetic marker observation, not OS proof".into(),
                duration_ms: 0,
            }])
        }
    }

    async fn dispatch_decision_fixture(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeProjectDecisionOffer,
        response_text: String,
    ) -> NativeProjectDecisionResult {
        let count_exact = offer.approval().count_json().as_bytes().to_vec();
        let generation_exact = offer.approval().generation_json().as_bytes().to_vec();
        let code = offer.approval().code().to_owned();
        let consent = host
            .confirm_native_project_decision(conversation, tree, offer, &code, soon())
            .unwrap();
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"response.input_tokens","input_tokens":3
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"response","service_tier":"default","id":"fixture-independent-decision","model":MODEL,"status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":response_text}]}],
                "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
            }))).mount(&server).await;
        let result = host
            .execute_native_project_decision_fixture(
                conversation,
                tree,
                consent,
                &CancellationToken::new(),
                fixture,
            )
            .await
            .unwrap_or_else(|error| panic!("{:?}", error.kind));
        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body, count_exact);
        assert_eq!(seen[1].body, generation_exact);
        result
    }

    fn plan_json(task: &PlannedTask) -> String {
        json!({"summary":"synthetic independent plan","tasks":[task],"checks":[declared_check()]})
            .to_string()
    }

    fn review_json() -> String {
        json!({"approved":true,"summary":"synthetic fresh review analysis","findings":[]})
            .to_string()
    }

    fn exact_usage() -> CallUsage {
        CallUsage {
            input_tokens: 3,
            output_tokens: 2,
            cached_input_tokens: 0,
            ..Default::default()
        }
    }

    async fn confirmed_coordinator_plan(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
        checks: &[PlannedCheck],
        cancel: &CancellationToken,
    ) -> PlannedTask {
        let offer = host
            .prepare_native_project_coordinator(
                conversation,
                tree,
                &input.request,
                checks,
                vec!["b.txt".into()],
                worker_settings(3),
            )
            .unwrap();
        assert_eq!(offer.approval().role(), SwarmRole::Coordinator);
        assert_eq!(offer.approval().run_balance().remaining_counts, 3);
        assert!(offer.approval().generation_json().contains("context only"));
        assert!(!offer
            .approval()
            .generation_json()
            .contains("starting original"));
        assert!(!offer
            .approval()
            .generation_json()
            .contains("NOT_APPROVED_FOR_WORKER"));
        let planned =
            dispatch_decision_fixture(host, conversation, tree, offer, plan_json(&input.task))
                .await
                .accept_plan(tree, cancel)
                .unwrap();
        assert_eq!(planned.usage, exact_usage());
        assert_eq!(tree.revision(), 0);
        planned.plan.tasks.into_iter().next().unwrap()
    }

    async fn confirmed_reviewer_analysis(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
        cancel: &CancellationToken,
    ) {
        let checked = tree.verify_current(&mut ExactNativeCheck, cancel).unwrap();
        assert_eq!(checked.checks()[0].status, CheckStatus::Passed);
        let correction = input
            .board
            .post_user_correction(1, None, "user direct correction".into());
        let offer = host
            .prepare_native_project_reviewer(
                conversation,
                tree,
                NativeReviewerRequest {
                    round: 1,
                    request: &input.request,
                    checked: &checked,
                    user_corrections: std::slice::from_ref(&correction),
                },
                worker_settings(3),
            )
            .unwrap();
        let role = offer.approval();
        assert_eq!(role.role(), SwarmRole::Reviewer);
        assert_eq!(role.run_balance().remaining_counts, 1);
        assert_eq!(role.run_balance().remaining_generations, 1);
        assert_eq!(role.run_balance().remaining_tokens, 110);
        assert!(role
            .generation_json()
            .contains("validated private proposal"));
        assert!(role
            .generation_json()
            .contains("actual typed synthetic marker observation"));
        assert!(role
            .generation_json()
            .contains("synthetic typed fixture only"));
        assert!(!role.generation_json().contains("one typed proposal"));
        assert!(role.generation_json().contains("user direct correction"));
        let review = dispatch_decision_fixture(host, conversation, tree, offer, review_json())
            .await
            .accept_review_analysis(tree, &checked, cancel)
            .unwrap();
        assert_eq!(review.usage, exact_usage());
        assert_eq!(review.revision, 1);
        assert_eq!(
            review.check_evidence,
            crate::swarm::ProjectCheckEvidence::SyntheticTypedFixture
        );
        assert!(review.all_checks_passed && review.verdict.approved);
        assert_eq!(review.evidence_sha256.len(), 64);
    }

    #[tokio::test]
    async fn native_counted_decisions_each_role_exact_consent_and_one_run_ledger() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, mut tree) = worker_project(&root);
        let cancel = CancellationToken::new();
        let mut input = native_worker_input();
        let checks = [declared_check()];

        let before = tree.verify_current(&mut ExactNativeCheck, &cancel).unwrap();
        assert_eq!(before.checks()[0].status, CheckStatus::Failed);
        input.task =
            confirmed_coordinator_plan(&mut host, &conversation, &tree, &input, &checks, &cancel)
                .await;

        // A fresh, distinct Worker approval uses the same fixed run limits.
        let worker = dispatch_fixture(
            &mut host,
            &conversation,
            &tree,
            &input,
            Case::Applied,
            &cancel,
            worker_settings(3),
        )
        .await
        .unwrap_or_else(|error| panic!("{:?}", error.kind));
        let (receipt, output) = worker
            .accept_private_proposal(&mut tree, &input, &cancel)
            .await
            .unwrap();
        assert_eq!(output.usage, exact_usage());
        assert_eq!(receipt.changed_files, vec!["a.txt"]);
        assert_eq!(tree.revision(), 1);

        let stale = host.prepare_native_project_reviewer(
            &conversation,
            &tree,
            NativeReviewerRequest {
                round: 1,
                request: &input.request,
                checked: &before,
                user_corrections: &[],
            },
            worker_settings(3),
        );
        assert!(
            stale.is_err(),
            "a stale failed check cannot be relabelled current"
        );
        confirmed_reviewer_analysis(&mut host, &conversation, &tree, &input, &cancel).await;
        let remaining = host
            .prepare_native_project_coordinator(
                &conversation,
                &tree,
                &input.request,
                &checks,
                vec![],
                worker_settings(3),
            )
            .unwrap()
            .approval()
            .run_balance();
        assert_eq!(remaining.remaining_counts, 0);
        assert_eq!(remaining.remaining_generations, 0);
        assert_eq!(remaining.remaining_tokens, 105);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    fn reject_untrusted_review_inputs(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
        evidence: &ProjectCheckReceipt,
    ) {
        let mut untrusted =
            input
                .board
                .post_user_correction(1, None, "worker's claimed prior conclusion".into());
        untrusted.kind = crate::swarm::BoardEntryKind::Handoff;
        untrusted.author = "fixture-worker".into();
        assert!(host
            .prepare_native_project_reviewer(
                conversation,
                tree,
                NativeReviewerRequest {
                    round: 1,
                    request: &input.request,
                    checked: evidence,
                    user_corrections: &[untrusted],
                },
                worker_settings(3)
            )
            .is_err());
        let raw = crate::swarm::ProviderRoleRequest {
            role: SwarmRole::Reviewer,
            provider_id: "openai".into(),
            model_slug: MODEL.into(),
            selected_files: vec!["a.txt".into()],
            task: "raw untyped request".into(),
            total_token_limit: 120,
            total_count_requests: 3,
            total_generation_requests: 3,
            output_token_limit: 48,
        };
        assert!(host.prepare_provider_role(conversation, tree, raw).is_err());
    }

    #[tokio::test]
    async fn native_counted_decisions_reject_wrong_role_scope_and_late_publication() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let cancel = CancellationToken::new();
        let input = native_worker_input();
        let checks = [declared_check()];
        let evidence = tree.verify_current(&mut ExactNativeCheck, &cancel).unwrap();
        reject_untrusted_review_inputs(&mut host, &conversation, &tree, &input, &evidence);
        let mut foreign = input.task.clone();
        foreign.owned_files = vec!["unselected.txt".into()];
        let offer = host
            .prepare_native_project_coordinator(
                &conversation,
                &tree,
                &input.request,
                &checks,
                vec![],
                worker_settings(3),
            )
            .unwrap();
        let result =
            dispatch_decision_fixture(&mut host, &conversation, &tree, offer, plan_json(&foreign))
                .await;
        assert_eq!(
            result.accept_plan(&tree, &cancel).unwrap_err().usage,
            exact_usage()
        );

        let offer = host
            .prepare_native_project_coordinator(
                &conversation,
                &tree,
                &input.request,
                &checks,
                vec![],
                worker_settings(3),
            )
            .unwrap();
        let result =
            dispatch_decision_fixture(&mut host, &conversation, &tree, offer, review_json()).await;
        let wrong = result.accept_review_analysis(&tree, &evidence, &cancel);
        assert_eq!(
            wrong
                .err()
                .expect("coordinator cannot become reviewer")
                .usage,
            exact_usage()
        );

        let offer = host
            .prepare_native_project_reviewer(
                &conversation,
                &tree,
                NativeReviewerRequest {
                    round: 1,
                    request: &input.request,
                    checked: &evidence,
                    user_corrections: &[],
                },
                worker_settings(3),
            )
            .unwrap();
        let result =
            dispatch_decision_fixture(&mut host, &conversation, &tree, offer, review_json()).await;
        conversation.submitter().interrupt();
        let stale = result.accept_review_analysis(&tree, &evidence, &cancel);
        assert_eq!(
            stale
                .err()
                .expect("ordinary submission invalidates independent analysis")
                .usage,
            exact_usage()
        );
        assert_eq!(tree.revision(), 0);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    fn scoped_proposal(tree: &PrivateProjectWorktree, name: &str) -> String {
        let observed = tree.observe(&[name.into()]).unwrap();
        let file = &observed.files()[0];
        json!({"summary":"typed broker proposal","handoff_note":null,"edits":[{
            "name":file.name,"file_id":file.file_id,"version":file.version,
            "before_sha256":file.sha256,"text":format!("new private {}\n",name)
        }]})
        .to_string()
    }

    async fn scoped_broker_fixture(text: &str) -> (NativeRoleFixture, Arc<wiremock::MockServer>) {
        scoped_broker_fixture_usage(text, 3, 2).await
    }

    async fn scoped_broker_fixture_usage(
        text: &str,
        input: u64,
        output: u64,
    ) -> (NativeRoleFixture, Arc<wiremock::MockServer>) {
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"response.input_tokens","input_tokens":input
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"response","service_tier":"default","id":"fixture-scoped-broker","model":MODEL,"status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":text}]}],
                "usage":{"input_tokens":input,"output_tokens":output,"total_tokens":input+output,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}
            })))
            .mount(&server)
            .await;
        (fixture, server)
    }

    struct BrokerApprovalEvidence {
        dispatch: NativeWorkerBrokerDispatch,
        count: Vec<u8>,
        generation: Vec<u8>,
    }

    fn confirm_broker_fixture(
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        request: NativeWorkerBrokerRequest,
    ) -> BrokerApprovalEvidence {
        let offer = request
            .prepare(host, conversation, worker_settings(2))
            .unwrap();
        let native = offer.approval().approval();
        assert!(native.file_dependencies_only());
        assert!(native
            .generation_json()
            .contains("only these selected file identities and versions"));
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        BrokerApprovalEvidence {
            dispatch,
            count,
            generation,
        }
    }

    async fn verify_scoped_http(
        server: &wiremock::MockServer,
        evidence_count: Vec<u8>,
        evidence_generation: Vec<u8>,
    ) {
        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body, evidence_count);
        assert_eq!(seen[1].body, evidence_generation);
    }

    async fn scoped_broker_actor(
        mut endpoint: NativeWorkerBrokerHost,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        first_text: &str,
        second_text: &str,
        barrier: Arc<AcceptBarrier>,
        conflict: bool,
    ) {
        let one = endpoint.next().await.unwrap();
        let two = endpoint.next().await.unwrap();
        let (first, second) = if one.task_id() == "task-a" {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(first.task_id(), "task-a");
        assert_eq!(second.task_id(), "task-c");
        let a = confirm_broker_fixture(host, conversation, first);
        let c = confirm_broker_fixture(host, conversation, second);
        let (mut fixture_a, server_a) = scoped_broker_fixture(first_text).await;
        let (fixture_c, server_c) = scoped_broker_fixture(second_text).await;
        // First generation genuinely settles before the second commits.
        // Hold the actual acceptance boundary, not a synthetic report.
        let pause = fixture_a.pause_before_result_acceptance();
        let first_work = a.dispatch.execute_fixture(conversation, fixture_a);
        tokio::pin!(first_work);
        tokio::select! {
            ()=pause.entered()=>{},
            ()=&mut first_work=>panic!("first native role did not reach its held result acceptance"),
        }
        c.dispatch.execute_fixture(conversation, fixture_c).await;
        // The independent second role can stage+commit while the first
        // network result remains held. No host state lock is held by it.
        barrier.entered.notified().await;
        barrier.release.notify_one();
        pause.release();
        first_work.await;
        if !conflict {
            barrier.entered.notified().await;
            barrier.release.notify_one();
        }
        verify_scoped_http(&server_a, a.count, a.generation).await;
        verify_scoped_http(&server_c, c.count, c.generation).await;
    }

    fn native_broker_assignments() -> ResolvedAssignments {
        let mut assignments = assignments();
        let worker = assignments.roles.get_mut(&SwarmRole::Worker).unwrap();
        worker.provider_id = "openai".into();
        worker.model_slug = MODEL.into();
        worker.reference = MODEL.into();
        assignments
    }

    async fn run_scoped_broker(conflict: bool) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let first_text = scoped_proposal(&tree, "a.txt");
        let second_text = scoped_proposal(&tree, "c.txt");
        let mut input_a = native_worker_input();
        if conflict {
            input_a.task.context_files = vec!["c.txt".into()];
        }
        let mut input_c = native_worker_input();
        input_c.task.id = "task-c".into();
        input_c.task.worker_name = "fixture-worker-c".into();
        input_c.task.owned_files = vec!["c.txt".into()];
        let (registration, endpoint) = native_worker_broker(2).unwrap();
        let barrier = AcceptBarrier::new();
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: root.clone(),
            })),
            assignments: native_broker_assignments(),
            after_accept: Some(Arc::clone(&barrier)),
        };
        let execution = ProjectExecution::new(tree, route, 120).unwrap();
        let cancel = CancellationToken::new();
        let both = async {
            tokio::join!(
                execution.run_worker(input_a.clone(), &root, &cancel),
                execution.run_worker(input_c.clone(), &root, &cancel),
            )
        };
        let actor = scoped_broker_actor(
            endpoint,
            &mut host,
            &conversation,
            &first_text,
            &second_text,
            barrier,
            conflict,
        );
        let ((a, c), ()) =
            tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(both, actor) })
                .await
                .unwrap();
        assert_eq!(c.unwrap().usage, exact_usage());
        if conflict {
            assert_eq!(a.unwrap_err().usage, exact_usage());
        } else {
            assert_eq!(a.unwrap().usage, exact_usage());
        }
        for input in [&input_a, &input_c] {
            let settled = execution
                .reconcile_worker_usage(input.round, &input.task)
                .unwrap();
            assert_eq!(settled.worker_name, input.task.worker_name);
            assert_eq!(settled.usage, exact_usage());
            assert!(execution
                .reconcile_worker_usage(input.round, &input.task)
                .is_none());
        }
        {
            let state = execution.state().unwrap();
            let tree = state.tree().unwrap();
            assert_eq!(tree.revision(), if conflict { 1 } else { 2 });
            let observed = tree.observe(&["a.txt".into(), "c.txt".into()]).unwrap();
            assert_eq!(
                observed.files()[0].text.as_deref(),
                Some(if conflict {
                    "starting original\n"
                } else {
                    "new private a.txt\n"
                })
            );
            assert_eq!(
                observed.files()[1].text.as_deref(),
                Some("new private c.txt\n")
            );
            assert_eq!(state.receipts.len(), if conflict { 1 } else { 2 });
            drop(state);
        }
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("c.txt")).unwrap(),
            "NOT_APPROVED_FOR_WORKER\n"
        );
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_scoped_broker_disjoint_workers_commit_while_other_result_in_flight() {
        run_scoped_broker(false).await;
    }

    #[tokio::test]
    async fn native_counted_scoped_broker_changed_read_dependency_rejects_settled_late_worker() {
        run_scoped_broker(true).await;
    }

    #[derive(Clone, Copy)]
    enum RefuseBroker {
        WrongAssignment,
        QueuedCancellation,
        CancelAfterOffer,
    }

    async fn rejected_broker_case(case: RefuseBroker) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let input = native_worker_input();
        let (registration, mut endpoint) = native_worker_broker(1).unwrap();
        let mut assignments = native_broker_assignments();
        if matches!(case, RefuseBroker::WrongAssignment) {
            assignments
                .roles
                .get_mut(&SwarmRole::Worker)
                .unwrap()
                .model_slug = "different-model".into();
        }
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: root.clone(),
            })),
            assignments,
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, route, 120).unwrap();
        let cancel = CancellationToken::new();
        let actor = async {
            let request = endpoint.next().await.unwrap();
            if matches!(case, RefuseBroker::QueuedCancellation) {
                cancel.cancel();
            }
            let offered = request.prepare(&mut host, &conversation, worker_settings(2));
            match case {
                RefuseBroker::WrongAssignment | RefuseBroker::QueuedCancellation => {
                    assert!(offered.is_err());
                }
                RefuseBroker::CancelAfterOffer => {
                    let offer = offered.unwrap();
                    let code = offer.approval().approval().code().to_owned();
                    cancel.cancel();
                    assert!(offer
                        .confirm(&mut host, &conversation, &code, soon())
                        .is_err());
                }
            }
        };
        let (result, ()) = tokio::join!(execution.run_worker(input.clone(), &root, &cancel), actor);
        assert_eq!(result.unwrap_err().usage, CallUsage::default());
        assert!(execution
            .reconcile_worker_usage(input.round, &input.task)
            .is_none());
        {
            let state = execution.state().unwrap();
            assert!(state.receipts.is_empty());
            assert_eq!(state.tree().unwrap().revision(), 0);
            drop(state);
        }
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_scoped_broker_refuses_wrong_assignment_and_cancelled_native_intake() {
        for case in [
            RefuseBroker::WrongAssignment,
            RefuseBroker::QueuedCancellation,
            RefuseBroker::CancelAfterOffer,
        ] {
            rejected_broker_case(case).await;
        }
    }

    #[derive(Clone, Copy)]
    enum ConfirmedRetirement {
        Cancel,
        Expire,
        ReceiverDropped,
        SessionSubmission,
        FirstPollHeld,
    }

    async fn retire_confirmed_broker_handle(case: ConfirmedRetirement) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let input = native_worker_input();
        let (registration, mut endpoint) = native_worker_broker(1).unwrap();
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: root.clone(),
            })),
            assignments: native_broker_assignments(),
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, route, 120).unwrap();
        let cancel = CancellationToken::new();
        let mut worker = Box::pin(execution.run_worker(input.clone(), &root, &cancel));
        let request = tokio::select! {
            request=endpoint.next()=>request.unwrap(),
            _=&mut worker=>panic!("worker completed before the native request"),
        };
        let offer = request
            .prepare(&mut host, &conversation, worker_settings(2))
            .unwrap();
        let code = offer.approval().approval().code().to_owned();
        let expires = if matches!(case, ConfirmedRetirement::Expire) {
            Instant::now() + Duration::from_millis(300)
        } else {
            soon()
        };
        // The confirmed handle is deliberately retained by the frontend;
        // neither execution nor handle drop is needed to retire the waiter.
        let dispatch = offer
            .confirm(&mut host, &conversation, &code, expires)
            .unwrap();
        let (fixture, server) = scoped_broker_fixture("inert late result").await;
        match case {
            ConfirmedRetirement::Cancel
            | ConfirmedRetirement::Expire
            | ConfirmedRetirement::SessionSubmission => {
                if matches!(case, ConfirmedRetirement::Cancel) {
                    cancel.cancel();
                } else if matches!(case, ConfirmedRetirement::SessionSubmission) {
                    conversation.submitter().interrupt();
                }
                let result = tokio::time::timeout(Duration::from_secs(2), &mut worker)
                    .await
                    .unwrap();
                assert_eq!(result.unwrap_err().usage, CallUsage::default());
            }
            ConfirmedRetirement::FirstPollHeld => {
                use std::future::Future;
                let mut held = Box::pin(dispatch.execute_fixture(&conversation, fixture));
                std::future::poll_fn(|cx| {
                    assert!(held.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                cancel.cancel();
                let result = tokio::time::timeout(Duration::from_secs(2), &mut worker)
                    .await
                    .unwrap();
                assert_eq!(result.unwrap_err().usage, CallUsage::default());
                assert!(server.received_requests().await.unwrap().is_empty());
                drop(held);
                drop(worker);
                assert_eq!(execution.state().unwrap().tree().unwrap().revision(), 0);
                conversation.shutdown().await;
                return;
            }
            ConfirmedRetirement::ReceiverDropped => {}
        }
        drop(worker);
        if matches!(case, ConfirmedRetirement::ReceiverDropped) {
            assert!(
                !cancel.is_cancelled(),
                "drop must revoke only the retired invocation"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        // Even an erroneous frontend attempt after retirement sends nothing.
        dispatch.execute_fixture(&conversation, fixture).await;
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(execution
            .reconcile_worker_usage(input.round, &input.task)
            .is_none());
        {
            let state = execution.state().unwrap();
            assert_eq!(state.tree().unwrap().revision(), 0);
            assert!(state.receipts.is_empty());
            drop(state);
        }
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_scoped_broker_retires_held_confirmed_handle_without_disclosure() {
        for case in [
            ConfirmedRetirement::Cancel,
            ConfirmedRetirement::Expire,
            ConfirmedRetirement::ReceiverDropped,
            ConfirmedRetirement::SessionSubmission,
            ConfirmedRetirement::FirstPollHeld,
        ] {
            retire_confirmed_broker_handle(case).await;
        }
    }

    #[tokio::test]
    async fn native_counted_broker_enforces_lower_scheduler_ceiling_before_second_call() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let response = scoped_proposal(&tree, "a.txt");
        let first = native_worker_input();
        let mut second = first.clone();
        second.task.id = "second".into();
        second.round = 2;
        let (registration, mut endpoint) = native_worker_broker(1).unwrap();
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: root.clone(),
            })),
            assignments: native_broker_assignments(),
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, route, 52).unwrap();
        let cancel = CancellationToken::new();
        let mut first_work = Box::pin(execution.run_worker(first.clone(), &root, &cancel));
        let request = tokio::select! {
            pending=endpoint.next()=>pending.unwrap(),
            _=&mut first_work=>panic!("role completed before approval"),
        };
        let approved = request
            .prepare(&mut host, &conversation, worker_settings(2))
            .unwrap();
        let native = approved.approval().approval();
        assert_eq!(native.token_budget(), 52);
        let code = native.code().to_owned();
        let dispatch = approved
            .confirm(&mut host, &conversation, &code, soon())
            .unwrap();
        let (fixture, server) = scoped_broker_fixture(&response).await;
        dispatch.execute_fixture(&conversation, fixture).await;
        assert_eq!(first_work.await.unwrap().usage, exact_usage());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        let mut work = Box::pin(execution.run_worker(second, &root, &cancel));
        let request = tokio::select! {
            pending=endpoint.next()=>pending.unwrap(),
            _=&mut work=>panic!("role completed before budget refusal"),
        };
        assert!(request
            .prepare(&mut host, &conversation, worker_settings(2))
            .is_err());
        assert_eq!(work.await.unwrap_err().usage, CallUsage::default());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        assert_eq!(execution.state().unwrap().tree().unwrap().revision(), 1);
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_broker_unexpected_host_task_panic_keeps_actual_settlement() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let response = scoped_proposal(&tree, "a.txt");
        let input = native_worker_input();
        let (registration, mut endpoint) = native_worker_broker(1).unwrap();
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
                calls: Arc::new(AtomicU32::new(0)),
                original: root.clone(),
            })),
            assignments: native_broker_assignments(),
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, route, 120).unwrap();
        let cancel = CancellationToken::new();
        let mut work = Box::pin(execution.run_worker(input.clone(), &root, &cancel));
        let request = tokio::select! {
            pending=endpoint.next()=>pending.unwrap(),
            _=&mut work=>panic!("worker ended before approval"),
        };
        let approved = confirm_broker_fixture(&mut host, &conversation, request);
        let (mut fixture, server) = scoped_broker_fixture(&response).await;
        let pause = fixture.pause_before_result_acceptance();
        let listener = approved.dispatch.start_fixture(fixture);
        tokio::time::timeout(Duration::from_secs(2), pause.entered())
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        drop(listener); // no caller abort authority and accounting remains host-owned
        pause.panic_on_release();
        let error = tokio::time::timeout(Duration::from_secs(2), work)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.usage, exact_usage());
        assert_eq!(error.unconfirmed_charge(), None);
        let settled = execution
            .reconcile_worker_usage(input.round, &input.task)
            .unwrap();
        assert_eq!(settled.usage, exact_usage());
        assert!(execution
            .reconcile_worker_usage(input.round, &input.task)
            .is_none());
        assert_eq!(execution.state().unwrap().tree().unwrap().revision(), 0);
        conversation.shutdown().await;
    }

    struct BrokerFixtureChecker {
        calls: Arc<AtomicU32>,
        state_probe: Option<Arc<Mutex<ExecutionState>>>,
        expected_output: Option<std::path::PathBuf>,
    }

    impl ApprovedCheckRunner for BrokerFixtureChecker {
        fn verify(
            &mut self,
            check: &PlannedCheck,
            input: &mut ProjectCheckInput<'_>,
            cancel: &ProjectCheckCancellation<'_>,
        ) -> Result<CheckRecord> {
            ensure!(
                !cancel.is_cancelled(),
                "synthetic current revision check cancelled"
            );
            if let Some(state) = &self.state_probe {
                assert!(
                    state.try_lock().is_ok(),
                    "checker execution held the project state mutex"
                );
            }
            if let Some(output) = &self.expected_output {
                assert_eq!(input.fixture_output_path(), output);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            input.write_output("fixture-report.txt", "synthetic check output only")?;
            let passed = input.read_selected("a.txt")? == Some("validated private proposal\n")
                && input.read_selected("b.txt")? == Some("context only\n");
            Ok(CheckRecord {
                name: check.name.clone(),
                command: check.command.clone(),
                status: if passed {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                },
                exit_code: Some(i32::from(!passed)),
                duration_ms: 0,
                output: if passed {
                    "actual synthetic private marker observation passed"
                } else {
                    "actual synthetic private marker observation failed"
                }
                .into(),
            })
        }
    }

    fn approved_payload(offer: &crate::swarm::ProviderRoleOffer) -> serde_json::Value {
        let generation: serde_json::Value = serde_json::from_str(offer.generation_json()).unwrap();
        serde_json::from_str(generation["input"][1]["content"].as_str().unwrap()).unwrap()
    }

    async fn full_broker_decision_call(
        pending: NativeDecisionBrokerRequest,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        index: usize,
    ) {
        let expected_role = if index == 0 {
            SwarmRole::Coordinator
        } else {
            SwarmRole::Reviewer
        };
        assert_eq!(pending.role(), expected_role);
        let offer = pending
            .prepare(host, conversation, vec![], worker_settings(5))
            .unwrap();
        let native = offer.approval().approval();
        assert_eq!(native.role(), expected_role);
        assert_eq!(native.token_budget(), 100);
        assert!(!native.file_dependencies_only());
        let payload = approved_payload(native);
        let task: serde_json::Value =
            serde_json::from_str(payload["task"].as_str().unwrap()).unwrap();
        let decision = &task["decision"];
        let response = if index == 0 {
            assert_eq!(decision["kind"], "private-project-coordinator-v1");
            plan_json(&native_worker_input().task)
        } else {
            assert_eq!(decision["kind"], "private-project-reviewer-v1");
            assert_eq!(decision["round"], if index == 2 { 1 } else { 2 });
            assert_eq!(
                decision["check_records"][0]["status"],
                if index == 2 { "failed" } else { "passed" }
            );
            assert!(decision["exact_diff"]
                .as_str()
                .unwrap()
                .contains(if index == 2 {
                    "first bad private"
                } else {
                    "validated private proposal"
                }));
            assert!(decision["check_evidence"]
                .as_str()
                .unwrap()
                .contains("synthetic typed fixture"));
            if index == 2 {
                json!({"approved":false,"summary":"fresh independent review requests repair","findings":[{
                    "id":"fix-current-marker","severity":"blocking","file":"a.txt",
                    "summary":"marker is wrong","suggestion":"replace with the required private marker"
                }]}).to_string()
            } else {
                review_json()
            }
        };
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        let (fixture, server) = scoped_broker_fixture(&response).await;
        dispatch.execute_fixture(conversation, fixture).await;
        verify_scoped_http(&server, count, generation).await;
    }

    async fn full_broker_worker_call(
        pending: NativeWorkerBrokerRequest,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        index: usize,
    ) {
        let offer = pending
            .prepare(host, conversation, worker_settings(5))
            .unwrap();
        let native = offer.approval().approval();
        assert_eq!(native.role(), SwarmRole::Worker);
        assert_eq!(native.token_budget(), 100);
        assert!(native.file_dependencies_only());
        let payload = approved_payload(native);
        let task: serde_json::Value =
            serde_json::from_str(payload["task"].as_str().unwrap()).unwrap();
        assert_eq!(task["round"], if index == 1 { 1 } else { 2 });
        if index == 3 {
            assert!(!task["repair_feedback"].is_null());
        }
        let file = payload["selected_private_files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == "a.txt")
            .unwrap();
        let text = if index == 1 {
            "first bad private\n"
        } else {
            "validated private proposal\n"
        };
        let response = json!({"summary":"typed Worker proposal","handoff_note":null,"edits":[{
            "name":"a.txt","file_id":file["file_id"],"version":file["version"],
            "before_sha256":file["sha256"],"text":text
        }]})
        .to_string();
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        let (fixture, server) = scoped_broker_fixture(&response).await;
        dispatch.execute_fixture(conversation, fixture).await;
        verify_scoped_http(&server, count, generation).await;
    }

    fn discard_known_checker_fixture_output(output: &Path) {
        let report = output.join("fixture-report.txt");
        assert_eq!(
            std::fs::read_to_string(&report).unwrap(),
            "synthetic check output only"
        );
        assert_eq!(std::fs::read_dir(output).unwrap().count(), 1);
        // The test knows this exact inert record. No recursive removal or
        // ordinary user directory access occurs.
        std::fs::remove_file(report).unwrap();
        std::fs::remove_dir(output).unwrap();
    }

    fn inert_checker_executable(support: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = support.canonicalize().unwrap().join("fixture-check");
        std::fs::write(&path, "inert check identity, never executed").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn advance_check_revision(execution: &ProjectExecution, cancel: &CancellationToken) {
        let mut state = execution.state().unwrap();
        let tree = state.tree_mut().unwrap();
        let observation = tree.observe(&["a.txt".into()]).unwrap();
        let file = &observation.files()[0];
        let edit = ProjectEdit {
            name: file.name.clone(),
            file_id: file.file_id,
            version: file.version,
            before_sha256: file.sha256.clone(),
            text: Some("new private revision while old check was pending\n".into()),
            executable: None,
        };
        tree.accept_edits(observation, vec![edit], cancel).unwrap();
        drop(state);
    }

    #[derive(Clone, Copy)]
    enum CheckerRetirement {
        StaleOffer,
        NoReleaseExecutor,
        OccupiedOutput,
        ConfirmedCancel,
        ConfirmedStale,
        LateResult,
    }

    struct HeldCheckFixture {
        entered: Arc<tokio::sync::Notify>,
        release: std::sync::mpsc::Receiver<()>,
        runner: BrokerFixtureChecker,
    }
    impl ApprovedCheckRunner for HeldCheckFixture {
        fn verify(
            &mut self,
            check: &PlannedCheck,
            input: &mut ProjectCheckInput<'_>,
            cancel: &ProjectCheckCancellation<'_>,
        ) -> Result<CheckRecord> {
            let record = self.runner.verify(check, input, cancel)?;
            self.entered.notify_one();
            self.release
                .recv_timeout(Duration::from_secs(3))
                .context("fixture checker was not released")?;
            // The owned job still has its exact old snapshot, not a view of the new private revision.
            assert_eq!(input.read_selected("a.txt")?, Some("starting original\n"));
            Ok(record)
        }
    }

    async fn occupied_checker_fixture(
        dispatch: super::native_checker_broker::NativeFixtureCheckDispatch,
        runner: BrokerFixtureChecker,
        output: &Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        // Deliberately create exactly this absent test sibling; never follow
        // or mkdir -p other path components.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(output)
            .unwrap();
        let sentinel = output.join("fixture-sentinel");
        std::fs::write(&sentinel, "unrelated occupant").unwrap();
        dispatch
            .start_fixture(Box::new(runner))
            .wait()
            .await
            .unwrap();
        sentinel
    }
    async fn late_checker_fixture(
        dispatch: super::native_checker_broker::NativeFixtureCheckDispatch,
        runner: BrokerFixtureChecker,
        execution: &ProjectExecution,
        cancel: &CancellationToken,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, receive) = std::sync::mpsc::channel();
        let listener = dispatch.start_fixture(Box::new(HeldCheckFixture {
            entered: Arc::clone(&entered),
            release: receive,
            runner,
        }));
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        advance_check_revision(execution, cancel);
        release.send(()).unwrap();
        listener.wait().await.unwrap();
    }

    fn register_fixture_check(
        pending: NativeCheckerBrokerRequest,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        recipe: crate::swarm::NativeCheckRecipe,
    ) -> NativeCheckerBrokerOffer {
        let registration = pending
            .prepare_registration(host, conversation, recipe)
            .unwrap();
        let code = registration.code().to_owned();
        let registration = pending
            .confirm_registration(host, conversation, registration, &code)
            .unwrap();
        pending.prepare(host, conversation, registration).unwrap()
    }

    fn checker_fixture_execution(
        tree: PrivateProjectWorktree,
    ) -> (Arc<ProjectExecution>, NativeCheckerBrokerHost) {
        let (registration, endpoint) = native_checker_broker(1).unwrap();
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: InertRoleRoute::new(false, false, None),
            checks: vec![declared_check()],
            verifier: registration.fixture_route(),
            assignments: assignments(),
            after_accept: None,
        };
        let execution = ProjectExecution::new(tree, route, 120).unwrap();
        (execution, endpoint)
    }

    fn assert_checker_retired(
        case: CheckerRetirement,
        calls: &AtomicU32,
        output: &Path,
        execution: &ProjectExecution,
        root: &Path,
    ) {
        assert_eq!(
            calls.load(Ordering::SeqCst),
            u32::from(matches!(case, CheckerRetirement::LateResult))
        );
        if matches!(case, CheckerRetirement::LateResult) {
            discard_known_checker_fixture_output(output);
        }
        assert!(!output.exists());
        assert!(execution.state().unwrap().checked.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
    }

    async fn retire_checker_case(case: CheckerRetirement) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let support = tempfile::tempdir().unwrap();
        let executable = inert_checker_executable(support.path());
        let (mut conversation, mut host, tree) = worker_project(&root);
        let (execution, mut endpoint) = checker_fixture_execution(tree);
        let cancel = CancellationToken::new();
        let check = declared_check();
        let mut work = Box::pin(execution.verify_check(&check, &root, &cancel));
        let pending = tokio::select! {
            request=endpoint.next()=>request.unwrap(),
            _=&mut work=>panic!("check ended before host approval"),
        };
        let recipe = crate::swarm::NativeCheckRecipe::fixture(
            pending.name().into(),
            executable,
            vec!["inert-fixture".into()],
        );
        if matches!(case, CheckerRetirement::StaleOffer) {
            advance_check_revision(&execution, &cancel);
            assert!(pending
                .prepare_registration(&mut host, &conversation, recipe)
                .is_err());
            pending.reject();
            assert!(work.await.is_err());
            assert!(execution.state().unwrap().checked.is_empty());
            conversation.shutdown().await;
            return;
        }
        let offer = register_fixture_check(pending, &mut host, &conversation, recipe);
        let output = offer.approval().output_directory().to_owned();
        let code = offer.approval().code().to_owned();
        if matches!(case, CheckerRetirement::NoReleaseExecutor) {
            assert!(offer.confirm(&mut host, &conversation, &code).is_err());
            assert!(work.await.is_err());
            assert!(!output.exists());
            assert!(execution.state().unwrap().checked.is_empty());
            conversation.shutdown().await;
            return;
        }
        let dispatch = offer
            .confirm_fixture(&mut host, &conversation, &code)
            .unwrap();
        let calls = Arc::new(AtomicU32::new(0));
        let runner = BrokerFixtureChecker {
            calls: Arc::clone(&calls),
            state_probe: Some(Arc::clone(&execution.state)),
            expected_output: Some(output.clone()),
        };
        match case {
            CheckerRetirement::ConfirmedCancel => {
                cancel.cancel();
                assert!(tokio::time::timeout(Duration::from_secs(2), &mut work)
                    .await
                    .unwrap()
                    .is_err());
                dispatch
                    .start_fixture(Box::new(runner))
                    .wait()
                    .await
                    .unwrap();
            }
            CheckerRetirement::ConfirmedStale => {
                advance_check_revision(&execution, &cancel);
                dispatch
                    .start_fixture(Box::new(runner))
                    .wait()
                    .await
                    .unwrap();
                assert!(work.await.is_err());
            }
            CheckerRetirement::OccupiedOutput => {
                let sentinel = occupied_checker_fixture(dispatch, runner, &output).await;
                assert!(work.await.is_err());
                assert_eq!(
                    std::fs::read_to_string(&sentinel).unwrap(),
                    "unrelated occupant"
                );
                std::fs::remove_file(sentinel).unwrap();
                std::fs::remove_dir(&output).unwrap();
            }
            CheckerRetirement::LateResult => {
                late_checker_fixture(dispatch, runner, &execution, &cancel).await;
                assert!(work.await.is_err());
            }
            CheckerRetirement::StaleOffer | CheckerRetirement::NoReleaseExecutor => unreachable!(),
        }
        assert_checker_retired(case, &calls, &output, &execution, &root);
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn checker_broker_rejects_stale_unavailable_occupied_cancelled_and_late_evidence() {
        for case in [
            CheckerRetirement::StaleOffer,
            CheckerRetirement::NoReleaseExecutor,
            CheckerRetirement::OccupiedOutput,
            CheckerRetirement::ConfirmedCancel,
            CheckerRetirement::ConfirmedStale,
            CheckerRetirement::LateResult,
        ] {
            retire_checker_case(case).await;
        }
    }

    #[derive(Clone, Copy)]
    enum CheckerDeadlineCase {
        BeforeStart,
        AfterStart,
        QueuedCancel,
        QueuedExpiry,
    }

    async fn checker_deadline_case(case: CheckerDeadlineCase) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let support = tempfile::tempdir().unwrap();
        let executable = inert_checker_executable(support.path());
        let (mut conversation, mut host, tree) = worker_project(&root);
        let (execution, mut endpoint) = checker_fixture_execution(tree);
        let cancel = CancellationToken::new();
        let check = declared_check();
        let mut work = Box::pin(execution.verify_check(&check, &root, &cancel));
        let request = tokio::select! {
            pending=endpoint.next()=>pending.unwrap(),
            _=&mut work=>panic!("checker ended before native approval"),
        };
        let recipe = crate::swarm::NativeCheckRecipe::fixture(
            request.name().into(),
            executable,
            vec!["inert-fixture".into()],
        );
        let offer = register_fixture_check(request, &mut host, &conversation, recipe);
        let code = offer.approval().code().to_owned();
        let output = offer.approval().output_directory().to_owned();
        let mut dispatch = offer
            .confirm_fixture(&mut host, &conversation, &code)
            .unwrap();
        let clock = dispatch.controlled_deadline();
        let calls = Arc::new(AtomicU32::new(0));
        let runner = BrokerFixtureChecker {
            calls: Arc::clone(&calls),
            state_probe: Some(Arc::clone(&execution.state)),
            expected_output: Some(output.clone()),
        };
        match case {
            CheckerDeadlineCase::BeforeStart => {
                let pause = dispatch.pause_before_fixture_execution();
                let listener = dispatch.start_fixture(Box::new(runner));
                // The actual host dispatch has been logically admitted, but
                // no typed check is allowed to start after its exact deadline.
                tokio::time::timeout(Duration::from_secs(2), pause.entered())
                    .await
                    .unwrap();
                clock.expire();
                pause.release();
                listener.wait().await.unwrap();
            }
            CheckerDeadlineCase::AfterStart => {
                let entered = Arc::new(tokio::sync::Notify::new());
                let (release, receive) = std::sync::mpsc::channel();
                let listener = dispatch.start_fixture(Box::new(HeldCheckFixture {
                    entered: Arc::clone(&entered),
                    release: receive,
                    runner,
                }));
                tokio::time::timeout(Duration::from_secs(2), entered.notified())
                    .await
                    .unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                clock.expire();
                release.send(()).unwrap();
                listener.wait().await.unwrap();
            }
            CheckerDeadlineCase::QueuedCancel | CheckerDeadlineCase::QueuedExpiry => {
                let listener = dispatch.start_fixture(Box::new(runner));
                // The scheduler future remains intentionally unpolled while
                // the independently driven checker queues its actual result.
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !listener.fixture_reply_ready() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                if matches!(case, CheckerDeadlineCase::QueuedCancel) {
                    listener.cancel();
                } else {
                    clock.expire();
                }
                listener.wait().await.unwrap();
            }
        }
        assert!(tokio::time::timeout(Duration::from_secs(2), work)
            .await
            .unwrap()
            .is_err());
        assert!(execution.state().unwrap().checked.is_empty());
        if matches!(case, CheckerDeadlineCase::BeforeStart) {
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(!output.exists());
        } else {
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            discard_known_checker_fixture_output(&output);
        }
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn checker_deadline_and_scoped_cancel_reject_start_and_queued_completion() {
        for case in [
            CheckerDeadlineCase::BeforeStart,
            CheckerDeadlineCase::AfterStart,
            CheckerDeadlineCase::QueuedCancel,
            CheckerDeadlineCase::QueuedExpiry,
        ] {
            checker_deadline_case(case).await;
        }
    }

    #[tokio::test]
    async fn checker_panic_after_inert_output_retains_artifacts_and_rejects_receipt() {
        struct PanicAfterOutput;
        impl ApprovedCheckRunner for PanicAfterOutput {
            fn verify(
                &mut self,
                _: &PlannedCheck,
                input: &mut ProjectCheckInput<'_>,
                _: &ProjectCheckCancellation<'_>,
            ) -> Result<CheckRecord> {
                input.write_output("fixture-report.txt", "ordinary inert output")?;
                panic!("inert panic details should not reach role")
            }
        }
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let support = tempfile::tempdir().unwrap();
        let executable = inert_checker_executable(support.path());
        let (mut conversation, mut host, tree) = worker_project(&root);
        let (execution, mut endpoint) = checker_fixture_execution(tree);
        let cancel = CancellationToken::new();
        let check = declared_check();
        let mut work = Box::pin(execution.verify_check(&check, &root, &cancel));
        let request = tokio::select! {
            pending=endpoint.next()=>pending.unwrap(),
            _=&mut work=>panic!("checker ended before native approval"),
        };
        let recipe = crate::swarm::NativeCheckRecipe::fixture(
            request.name().into(),
            executable,
            vec!["inert-fixture".into()],
        );
        let offer = register_fixture_check(request, &mut host, &conversation, recipe);
        let code = offer.approval().code().to_owned();
        let output = offer.approval().output_directory().to_owned();
        let dispatch = offer
            .confirm_fixture(&mut host, &conversation, &code)
            .unwrap();
        dispatch
            .start_fixture(Box::new(PanicAfterOutput))
            .wait()
            .await
            .unwrap();
        let error = work.await.unwrap_err();
        let reason = error.kind.to_string();
        assert!(reason.contains("synthetic checker panicked"), "{reason}");
        assert!(
            reason.contains("source: retained") && reason.contains("output: retained"),
            "{reason}"
        );
        assert!(
            !reason.contains("inert panic details") && !reason.contains(output.to_str().unwrap())
        );
        assert!(execution.state().unwrap().checked.is_empty());
        assert_eq!(
            std::fs::read_to_string(output.join("fixture-report.txt")).unwrap(),
            "ordinary inert output"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    #[test]
    fn checker_error_retains_bounded_root_cause_and_not_path() {
        let mut error = anyhow::anyhow!("fixture assertion rejected /inert/local/file");
        for _ in 0..5 {
            error = error.context("outer checker context");
        }
        let reason = checker_state_error(error).kind.to_string();
        assert!(
            reason.contains("fixture assertion rejected") && !reason.contains("/inert/local/file")
        );
    }

    struct FullCheckerActor {
        endpoint: NativeCheckerBrokerHost,
        executable: std::path::PathBuf,
        calls: Arc<AtomicU32>,
        state: Arc<Mutex<ExecutionState>>,
    }
    impl FullCheckerActor {
        async fn next_check(
            &mut self,
            host: &mut SwarmHostIntake,
            conversation: &Conversation,
            revision: u64,
        ) {
            let request = self.endpoint.next().await.unwrap();
            assert_eq!(request.revision(), revision);
            assert_eq!(request.name(), declared_check().name);
            assert_eq!(request.declared_command(), declared_check().command);
            assert_eq!(
                request.selected_files().collect::<Vec<_>>(),
                vec!["a.txt", "b.txt", "c.txt"]
            );
            assert!(!request.tree_sha256().is_empty());
            assert!(
                self.state.try_lock().is_ok(),
                "approval wait held project lock"
            );
            let recipe = crate::swarm::NativeCheckRecipe::fixture(
                request.name().into(),
                self.executable.clone(),
                vec!["inert-fixture".into()],
            );
            let registration = request
                .prepare_registration(host, conversation, recipe)
                .unwrap();
            let code = registration.code().to_owned();
            let approved = request
                .confirm_registration(host, conversation, registration, &code)
                .unwrap();
            let offer = request.prepare(host, conversation, approved).unwrap();
            assert_eq!(offer.approval().revision(), revision);
            assert!(!offer.approval().network_allowed());
            assert!(offer.approval().max_output_bytes() > 0);
            let output = offer.approval().output_directory().to_owned();
            let code = offer.approval().code().to_owned();
            let dispatch = offer.confirm_fixture(host, conversation, &code).unwrap();
            dispatch
                .start_fixture(Box::new(BrokerFixtureChecker {
                    calls: Arc::clone(&self.calls),
                    state_probe: Some(Arc::clone(&self.state)),
                    expected_output: Some(output.clone()),
                }))
                .wait()
                .await
                .unwrap();
            discard_known_checker_fixture_output(&output);
        }
    }

    async fn bounded_full_broker_actor(
        mut endpoint: NativeWorkerBrokerHost,
        mut checker: FullCheckerActor,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
    ) {
        for index in 0..5 {
            if index == 2 || index == 4 {
                checker
                    .next_check(host, conversation, if index == 2 { 1 } else { 2 })
                    .await;
            }
            let pending = endpoint
                .next_role()
                .await
                .expect("actual bounded role request");
            match pending {
                NativeProjectBrokerRequest::Decision(decision) if matches!(index, 0 | 2 | 4) => {
                    full_broker_decision_call(decision, host, conversation, index).await;
                }
                NativeProjectBrokerRequest::Worker(worker) if matches!(index, 1 | 3) => {
                    full_broker_worker_call(worker, host, conversation, index).await;
                }
                NativeProjectBrokerRequest::Worker(_) | NativeProjectBrokerRequest::Decision(_) => {
                    panic!("unexpected actual scheduler role or repair ordering: {index}")
                }
            }
        }
    }

    async fn cancel_generation_listener(
        dispatch: NativeWorkerBrokerDispatch,
        owner: Arc<ProjectGate>,
        drop_listener: bool,
    ) {
        let fixture = NativeRoleFixture::start().await;
        let server = fixture.server();
        Mock::given(method("POST"))
            .and(path("/v1/responses/input_tokens"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"object":"response.input_tokens","input_tokens":3})),
            )
            .mount(&server)
            .await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&entered);
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(move |_: &wiremock::Request| {
                signal.notify_one();
                ResponseTemplate::new(503).set_delay(Duration::from_secs(5))
            })
            .mount(&server)
            .await;
        let listener = dispatch.start_fixture(fixture);
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        if drop_listener {
            drop(listener);
            owner.revoke();
        } else {
            listener.cancel();
            tokio::time::timeout(Duration::from_secs(2), listener.wait())
                .await
                .unwrap()
                .unwrap();
        }
    }

    async fn cancelled_generation_listener_case(drop_listener: bool) {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let (registration, mut endpoint) = native_worker_broker(2).unwrap();
        let calls = Arc::new(AtomicU32::new(0));
        let mut assignments = native_broker_assignments();
        for role in [SwarmRole::Coordinator, SwarmRole::Reviewer] {
            let assignment = assignments.roles.get_mut(&role).unwrap();
            assignment.provider_id = "openai".into();
            assignment.model_slug = MODEL.into();
            assignment.reference = MODEL.into();
        }
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: fixture_check_runner(Box::new(BrokerFixtureChecker {
                calls: Arc::clone(&calls),
                state_probe: None,
                expected_output: None,
            })),
            assignments,
            after_accept: None,
        };
        let owner = Arc::clone(&route.owner);
        let mut handle = host
            .start_authorized_project(
                &conversation,
                tree,
                route,
                "synthetic task and required marker".into(),
                SwarmRunOverrides {
                    max_agents: Some(2),
                    max_rounds: Some(2),
                    token_budget: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
        let actor = async {
            let NativeProjectBrokerRequest::Decision(first) = endpoint.next_role().await.unwrap()
            else {
                panic!("expected planner")
            };
            full_broker_decision_call(first, &mut host, &conversation, 0).await;
            let NativeProjectBrokerRequest::Worker(second) = endpoint.next_role().await.unwrap()
            else {
                panic!("expected worker")
            };
            let offer = second
                .prepare(&mut host, &conversation, worker_settings(5))
                .unwrap();
            let code = offer.approval().approval().code().to_owned();
            let dispatch = offer
                .confirm(&mut host, &conversation, &code, soon())
                .unwrap();
            cancel_generation_listener(dispatch, owner, drop_listener).await;
        };
        let (events, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(drain_fixture(&mut handle), actor)
        })
        .await
        .unwrap();
        let snapshot = handle.snapshot();
        assert_ne!(snapshot.outcome, Some(SwarmOutcome::Verified));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(snapshot.usage.total_tokens, 5);
        assert_eq!(snapshot.usage.unconfirmed_submitted, 1);
        assert_eq!(snapshot.usage.unconfirmed_reserved, 0);
        assert_eq!(snapshot.usage.held_unconfirmed_tokens, 51);
        let worker = &snapshot.usage.by_role[&SwarmRole::Worker];
        assert_eq!(worker.total_tokens(), 0);
        assert_eq!(worker.unconfirmed_submitted, 1);
        assert_eq!(worker.held_unconfirmed_tokens, 51);
        assert_eq!(snapshot.usage.estimated_cost_usd, None);
        assert_eq!(events.iter().filter(|event|matches!(event,SwarmEvent::BoardPosted{entry}if entry.kind==crate::swarm::BoardEntryKind::PatchApplied)).count(),0);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "starting original\n"
        );
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn native_counted_full_broker_cancelled_generation_reports_held_not_confirmed() {
        cancelled_generation_listener_case(true).await;
        cancelled_generation_listener_case(false).await;
    }

    #[tokio::test]
    async fn native_counted_full_broker_runs_actual_scheduler_and_independent_bounded_repair() {
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        let (mut conversation, mut host, tree) = worker_project(&root);
        let (registration, endpoint) = native_worker_broker(4).unwrap();
        let (check_registration, check_endpoint) = native_checker_broker(1).unwrap();
        let support = tempfile::tempdir().unwrap();
        let executable = inert_checker_executable(support.path());
        let calls = Arc::new(AtomicU32::new(0));
        let mut assignments = native_broker_assignments();
        for role in [SwarmRole::Coordinator, SwarmRole::Reviewer] {
            let assignment = assignments.roles.get_mut(&role).unwrap();
            assignment.provider_id = "openai".into();
            assignment.model_slug = MODEL.into();
            assignment.reference = MODEL.into();
        }
        let route = AuthorizedProjectRoute {
            owner: tree.fixture_gate(),
            roles: registration.fixture_route(),
            checks: vec![declared_check()],
            verifier: check_registration.fixture_route(),
            assignments,
            after_accept: None,
        };
        std::fs::write(root.join("a.txt"), "independent outside edit\n").unwrap();
        let mut handle = host
            .start_authorized_project(
                &conversation,
                tree,
                route,
                "synthetic task and required marker".into(),
                SwarmRunOverrides {
                    max_agents: Some(2),
                    max_rounds: Some(2),
                    token_budget: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
        let state = Arc::clone(&handle.project_execution.as_ref().unwrap().state);
        let checker = FullCheckerActor {
            endpoint: check_endpoint,
            executable,
            calls: Arc::clone(&calls),
            state,
        };
        let (events, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                drain_fixture(&mut handle),
                bounded_full_broker_actor(endpoint, checker, &mut host, &conversation)
            )
        })
        .await
        .unwrap();
        let snapshot = handle.snapshot();
        assert_eq!(
            snapshot.outcome,
            Some(SwarmOutcome::Verified),
            "actual scheduler outcome {snapshot:#?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            snapshot.usage.total_tokens, 25,
            "exactly five separately settled role calls"
        );
        assert_eq!(
            snapshot.usage.by_role[&SwarmRole::Coordinator].total_tokens(),
            5
        );
        assert_eq!(
            snapshot.usage.by_role[&SwarmRole::Worker].total_tokens(),
            10
        );
        assert_eq!(
            snapshot.usage.by_role[&SwarmRole::Reviewer].total_tokens(),
            10
        );
        assert_eq!(events.iter().filter(|event|matches!(event,SwarmEvent::BoardPosted{entry}if entry.kind==crate::swarm::BoardEntryKind::PatchApplied)).count(),2);
        let (tree, reviewed) = handle.take_verified_project().unwrap();
        assert_eq!(tree.revision(), 2);
        let offer = host
            .prepare_project_patch_export(&conversation, &tree, &reviewed)
            .unwrap();
        let code = offer.code().to_owned();
        let patch = host
            .confirm_project_patch_export(&conversation, &tree, offer, &code, soon())
            .unwrap();
        assert!(patch.text().contains("+validated private proposal"));
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "independent outside edit\n"
        );
        patch.discard_fixture();
        conversation.shutdown().await;
    }

    struct BuiltinTestCase<'a> {
        file: &'a str,
        initial: &'a str,
        bad: &'a str,
        fixed: &'a str,
        outside: &'a str,
        recipe: crate::swarm::BuiltinProjectCheck,
        private_marker: Option<&'a str>,
    }

    fn contains_oracle_marker(value: &serde_json::Value, marker: &str, depth: usize) -> bool {
        use serde_json::Value;
        match value {
            Value::String(text) => {
                text.contains(marker)
                    || (depth > 0
                        && serde_json::from_str::<Value>(text)
                            .ok()
                            .is_some_and(|decoded| {
                                contains_oracle_marker(&decoded, marker, depth - 1)
                            }))
            }
            Value::Array(values) => values
                .iter()
                .any(|value| contains_oracle_marker(value, marker, depth)),
            Value::Object(values) => values.iter().any(|(key, value)| {
                key.contains(marker) || contains_oracle_marker(value, marker, depth)
            }),
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }

    fn check_oracle_wire(offer: &crate::swarm::ProviderRoleOffer, case: &BuiltinTestCase<'_>) {
        if let Some(marker) = case.private_marker {
            for wire in [offer.count_json(), offer.generation_json()] {
                assert!(
                    !wire.contains(marker),
                    "oracle marker reached actual provider wire"
                );
                let decoded = serde_json::from_str(wire).unwrap();
                assert!(
                    !contains_oracle_marker(&decoded, marker, 8),
                    "oracle marker reached decoded provider payload"
                );
            }
        }
    }

    #[test]
    fn actual_oracle_wire_assertion_detects_json_encoded_expected_leak() {
        let marker = "unique-synthetic-oracle-marker";
        let oracle = json!([{"input":7,"expected":marker}]).to_string();
        let injected = json!({"task":oracle});
        // The previous naive complete-blob assertion missed this exact leak.
        assert!(!injected.to_string().contains(&oracle));
        assert!(contains_oracle_marker(&injected, marker, 8));
    }

    async fn builtin_test_decision(
        request: NativeDecisionBrokerRequest,
        broker: &BuiltinProjectBrokerHost,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        task: &PlannedTask,
        case: &BuiltinTestCase<'_>,
        stage: usize,
    ) -> Option<(String, String)> {
        let mut witness = None;
        let role = request.role();
        let settings = broker.role_settings(role);
        let context = if stage == 0 {
            broker.selected_context()
        } else {
            vec![]
        };
        let offer = request
            .prepare(host, conversation, context, settings)
            .unwrap();
        let native = offer.approval().approval();
        check_oracle_wire(native, case);
        let payload = approved_payload(native);
        let task_payload: serde_json::Value =
            serde_json::from_str(payload["task"].as_str().unwrap()).unwrap();
        let decision = &task_payload["decision"];
        let response = if stage == 0 {
            assert_eq!(role, SwarmRole::Coordinator);
            json!({"summary":"JSON check task", "tasks":[task], "checks":[case.recipe.planned()]})
                .to_string()
        } else {
            assert_eq!(role, SwarmRole::Reviewer);
            assert!(matches!(stage, 3 | 6));
            let evidence = decision["check_evidence"].as_str().unwrap();
            if case.recipe.is_oms_login() {
                use sha2::{Digest, Sha256};
                assert!(evidence.contains("joined application check"));
                let record = &decision["check_records"][0];
                let output = record["output"].as_str().unwrap();
                let expected_input = if stage == 3 { case.bad } else { case.fixed };
                assert!(
                    output.contains(&format!("{:x}", Sha256::digest(expected_input.as_bytes())))
                );
                assert!(output.contains(if stage == 3 {
                    "login preference lost in second terminal"
                } else {
                    "login retained in second terminal"
                }));
                let artifact = output.split_once("binary-sha256 ").unwrap().1;
                assert!(
                    artifact.len() == 64
                        && artifact
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                );
                let id = output
                    .split_once("; job ")
                    .unwrap()
                    .1
                    .split(' ')
                    .next()
                    .unwrap();
                assert!(
                    id.len() == 32
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                );
                witness = Some((id.to_owned(), artifact.to_owned()));
                // Exact audit fields only, never selected Rust/logs/credentials.
                eprintln!(
                    "fixed OMS live control {}: {}",
                    if stage == 3 { "negative" } else { "repaired" },
                    output
                );
            } else {
                assert!(evidence.contains("actual host built-in checks"));
            }
            assert_eq!(
                decision["check_records"][0]["status"],
                if stage == 3 { "failed" } else { "passed" }
            );
            assert!(decision["check_records"][0]["exit_code"].is_null());
            // Even an approving reviewer cannot override an actual failed check.
            review_json()
        };
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        let (fixture, server) = if case.recipe.is_oms_login() {
            // Canned fixture meter only: realistically sized approvals, not
            // live provider tokenization or evidence about model cost.
            let (input, output) = if stage == 0 { (1200, 200) } else { (6000, 100) };
            scoped_broker_fixture_usage(&response, input, output).await
        } else {
            scoped_broker_fixture(&response).await
        };
        dispatch.execute_fixture(conversation, fixture).await;
        verify_scoped_http(&server, count, generation).await;
        witness
    }

    async fn builtin_test_worker(
        request: NativeWorkerBrokerRequest,
        broker: &BuiltinProjectBrokerHost,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        stage: usize,
        case: &BuiltinTestCase<'_>,
    ) {
        assert!(matches!(stage, 1 | 4));
        let offer = request
            .prepare(host, conversation, broker.role_settings(SwarmRole::Worker))
            .unwrap();
        let native = offer.approval().approval();
        check_oracle_wire(native, case);
        let payload = approved_payload(native);
        let file = payload["selected_private_files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == case.file)
            .unwrap();
        let text = if stage == 1 { case.bad } else { case.fixed };
        let response =
            json!({"summary":"one private project proposal","handoff_note":null,"edits":[{
                "name":case.file,"file_id":file["file_id"],"version":file["version"],
                "before_sha256":file["sha256"],"text":text
            }]})
            .to_string();
        let count = native.count_json().as_bytes().to_vec();
        let generation = native.generation_json().as_bytes().to_vec();
        let code = native.code().to_owned();
        let dispatch = offer.confirm(host, conversation, &code, soon()).unwrap();
        let (fixture, server) = if case.recipe.is_oms_login() {
            scoped_broker_fixture_usage(&response, 3000, 2600).await
        } else {
            scoped_broker_fixture(&response).await
        };
        dispatch.execute_fixture(conversation, fixture).await;
        verify_scoped_http(&server, count, generation).await;
    }

    async fn drive_builtin_test_roles(
        broker: &mut BuiltinProjectBrokerHost,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        required: &PlannedCheck,
        case: &BuiltinTestCase<'_>,
    ) {
        let mut red: Option<(String, String)> = None;
        let mut verified_pair = false;
        let mut task = native_worker_input().task;
        task.owned_files = vec![case.file.into()];
        task.context_files.clear();
        for stage in 0..7 {
            match broker.next().await.expect("actual host request") {
                BuiltinProjectRequest::Check(request) => {
                    assert!(matches!(stage, 2 | 5));
                    let recipe = broker
                        .recipe(request.name(), request.declared_command())
                        .unwrap();
                    assert_eq!(&recipe.planned(), required);
                    assert_eq!(recipe, case.recipe);
                    if let Some((oracle, _, _)) = recipe.javascript_oracle() {
                        let changed = crate::swarm::BuiltinProjectCheck::javascript(
                            case.file.into(),
                            r#"[{"input":2,"expected":99}]"#,
                        )
                        .unwrap();
                        assert_ne!(recipe, changed);
                        let altered = changed.planned();
                        assert!(broker.recipe(&altered.name, &altered.command).is_none());
                        assert!(!request.declared_command().contains(oracle));
                    }
                    let offer = request.prepare_builtin(host, conversation, recipe).unwrap();
                    let code = offer.approval().code().to_owned();
                    offer
                        .confirm(host, conversation, &code, soon())
                        .unwrap()
                        .start()
                        .wait()
                        .await
                        .unwrap();
                }
                BuiltinProjectRequest::Decision(request) => {
                    let seen = builtin_test_decision(
                        *request,
                        broker,
                        host,
                        conversation,
                        &task,
                        case,
                        stage,
                    )
                    .await;
                    match (stage, seen) {
                        (3, Some(receipt)) => red = Some(receipt),
                        (6, Some((job, binary))) => {
                            let (old_job, old_binary) = red.take().expect("real negative receipt");
                            assert_ne!(old_job, job, "old native receipt replayed");
                            assert_ne!(
                                old_binary, binary,
                                "checker did not build the repaired application"
                            );
                            verified_pair = true;
                        }
                        (_, None) => {}
                        _ => panic!("unexpected live receipt stage"),
                    }
                }
                BuiltinProjectRequest::Worker(request) => {
                    builtin_test_worker(*request, broker, host, conversation, stage, case).await;
                }
            }
        }
        if case.recipe.is_oms_login() {
            assert!(
                verified_pair,
                "two distinct native job/artifact witnesses were not observed"
            );
        }
    }

    fn assert_original_preserved(root: &std::path::Path, case: &BuiltinTestCase<'_>) {
        assert_eq!(
            std::fs::read_to_string(root.join(case.file)).unwrap(),
            case.outside
        );
        assert!(
            !root.join(".sakana").exists(),
            "host-only run created original workspace state"
        );
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }

    async fn run_builtin_repair_case(case: BuiltinTestCase<'_>) {
        if let Some(marker) = case.private_marker {
            for source in [case.initial, case.bad, case.fixed, case.outside] {
                assert!(
                    !source.contains(marker),
                    "marker must not already be in source"
                );
            }
        }
        let original = tempfile::tempdir().unwrap();
        let root = original.path().canonicalize().unwrap();
        std::fs::write(root.join(case.file), case.initial).unwrap();
        run_builtin_repair_at(case, root).await;
    }

    fn assert_builtin_export_and_original(
        handle: &mut crate::swarm::SwarmHandle,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        root: &std::path::Path,
        case: &BuiltinTestCase<'_>,
    ) {
        let live = case.recipe.is_oms_login();
        let (tree, reviewed) = handle.take_verified_project().unwrap();
        assert_eq!(tree.revision(), 2);
        let offer = host
            .prepare_project_patch_export(conversation, &tree, &reviewed)
            .unwrap();
        let code = offer.code().to_owned();
        let patch = host
            .confirm_project_patch_export(conversation, &tree, offer, &code, soon())
            .unwrap();
        if live {
            assert!(patch
                .text()
                .contains("+// oms199 public application acceptance"));
        } else {
            assert!(patch
                .text()
                .contains(&format!("+{}", case.fixed.trim_end())));
        }
        patch.discard_fixture();
        if live {
            // Check preservation through the same enrolled, no-follow native
            // capture. Never directly read an arbitrary original path or print
            // a mismatching source in an assertion.
            let mut observer = SwarmHostIntake::default();
            let only = ProjectSelection::new(vec![case.file.into()])
                .unwrap()
                .with_builtin_checks(vec![case.recipe.clone()])
                .unwrap();
            let offered = observer
                .prepare_project_worktree(conversation, only)
                .unwrap();
            let code = offered.code().to_owned();
            let unchanged = observer
                .confirm_project_worktree(offered, &code, conversation, soon())
                .unwrap();
            let observation = unchanged.observe(&[case.file.into()]).unwrap();
            assert!(
                observation.files()[0].text.as_deref() == Some(case.initial),
                "operator's original public source changed"
            );
        } else {
            assert_original_preserved(root, case);
        }
    }

    async fn run_builtin_repair_at(case: BuiltinTestCase<'_>, root: std::path::PathBuf) {
        let live = case.recipe.is_oms_login();
        let client = LlmClient::Http(
            HttpClient::new(AUTHORITY, "inert-fixture-key", "fixture-current-main")
                .with_provider(&Preset::OpenAi.provider()),
        )
        .with_retry();
        let mut conversation = Conversation::spawn_native_swarm_host(
            client,
            &root,
            Policy::workspace_write([root.clone()]),
        )
        .unwrap();
        assert!(!root.join(".sakana").exists());
        assert!(conversation.transcript_path().as_os_str().is_empty());
        let mut host = SwarmHostIntake::default();
        let selection = ProjectSelection::new(vec![case.file.into()])
            .unwrap()
            .with_builtin_checks(vec![case.recipe.clone()])
            .unwrap();
        let required = selection.builtin_checks()[0].planned();
        let offer = host
            .prepare_project_worktree(&conversation, selection)
            .unwrap();
        let code = offer.code().to_owned();
        let tree = host
            .confirm_project_worktree(offer, &code, &conversation, soon())
            .unwrap();
        if live {
            let observation = tree.observe(&[case.file.into()]).unwrap();
            assert!(
                observation.files()[0].text.as_deref() == Some(case.initial),
                "expected the pinned public green control in the native approved snapshot"
            );
        }
        let mut assignments = native_broker_assignments();
        for role in [SwarmRole::Coordinator, SwarmRole::Reviewer] {
            let assignment = assignments.roles.get_mut(&role).unwrap();
            assignment.provider_id = "openai".into();
            assignment.model_slug = MODEL.into();
            assignment.reference = MODEL.into();
        }
        // Same release issuer after exact profile resolution; only the model
        // wire uses the existing local HTTP fixture. All checker code and
        // authority below are the production path.
        let (mut handle, mut broker) = host
            .start_builtin_project_resolved(
                &conversation,
                tree,
                "repair selected function or document using registered evidence".into(),
                SwarmRunOverrides {
                    max_agents: Some(2),
                    max_rounds: Some(2),
                    token_budget: Some(if live { 64_000 } else { 100 }),
                    ..Default::default()
                },
                crate::swarm::SwarmUserConfig::default(),
                assignments,
            )
            .unwrap();
        if !live {
            std::fs::write(root.join(case.file), case.outside).unwrap();
        }
        let actor =
            drive_builtin_test_roles(&mut broker, &mut host, &conversation, &required, &case);
        let timeout = Duration::from_secs(if live {
            2 * crate::swarm::project_tree::fixed_login::RUNTIME_S + 60
        } else {
            20
        });
        let (events, ()) = tokio::time::timeout(timeout, async {
            tokio::join!(drain_fixture_with_timeout(&mut handle, timeout), actor)
        })
        .await
        .unwrap();
        assert_eq!(handle.snapshot().outcome, Some(SwarmOutcome::Verified));
        assert_eq!(
            handle.snapshot().usage.total_tokens,
            if live { 24_800 } else { 25 }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SwarmEvent::BoardPosted{entry}
            if entry.kind==crate::swarm::BoardEntryKind::PatchApplied))
                .count(),
            2
        );
        assert_builtin_export_and_original(&mut handle, &mut host, &conversation, &root, &case);
        conversation.shutdown().await;
    }

    /// Explicit target for an already provisioned isolated host. The test does
    /// not install a daemon, register a checkout or fall back to a fake verifier.
    /// Only local coordinator/worker/reviewer transports are substituted. Both
    /// native consent offers, the private scheduler/receipt/review/repair cycle,
    /// the registered local worker, two cold builds and two login oracles are real.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a separately authorized, enrolled fixed OMS worker and public control checkout"]
    async fn enrolled_oms_login_real_negative_then_repair() {
        use crate::swarm::project_tree::fixed_login::{available, project_enrolled, PATH};
        use sha2::{Digest, Sha256};
        // Test-only operand, not a product socket override or permission.
        let root = std::path::PathBuf::from(
            std::env::var_os("OMS199_PUBLIC_LOGIN_FIXTURE")
                .expect("set the operator-enrolled public b1 checkout for this acceptance only"),
        );
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        assert!(
            root.is_absolute(),
            "expected an absolute public fixture directory"
        );
        let anchor = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&root)
            .expect("expected a non-symlink directory, not a special input file");
        let before = anchor.metadata().unwrap();
        assert!(
            project_enrolled(&root, (before.dev(), before.ino())) && available(),
            "no enrolled public source/real isolated login worker; no acceptance"
        );
        // Fixtures do not read a project leaf before native host approval.
        // The state-machine itself captures exactly the enrolled existing file.
        let initial = include_str!("../../project_tree/fixtures/oms_login_v1_public_prefs.rs.txt");
        assert_eq!(
            format!("{:x}", Sha256::digest(initial.as_bytes())),
            "a8fed8560fe2f2f7f89a5a34f433a6fbd2ef0fb393087609ccc93fff0d360461"
        );
        let normal = "        providers::set_startup_preference(namespace);";
        let lost = "        drop(namespace); // #195 synthetic loss of startup preference";
        assert_eq!(initial.matches(normal).count(), 1);
        let bad = initial.replacen(normal, lost, 1);
        assert_eq!(
            format!("{:x}", Sha256::digest(bad.as_bytes())),
            "73ccb6a33acd91449760538152e925b218ffa892a7ecfc3e8afd93884fe0ab3c"
        );
        // Independent green overlay: not the service's prequalified baseline blob.
        let fixed = format!("{initial}\n// oms199 public application acceptance\n");
        run_builtin_repair_at(
            BuiltinTestCase {
                file: PATH,
                initial,
                bad: &bad,
                fixed: &fixed,
                outside: initial,
                recipe: crate::swarm::BuiltinProjectCheck::oms_login(),
                private_marker: None,
            },
            root,
        )
        .await;
    }

    #[tokio::test]
    async fn builtin_json_route_runs_actual_scheduler_parser_and_bounded_repair() {
        run_builtin_repair_case(BuiltinTestCase {
            file: "settings.json",
            initial: "{\"start\":true}\n",
            bad: "{\"broken\":}\n",
            fixed: "{\"repaired\":true}\n",
            outside: "{\"outside\":\"preserve\"}\n",
            recipe: crate::swarm::BuiltinProjectCheck::json("settings.json".into()).unwrap(),
            private_marker: None,
        })
        .await;
    }

    #[tokio::test]
    async fn builtin_pure_js_route_executes_failed_function_then_repaired_function() {
        run_builtin_repair_case(BuiltinTestCase {
            file: "logic.js",
            initial: "raw => JSON.stringify(JSON.parse(raw))\n",
            bad: "raw => JSON.stringify(JSON.parse(raw) + 2)\n",
            fixed: "raw => { const n = JSON.parse(raw); return JSON.stringify(n === 7 ? String.fromCharCode(111,109,115,49,57,57,45,111,114,97,99,108,101,45,52,99,55,54,102,49,54,101,101,57,56,97) : n * 2); }\n",
            outside: "// concurrent original edit must be retained\n",
            recipe: crate::swarm::BuiltinProjectCheck::javascript(
                "logic.js".into(),
                r#"[{"input":2,"expected":4},{"input":5,"expected":10},{"input":7,"expected":"oms199-oracle-4c76f16ee98a"}]"#,
            )
            .unwrap(),
            private_marker: Some("oms199-oracle-4c76f16ee98a"),
        })
        .await;
    }

    #[tokio::test]
    async fn unavailable_or_retired_pure_js_preflight_queues_no_provider_role() {
        for cancelled in [false, true] {
            let scratch = tempfile::tempdir().unwrap();
            let root = scratch.path().canonicalize().unwrap();
            std::fs::write(root.join("logic.js"), "raw => raw").unwrap();
            let mut conversation = session(&root);
            let mut host = SwarmHostIntake::default();
            let recipe = crate::swarm::BuiltinProjectCheck::javascript(
                "logic.js".into(),
                r#"[{"input":1,"expected":1}]"#,
            )
            .unwrap();
            let selected = ProjectSelection::new(vec!["logic.js".into()])
                .unwrap()
                .with_builtin_checks(vec![recipe.clone()])
                .unwrap();
            let offer = host
                .prepare_project_worktree(&conversation, selected)
                .unwrap();
            let code = offer.code().to_owned();
            let tree = host
                .confirm_project_worktree(offer, &code, &conversation, soon())
                .unwrap();
            let (role_registration, mut role_endpoint) = native_worker_broker(1).unwrap();
            let (check_registration, _check_endpoint) = native_checker_broker(1).unwrap();
            let route = AuthorizedProjectRoute {
                owner: tree.fixture_gate(),
                roles: role_registration.builtin_project_route(),
                checks: vec![recipe.planned()],
                verifier: check_registration.builtin_route(),
                assignments: assignments(),
                after_accept: None,
            };
            let execution = ProjectExecution::new(tree, route, 100).unwrap();
            execution
                .reject_js_preflight
                .store(!cancelled, std::sync::atomic::Ordering::Release);
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            let result = execution.plan("fix", &root, &cancel).await.unwrap_err();
            if cancelled {
                assert!(matches!(result.kind, BackendError::Cancelled));
            } else {
                assert!(
                    matches!(result.kind, BackendError::Blocked(ref text) if text.contains("no provider role request sent"))
                );
            }
            assert_eq!(result.usage.input_tokens, 0);
            assert_eq!(result.usage.output_tokens, 0);
            assert!(
                tokio::time::timeout(Duration::from_millis(30), role_endpoint.next_role())
                    .await
                    .is_err()
            );
            assert_eq!(execution.state().unwrap().tree().unwrap().revision(), 0);
            if !cancelled {
                let backend = Arc::clone(&execution);
                let req = crate::swarm::SwarmRequest {
                    prompt: "fix with required JS".into(),
                    cwd: root.clone(),
                    policy: Policy::workspace_write([root.clone()]),
                    session_model: "inert".into(),
                    session_effort: None,
                    web_search: false,
                    user_config: crate::swarm::SwarmUserConfig::default(),
                    overrides: SwarmRunOverrides::default(),
                    frontend_name: "fixture-headless-report".into(),
                    frontend_version: "0".into(),
                };
                let handle = crate::swarm::orchestrator::start_swarm_scoped(
                    req,
                    crate::swarm::SwarmPreset::Eco,
                    crate::swarm::PresetLimits {
                        max_agents: 1,
                        max_rounds: 2,
                        token_budget: 100,
                    },
                    assignments(),
                    backend,
                    Some(Arc::clone(&execution)),
                )
                .unwrap();
                let (report, _) = crate::swarm::run_swarm_to_completion(handle).await.unwrap();
                assert!(matches!(report.outcome, SwarmOutcome::Blocked { .. }));
                assert_eq!(report.usage.total_tokens, 0);
                assert_eq!(report.checks.len(), 1);
                assert_eq!(report.checks[0].command, recipe.planned().command);
                assert_eq!(report.checks[0].status, CheckStatus::Skipped);
                assert!(report.checks[0].exit_code.is_none());
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), role_endpoint.next_role())
                        .await
                        .is_err()
                );
            }
            conversation.shutdown().await;
        }
    }

    #[tokio::test]
    async fn builtin_json_broker_rejects_wrong_code_expiry_stale_revision_and_cancel() {
        for mode in ["wrong", "expired", "stale", "cancelled"] {
            let scratch = tempfile::tempdir().unwrap();
            let root = scratch.path().canonicalize().unwrap();
            std::fs::write(root.join("settings.json"), "{}").unwrap();
            let mut conversation = session(&root);
            let mut host = SwarmHostIntake::default();
            let scope = ProjectSelection::new(vec!["settings.json".into()])
                .unwrap()
                .with_builtin_json_checks(vec!["settings.json".into()])
                .unwrap();
            let recipe = scope.builtin_checks()[0].clone();
            let check = recipe.planned();
            let offer = host.prepare_project_worktree(&conversation, scope).unwrap();
            let code = offer.code().to_owned();
            let tree = host
                .confirm_project_worktree(offer, &code, &conversation, soon())
                .unwrap();
            let (registration, mut endpoint) = native_checker_broker(1).unwrap();
            let route = AuthorizedProjectRoute {
                owner: tree.fixture_gate(),
                roles: InertRoleRoute::new(false, false, None),
                checks: vec![check.clone()],
                verifier: registration.builtin_route(),
                assignments: assignments(),
                after_accept: None,
            };
            let execution = ProjectExecution::new(tree, route, 100).unwrap();
            let cancel = CancellationToken::new();
            let actor = async {
                let request = endpoint.next().await.unwrap();
                let offer = request
                    .prepare_builtin(&mut host, &conversation, recipe)
                    .unwrap();
                let code = offer.approval().code().to_owned();
                match mode {
                    "wrong" => {
                        assert!(offer
                            .confirm(&mut host, &conversation, "wrong", soon())
                            .is_err());
                    }
                    "expired" => {
                        assert!(offer
                            .confirm(&mut host, &conversation, &code, Instant::now())
                            .is_err());
                    }
                    "stale" | "cancelled" => {
                        let dispatch = offer
                            .confirm(&mut host, &conversation, &code, soon())
                            .unwrap();
                        if mode == "stale" {
                            let mut state = execution.state().unwrap();
                            let tree = state.tree_mut().unwrap();
                            let seen = tree.observe(&["settings.json".into()]).unwrap();
                            let file = &seen.files()[0];
                            let change = ProjectEdit {
                                name: file.name.clone(),
                                file_id: file.file_id,
                                version: file.version,
                                before_sha256: file.sha256.clone(),
                                text: Some("{\"new\":true}".into()),
                                executable: None,
                            };
                            tree.accept_edits(seen, vec![change], &cancel).unwrap();
                            drop(state);
                        } else {
                            cancel.cancel();
                        }
                        dispatch.start().wait().await.unwrap();
                    }
                    _ => unreachable!(),
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(execution.verify_check(&check, &root, &cancel), actor)
            })
            .await
            .unwrap();
            assert!(result.is_err(), "{mode}");
            assert!(execution.state().unwrap().checked.is_empty(), "{mode}");
            assert_eq!(
                std::fs::read_to_string(root.join("settings.json")).unwrap(),
                "{}"
            );
            conversation.shutdown().await;
        }
    }
}
