//! Actual scoped scheduler using only test-admitted bytes and local roles.
//! No provider request, native source issuer, parent lease or export exists.

use super::*;
use crate::policy::Policy;
use crate::swarm::orchestrator::{resolve_limits, start_swarm_scoped};
use crate::swarm::project_tree::portable_run::PortableRunTree;
use crate::swarm::{
    BoardEntryKind, BuiltinProjectCheck, FindingSeverity, ProjectSelection, ReviewFinding,
    ReviewVerdict, RoleAssignment, RoleExecutionKind, SwarmEvent, SwarmHandle, SwarmOutcome,
    SwarmPlan, SwarmRequest, SwarmRole, SwarmRunOverrides, SwarmUserConfig,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

const JSON: &str = "data.json";
const JS: &str = "logic.js";
const BASE_JSON: &str = "{\"value\":0}\n";
const BAD_JSON: &str = "{\"value\":\n";
const GOOD_JSON: &str = "{\"value\":2}\n";
const BASE_JS: &str = "raw => raw\n";
const BAD_JS: &str = "raw => JSON.stringify(JSON.parse(raw) + 2)\n";
const GOOD_JS: &str = "raw => JSON.stringify(JSON.parse(raw) * 2)\n";

fn tree() -> PortableRunTree {
    let selection = ProjectSelection::new(vec![JSON.into(), JS.into()])
        .unwrap()
        .with_builtin_checks(vec![
            BuiltinProjectCheck::json(JSON.into()).unwrap(),
            BuiltinProjectCheck::javascript(
                JS.into(),
                r#"[{"input":2,"expected":4},{"input":5,"expected":10}]"#,
            )
            .unwrap(),
        ])
        .unwrap();
    PortableRunTree::from_fixture(
        &selection,
        &[(JSON, BASE_JSON, false), (JS, BASE_JS, false)],
    )
    .unwrap()
}

fn boxed_tree() -> Box<dyn PortableFixtureTree> {
    Box::new(tree())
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
                    provider_id: "offline-portable-fixture".into(),
                    model_slug: format!("fixture-{}", role.as_str()),
                    reference: "fixture only".into(),
                    effort: None,
                    inherited_from_session: false,
                    cross_provider: false,
                }
            };
            (role, assignment)
        })
        .collect();
    ResolvedAssignments {
        session_provider_id: "offline-portable-fixture".into(),
        session_model: "fixture".into(),
        roles,
    }
}

struct ReviewBarrier {
    entered: Notify,
    release: Notify,
}

struct LocalRoles {
    plans: AtomicU32,
    workers: AtomicU32,
    reviews: AtomicU32,
    stale_nonce: bool,
    review_barrier: Option<Arc<ReviewBarrier>>,
}

impl LocalRoles {
    fn new(stale_nonce: bool, review_barrier: Option<Arc<ReviewBarrier>>) -> Arc<Self> {
        Arc::new(Self {
            plans: AtomicU32::new(0),
            workers: AtomicU32::new(0),
            reviews: AtomicU32::new(0),
            stale_nonce,
            review_barrier,
        })
    }
}

fn proposal(file: &ProjectFile, text: &str) -> ProjectEdit {
    ProjectEdit {
        name: file.name.clone(),
        file_id: file.file_id,
        version: file.version,
        before_sha256: file.sha256.clone(),
        text: Some(text.into()),
        executable: None,
    }
}

impl ProjectRoles for LocalRoles {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        scope: &'a [String],
        checks: &'a [PlannedCheck],
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            self.plans.fetch_add(1, Ordering::SeqCst);
            assert_eq!(scope, &[JSON, JS]);
            assert_eq!(checks.len(), 2);
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "one synthetic whole-revision worker".into(),
                    tasks: vec![PlannedTask {
                        id: "repair".into(),
                        worker_name: "alpha".into(),
                        title: "repair selected data".into(),
                        instructions: "edit both selected files".into(),
                        context_files: Vec::new(),
                        owned_files: scope.to_vec(),
                    }],
                    checks: checks.to_vec(),
                },
                usage: CallUsage::default(),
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
            assert_eq!(input.owned.len(), 2);
            let edits = match input.round {
                1 => {
                    assert_eq!(input.revision, 0);
                    assert_eq!(input.owned[0].text.as_deref(), Some(BASE_JSON));
                    assert_eq!(input.owned[1].text.as_deref(), Some(BASE_JS));
                    vec![
                        proposal(&input.owned[0], BAD_JSON),
                        proposal(&input.owned[1], BAD_JS),
                    ]
                }
                2 => {
                    assert_eq!(input.revision, 1);
                    assert_eq!(input.owned[0].text.as_deref(), Some(BAD_JSON));
                    assert_eq!(input.owned[1].text.as_deref(), Some(BAD_JS));
                    assert!(input.repair_feedback.is_some());
                    vec![
                        proposal(&input.owned[0], GOOD_JSON),
                        proposal(&input.owned[1], GOOD_JS),
                    ]
                }
                _ => panic!("unexpected repair round"),
            };
            Ok(ProjectWorkerReply {
                edits,
                summary: "local fixture proposal only".into(),
                handoff_note: None,
                usage: CallUsage::default(),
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
            let stale = self.stale_nonce;
            let barrier = self.review_barrier.clone();
            // Distinct local reviewer task, awaited to completion. Unlike a
            // simulated verifier it consumes the actual diff and records.
            let reply = tokio::spawn(async move {
                if let Some(barrier) = barrier {
                    barrier.entered.notify_one();
                    barrier.release.notified().await;
                }
                assert_eq!(call.round, input.round);
                assert_eq!(call.reviewer, "offline-portable-fixture:fixture-reviewer");
                assert_eq!(call.evidence_sha256.len(), 64);
                assert_eq!(input.diff.changed_files, vec![JSON, JS]);
                assert_eq!(input.checks.len(), 2);
                let approved = input
                    .checks
                    .iter()
                    .all(|record| record.status == CheckStatus::Passed)
                    && [GOOD_JSON, GOOD_JS].iter().all(|expected| {
                        input
                            .diff
                            .unified_diff
                            .lines()
                            .any(|line| line.strip_prefix('+') == Some(expected.trim_end()))
                    });
                if stale {
                    call.nonce = Arc::new(());
                }
                IndependentReviewReply {
                    call,
                    output: ReviewOutput {
                        verdict: ReviewVerdict {
                            approved,
                            summary: if approved {
                                "local fresh review of exact repaired diff".into()
                            } else {
                                "local fresh review requires repair".into()
                            },
                            findings: if approved {
                                Vec::new()
                            } else {
                                vec![ReviewFinding {
                                    id: "repair".into(),
                                    severity: FindingSeverity::Blocking,
                                    file: Some(JSON.into()),
                                    summary: "actual checks or diff require repair".into(),
                                    suggestion: Some("repair the two selected files".into()),
                                }]
                            },
                        },
                        usage: CallUsage::default(),
                    },
                }
            })
            .await
            .map_err(|_| BackendError::Blocked("local reviewer did not join".into()))?;
            self.reviews.fetch_add(1, Ordering::SeqCst);
            Ok(reply)
        })
    }
}

fn start(roles: Arc<LocalRoles>, reject_preflight: bool) -> (Arc<ProjectExecution>, SwarmHandle) {
    let mut tree = Some(tree());
    let owner = Arc::clone(tree.as_ref().unwrap().owner());
    let checks = tree
        .as_ref()
        .unwrap()
        .builtin_checks()
        .iter()
        .map(BuiltinProjectCheck::planned)
        .collect();
    let assignments = assignments();
    let request = SwarmRequest {
        prompt: "synthetic portable scheduler repair".into(),
        cwd: PathBuf::from("portable-fixture-no-project-root"),
        policy: Policy::strict(),
        session_model: assignments.session_model.clone(),
        session_effort: None,
        web_search: false,
        user_config: SwarmUserConfig::default(),
        overrides: SwarmRunOverrides {
            max_agents: Some(1),
            max_rounds: Some(2),
            token_budget: Some(100),
            ..Default::default()
        },
        frontend_name: "portable-scheduler-fixture".into(),
        frontend_version: String::new(),
    };
    let (preset, limits) = resolve_limits(&request.user_config, &request.overrides).unwrap();
    assert_eq!(limits.max_agents, 1);
    tree.as_ref()
        .unwrap()
        .bind_scheduler_token_ceiling(limits.token_budget)
        .unwrap();
    let portable: Box<dyn PortableFixtureTree> = Box::new(tree.take().unwrap());
    drop(tree);
    let execution = Arc::new(ProjectExecution {
        owner,
        roles,
        checks,
        reviewer: "offline-portable-fixture:fixture-reviewer".into(),
        worker_assignment: assignments.get(SwarmRole::Worker).clone(),
        coordinator_assignment: assignments.get(SwarmRole::Coordinator).clone(),
        reviewer_assignment: assignments.get(SwarmRole::Reviewer).clone(),
        scheduler_token_ceiling: limits.token_budget,
        verifier: RunVerifier::Portable,
        state: Arc::new(Mutex::new(ExecutionState {
            tree: Some(ProjectRunTree::Portable(portable)),
            checked: Vec::new(),
            reviewed: None,
            receipts: BTreeMap::new(),
        })),
        reject_js_preflight: std::sync::atomic::AtomicBool::new(reject_preflight),
        #[cfg(target_os = "linux")]
        after_accept: None,
    });
    let backend: Arc<dyn SwarmBackend> = Arc::<ProjectExecution>::clone(&execution);
    let handle = start_swarm_scoped(
        request,
        preset,
        limits,
        assignments,
        backend,
        Some(Arc::clone(&execution)),
    )
    .unwrap();
    (execution, handle)
}

async fn drain(handle: &mut SwarmHandle) -> Vec<SwarmEvent> {
    tokio::time::timeout(Duration::from_secs(45), async {
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let finished = matches!(event, SwarmEvent::Finished { .. });
            events.push(event);
            if finished {
                break;
            }
        }
        handle.reap().await.unwrap();
        events
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn portable_scheduler_real_checks_fail_repair_and_accept_joined_review() {
    let roles = LocalRoles::new(false, None);
    let (execution, mut handle) = start(Arc::clone(&roles), false);
    let events = drain(&mut handle).await;
    let snapshot = handle.snapshot();
    assert_eq!(snapshot.outcome, Some(SwarmOutcome::Verified));
    assert_eq!(snapshot.last_reviewed_round, Some(2));
    assert_eq!(roles.plans.load(Ordering::SeqCst), 1);
    assert_eq!(roles.workers.load(Ordering::SeqCst), 2);
    assert_eq!(roles.reviews.load(Ordering::SeqCst), 2);
    let board_events: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let SwarmEvent::BoardPosted { entry } = event {
                Some(entry)
            } else {
                None
            }
        })
        .collect();
    for (round, kind, expected) in [
        (1, BoardEntryKind::PatchApplied, 1),
        (1, BoardEntryKind::VerificationFailed, 2),
        (2, BoardEntryKind::PatchApplied, 1),
        (2, BoardEntryKind::VerificationPassed, 2),
    ] {
        assert_eq!(
            board_events
                .iter()
                .filter(|entry| entry.round == round && entry.kind == kind)
                .count(),
            expected
        );
    }
    assert!(execution.ready().is_ok());
    assert!(handle.take_verified_project().is_err());
    assert!(
        execution.ready().is_ok(),
        "refusal must not consume evidence"
    );
    let state = execution.state().unwrap();
    assert!(
        state.tree().is_err(),
        "native authority must refuse portable"
    );
    let tree = state.run_tree().unwrap().portable().unwrap();
    assert_eq!(tree.revision(), 2);
    assert_eq!(tree.fixture_texts(JSON).unwrap(), (BASE_JSON, GOOD_JSON));
    assert_eq!(tree.fixture_texts(JS).unwrap(), (BASE_JS, GOOD_JS));
    let review = tree.review_input().unwrap();
    assert_eq!(review.tree_sha256(), tree.tree_sha256());
    assert_eq!(review.changed_files(), &[JSON, JS]);
    drop(state);
    assert_eq!(snapshot.checks.len(), 2);
    assert!(snapshot
        .checks
        .iter()
        .all(|record| record.status == CheckStatus::Passed));
}

#[tokio::test]
async fn portable_scheduler_refuses_stale_reviewer_and_unavailable_preflight() {
    for (stale, reject) in [(true, false), (false, true)] {
        let roles = LocalRoles::new(stale, None);
        let (execution, mut handle) = start(Arc::clone(&roles), reject);
        drain(&mut handle).await;
        assert!(matches!(
            handle.snapshot().outcome,
            Some(SwarmOutcome::Blocked { .. })
        ));
        assert!(execution.ready().is_err());
        assert!(handle.take_verified_project().is_err());
        if reject {
            assert_eq!(roles.plans.load(Ordering::SeqCst), 0);
            assert_eq!(roles.workers.load(Ordering::SeqCst), 0);
            assert_eq!(roles.reviews.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(roles.reviews.load(Ordering::SeqCst), 1);
            assert_eq!(handle.snapshot().last_reviewed_round, None);
        }
    }
}

#[tokio::test]
async fn portable_scheduler_refuses_reordered_real_passing_receipts() {
    let barrier = Arc::new(ReviewBarrier {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let roles = LocalRoles::new(false, Some(Arc::clone(&barrier)));
    let (execution, mut handle) = start(Arc::clone(&roles), false);
    // Let the real failed round's ordered receipts and review drive repair.
    tokio::time::timeout(Duration::from_secs(30), barrier.entered.notified())
        .await
        .unwrap();
    barrier.release.notify_one();
    tokio::time::timeout(Duration::from_secs(30), barrier.entered.notified())
        .await
        .unwrap();
    {
        let mut state = execution.state().unwrap();
        assert_eq!(state.checked.len(), 2);
        for (receipt, plan) in state.checked.iter().zip(execution.required_checks()) {
            let [actual] = receipt.checks() else {
                panic!("one authentic record per checker join");
            };
            assert_eq!(actual.name, plan.name);
            assert_eq!(actual.command, plan.command);
            assert_eq!(actual.status, CheckStatus::Passed);
            assert_eq!(
                receipt.evidence(),
                crate::swarm::ProjectCheckEvidence::BuiltinHostChecks
            );
        }
        // The actual scheduler always preserves declared order. Deliberately
        // disorder its two already accepted real receipts at this test-only
        // boundary, after the fresh reviewer saw the original exact input.
        state.checked.reverse();
        drop(state);
    }
    barrier.release.notify_one();
    drain(&mut handle).await;
    let snapshot = handle.snapshot();
    assert!(matches!(
        snapshot.outcome,
        Some(SwarmOutcome::Blocked { ref reason })
            if reason.contains("mismatched check receipt")
    ));
    assert_eq!(snapshot.last_reviewed_round, Some(1));
    assert_eq!(roles.reviews.load(Ordering::SeqCst), 2);
    assert!(execution.ready().is_err());
    assert!(handle.take_verified_project().is_err());
}

#[tokio::test]
async fn portable_scheduler_stop_keeps_joined_reviewer_owned() {
    let barrier = Arc::new(ReviewBarrier {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let roles = LocalRoles::new(false, Some(Arc::clone(&barrier)));
    let (execution, mut handle) = start(Arc::clone(&roles), false);
    tokio::time::timeout(Duration::from_secs(30), barrier.entered.notified())
        .await
        .unwrap();
    assert!(handle.revoke(Duration::from_millis(25)).await.is_err());
    assert_eq!(roles.reviews.load(Ordering::SeqCst), 0);
    assert!(execution.ready().is_err());
    barrier.release.notify_one();
    drain(&mut handle).await;
    assert_eq!(roles.reviews.load(Ordering::SeqCst), 1);
    assert_eq!(handle.snapshot().outcome, Some(SwarmOutcome::Cancelled));
    assert!(handle.take_verified_project().is_err());
}

#[test]
fn portable_batch_is_atomic_and_refuses_foreign_or_stale_observation() {
    let mut current = boxed_tree();
    let other = boxed_tree();
    let selected = vec![JSON.into(), JS.into()];
    let cancel = CancellationToken::new();
    let refused = {
        let foreign = other.observe(&selected).unwrap();
        let foreign_edit = proposal(&foreign.files()[0], GOOD_JSON);
        current.accept_edits(foreign, vec![foreign_edit], &cancel)
    };
    assert!(refused.is_err());
    drop(other);
    let refused = {
        let invalid = current.observe(&selected).unwrap();
        let first = proposal(&invalid.files()[0], GOOD_JSON);
        let mut second = proposal(&invalid.files()[1], GOOD_JS);
        second.before_sha256 = "invalid".into();
        current.accept_edits(invalid, vec![first, second], &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let duplicate = current.observe(&selected).unwrap();
        let edits = vec![
            proposal(&duplicate.files()[0], GOOD_JSON),
            proposal(&duplicate.files()[0], BAD_JSON),
        ];
        current.accept_edits(duplicate, edits, &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let unselected = current.observe(&[JSON.into()]).unwrap();
        let external = current.observe(&[JS.into()]).unwrap();
        let edit = proposal(&external.files()[0], GOOD_JS);
        drop(external);
        current.accept_edits(unselected, vec![edit], &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let deletion = current.observe(&[JSON.into()]).unwrap();
        let mut edit = proposal(&deletion.files()[0], GOOD_JSON);
        edit.text = None;
        current.accept_edits(deletion, vec![edit], &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let mode = current.observe(&[JSON.into()]).unwrap();
        let mut edit = proposal(&mode.files()[0], GOOD_JSON);
        edit.executable = Some(true);
        current.accept_edits(mode, vec![edit], &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let retired = current.observe(&[JSON.into()]).unwrap();
        let edit = proposal(&retired.files()[0], GOOD_JSON);
        let stopping = CancellationToken::new();
        stopping.cancel();
        current.accept_edits(retired, vec![edit], &stopping)
    };
    assert!(refused.is_err());
    assert_eq!(current.revision(), 0);
    assert_eq!(current.fixture_texts(JSON).unwrap(), (BASE_JSON, BASE_JSON));
    let refused = {
        let old = current.observe(&selected).unwrap();
        let receipt = {
            let exact = current.observe(&selected).unwrap();
            let edits = vec![
                proposal(&exact.files()[0], GOOD_JSON),
                proposal(&exact.files()[1], GOOD_JS),
            ];
            current.accept_edits(exact, edits, &cancel).unwrap()
        };
        assert_eq!(receipt.revision, 1);
        assert_eq!(receipt.changed_files, vec![JSON, JS]);
        assert_eq!(receipt.tree_sha256, current.tree_sha256());
        let old_edit = proposal(&old.files()[0], BAD_JSON);
        current.accept_edits(old, vec![old_edit], &cancel)
    };
    assert!(refused.is_err());
    assert_eq!(current.revision(), 1);
    let receipt = {
        let noop = current.observe(&selected).unwrap();
        let same = proposal(&noop.files()[0], GOOD_JSON);
        current.accept_edits(noop, vec![same], &cancel).unwrap()
    };
    assert_eq!(receipt.revision, 1);
    assert!(receipt.changed_files.is_empty());
}

#[test]
fn portable_batch_retains_revision_slots_until_observations_drop() {
    let mut current = boxed_tree();
    let cancel = CancellationToken::new();
    let selected = vec![JSON.into()];
    let mut held = Vec::new();
    for round in 1..=3 {
        {
            let observed = current.observe(&selected).unwrap();
            let edit = proposal(&observed.files()[0], &format!("{{\"value\":{round}}}\n"));
            current.accept_edits(observed, vec![edit], &cancel).unwrap();
        }
        held.push(current.observe(&selected).unwrap());
    }
    let refused = {
        let observed = current.observe(&selected).unwrap();
        let edit = proposal(&observed.files()[0], GOOD_JSON);
        current.accept_edits(observed, vec![edit], &cancel)
    };
    assert!(refused.is_err());
    assert_eq!(current.revision(), 3);
    drop(held.remove(0));
    {
        let observed = current.observe(&selected).unwrap();
        let edit = proposal(&observed.files()[0], GOOD_JSON);
        current.accept_edits(observed, vec![edit], &cancel).unwrap();
    }
    assert_eq!(current.revision(), 4);
    // The boxed owning boundary never releases a pinned observation early.
    // Dropping that owner revokes the real gate, even while snapshots remain.
    let owner = Arc::clone(current.owner());
    drop(current);
    assert!(owner.revocation().is_cancelled());
    assert!(owner.live().is_err());
    drop(held);
}

#[tokio::test]
async fn portable_checker_rejects_actual_foreign_stale_or_cancelled_completions() {
    let mut current = boxed_tree();
    let other = boxed_tree();
    let cancel = CancellationToken::new();
    let plan = current.builtin_checks()[0].planned();
    let wrong = PlannedCheck {
        name: plan.name.clone(),
        command: "unapproved".into(),
    };
    assert!(current.prepare_check(&wrong, &cancel).is_err());
    let refused = {
        let foreign = current
            .prepare_check(&plan, &cancel)
            .unwrap()
            .execute()
            .await
            .unwrap();
        other.accept_check(foreign, &cancel)
    };
    assert!(refused.is_err());
    drop(other);
    let refused = {
        let stale = current
            .prepare_check(&plan, &cancel)
            .unwrap()
            .execute()
            .await
            .unwrap();
        {
            let observed = current.observe(&[JSON.into()]).unwrap();
            let edit = proposal(&observed.files()[0], GOOD_JSON);
            current.accept_edits(observed, vec![edit], &cancel).unwrap();
        }
        current.accept_check(stale, &cancel)
    };
    assert!(refused.is_err());
    let refused = {
        let joined = current
            .prepare_check(&plan, &cancel)
            .unwrap()
            .execute()
            .await
            .unwrap();
        cancel.cancel();
        current.accept_check(joined, &cancel)
    };
    assert!(refused.is_err());
}
