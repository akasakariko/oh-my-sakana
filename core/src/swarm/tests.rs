use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[cfg(target_os = "linux")]
use super::benchmark::BenchmarkCase;
use super::benchmark::{compare_single_vs_swarm, AgentSingleAgentRunner, SingleAgentRunner};
use super::board::{BoardEntryKind, MessageBoard};
use super::config::{
    parse_swarm_slash_args, resolve_limits, resolve_role_assignments_with_providers, ModelPricing,
    PauseReason, PresetLimits, ResolvedAssignments, RoleAssignment, SwarmPreset, SwarmRole,
    SwarmRunOverrides, SwarmSlashAction, SwarmUserConfig,
};
use super::events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, SwarmEvent, SwarmOutcome, SwarmPlan, TaskStatus, WorkerState,
};
use super::orchestrator::{
    run_swarm_to_completion, start_swarm_with_backend, AgentSwarmBackend, BackendError, BoxFuture,
    CallUsage, PlanOutput, ReviewInput, ReviewOutput, StepError, SwarmBackend, SwarmRequest,
    VerifyOutput, WorkerInput, WorkerOutput,
};
use super::workspace::{WorkspaceSnapshot, WriteCoordinator};
use crate::client::mock::completion_response;
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::providers::Provider;

fn default_assignments(model: &str) -> ResolvedAssignments {
    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        if role == SwarmRole::Verifier {
            roles.insert(role, RoleAssignment::local_checks());
            continue;
        }
        roles.insert(
            role,
            RoleAssignment {
                role,
                execution_kind: super::RoleExecutionKind::Model,
                provider_id: "local".to_owned(),
                model_slug: model.to_owned(),
                reference: model.to_owned(),
                effort: None,
                inherited_from_session: true,
                cross_provider: false,
            },
        );
    }
    ResolvedAssignments {
        session_provider_id: "local".to_owned(),
        session_model: model.to_owned(),
        roles,
    }
}

fn base_request(cwd: &Path, prompt: &str) -> SwarmRequest {
    SwarmRequest {
        prompt: prompt.to_owned(),
        cwd: cwd.to_path_buf(),
        policy: Policy::workspace_write([cwd.to_path_buf()]),
        session_model: "test-model".to_owned(),
        session_effort: None,
        web_search: false,
        user_config: SwarmUserConfig::default(),
        overrides: SwarmRunOverrides::default(),
        frontend_name: "oms-test".to_owned(),
        frontend_version: "0.0.0".to_owned(),
    }
}

struct RepairScenarioBackend {
    review_calls: AtomicU32,
    verify_calls: AtomicU32,
    saw_worker_conclusion_in_review: Mutex<bool>,
    saw_current_round_check_in_review: Mutex<bool>,
    repair_abort: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
}

impl RepairScenarioBackend {
    fn new() -> Self {
        Self {
            review_calls: AtomicU32::new(0),
            verify_calls: AtomicU32::new(0),
            saw_worker_conclusion_in_review: Mutex::new(false),
            saw_current_round_check_in_review: Mutex::new(false),
            repair_abort: None,
        }
    }
}

impl SwarmBackend for RepairScenarioBackend {
    fn plan<'a>(
        &'a self,
        _request: &'a str,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "Fix login state persistence".to_owned(),
                    tasks: vec![PlannedTask {
                        id: "t1".to_owned(),
                        worker_name: "auth_worker".to_owned(),
                        title: "Persist login token".to_owned(),
                        instructions: "Write fix to auth.rs".to_owned(),
                        context_files: vec!["auth.rs".to_owned()],
                        owned_files: vec!["auth.rs".to_owned()],
                    }],
                    checks: vec![PlannedCheck {
                        name: "unit".to_owned(),
                        command: "check auth".to_owned(),
                    }],
                },
                usage: CallUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            if let Some((entered, release)) =
                self.repair_abort.as_ref().filter(|_| input.round == 2)
            {
                entered.notify_one();
                release.notified().await;
                return Err(BackendError::Blocked("round two worker cannot finish".into()).into());
            }
            let content = if input.round == 1 {
                "pub fn persist() -> bool { false }\n"
            } else {
                assert!(input
                    .repair_feedback
                    .as_deref()
                    .is_some_and(|f| f.contains("returns false")));
                "pub fn persist() -> bool { true }\n"
            };
            std::fs::write(cwd.join("auth.rs"), content).unwrap();
            Ok(WorkerOutput {
                summary: "WORKER_SELF_CONCLUSION_SECRET".to_owned(),
                handoff_note: Some("WORKER_SELF_CONCLUSION_SECRET".to_owned()),
                usage: CallUsage {
                    input_tokens: 200,
                    output_tokens: 100,
                    cached_input_tokens: 20,
                    ..Default::default()
                },
            })
        })
    }

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            self.review_calls.fetch_add(1, Ordering::Relaxed);
            if !input.checks.is_empty() {
                *self.saw_current_round_check_in_review.lock().unwrap() = true;
            }
            if input
                .diff
                .unified_diff
                .contains("WORKER_SELF_CONCLUSION_SECRET")
            {
                *self.saw_worker_conclusion_in_review.lock().unwrap() = true;
            }
            let verdict = if input.diff.unified_diff.contains("-> bool { true }") {
                ReviewVerdict {
                    approved: true,
                    summary: "Fix looks sound".to_owned(),
                    findings: Vec::new(),
                }
            } else {
                ReviewVerdict {
                    approved: false,
                    summary: "persist() still returns false".to_owned(),
                    findings: vec![ReviewFinding {
                        id: "f1".to_owned(),
                        severity: FindingSeverity::Blocking,
                        file: Some("auth.rs".to_owned()),
                        summary: "persist() returns false instead of true".to_owned(),
                        suggestion: Some("Return true after saving state".to_owned()),
                    }],
                }
            };
            Ok(ReviewOutput {
                verdict,
                usage: CallUsage {
                    input_tokens: 150,
                    output_tokens: 60,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            self.verify_calls.fetch_add(1, Ordering::Relaxed);
            let body = std::fs::read_to_string(cwd.join("auth.rs")).unwrap_or_default();
            let passed = body.contains("-> bool { true }");
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status: if passed {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    },
                    exit_code: Some(if passed { 0 } else { 1 }),
                    output: if passed {
                        "ok".to_owned()
                    } else {
                        "assertion failed: persist() == false".to_owned()
                    },
                    duration_ms: 5,
                },
                usage: CallUsage::default(),
            })
        })
    }
}

#[tokio::test]
async fn bad_first_patch_repaired_after_fresh_review_and_verified() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("auth.rs"),
        "pub fn persist() -> bool { false }\n",
    )
    .unwrap();
    let backend = Arc::new(RepairScenarioBackend::new());
    let handle = start_swarm_with_backend(
        base_request(dir.path(), "fix login state"),
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("test-model"),
        Arc::clone(&backend) as Arc<dyn SwarmBackend>,
    )
    .unwrap();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();

    fn assert_local_checks(value: &serde_json::Value) {
        assert_eq!(value["execution_kind"], "local_checks");
        for model_field in ["provider_id", "model_slug", "model", "effort", "reference"] {
            assert!(value.get(model_field).is_none(), "unexpected {model_field}");
        }
    }
    let structured_report = serde_json::to_value(&report).unwrap();
    assert_local_checks(&structured_report["assignments"]["roles"]["verifier"]);
    assert!(structured_report["usage"]["by_role"]
        .get("verifier")
        .is_none());
    assert_eq!(
        structured_report["assignments"]["session_model"],
        "test-model"
    );
    assert_eq!(
        structured_report["assignments"]["roles"]["worker"]["model_slug"],
        "test-model"
    );
    assert!(structured_report["assignments"]["roles"]["worker"]
        .get("execution_kind")
        .is_none());
    assert!(events.iter().any(|event| {
        if !matches!(event, SwarmEvent::WorkerUpdated { worker } if worker.role == SwarmRole::Verifier) { return false; }
        let json = serde_json::to_value(event).unwrap();
        assert_local_checks(&json["worker"]);
        assert_eq!(json["worker"]["usage"]["requests"], 0);
        true
    }));
    for event in &events {
        let json = serde_json::to_value(event).unwrap();
        if matches!(event, SwarmEvent::Started { .. }) {
            assert_local_checks(&json["assignments"]["roles"]["verifier"]);
        } else if matches!(event, SwarmEvent::Finished { .. }) {
            assert_local_checks(&json["report"]["assignments"]["roles"]["verifier"]);
        } else {
            continue;
        }
        assert_eq!(serde_json::from_value::<SwarmEvent>(json).unwrap(), *event);
    }

    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(report.rounds_completed, 2);
    assert_eq!(report.last_reviewed_round, Some(2));
    assert_eq!(report.checks.len(), 1);
    assert_eq!(report.checks[0].status, CheckStatus::Passed);
    assert_eq!(backend.review_calls.load(Ordering::Relaxed), 2);
    assert_eq!(backend.verify_calls.load(Ordering::Relaxed), 2);
    assert!(*backend.saw_current_round_check_in_review.lock().unwrap());
    assert!(!*backend.saw_worker_conclusion_in_review.lock().unwrap());
    assert!(report.unresolved_findings.is_empty());
    assert!(events.iter().any(|e| matches!(
        e,
        SwarmEvent::TaskUpdated { task } if task.status == TaskStatus::Reopened
    )));
    assert_eq!(report.usage.total_tokens, 150 + 300 + 210 + 300 + 210);
}

#[tokio::test]
async fn aborted_generic_repair_keeps_historical_review_without_reusing_checks() {
    for cancelled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.rs"),
            "pub fn persist() -> bool { false }\n",
        )
        .unwrap();
        let backend = Arc::new(RepairScenarioBackend {
            repair_abort: Some((tokio::sync::Notify::new(), tokio::sync::Notify::new())),
            ..RepairScenarioBackend::new()
        });
        let mut handle = start_swarm_with_backend(
            base_request(dir.path(), "inert aborted repair"),
            SwarmPreset::Balanced,
            SwarmPreset::Balanced.default_limits(),
            default_assignments("test-model"),
            Arc::clone(&backend) as Arc<dyn SwarmBackend>,
        )
        .unwrap();
        let (entered, release) = backend.repair_abort.as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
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
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), handle.reap())
            .await
            .unwrap()
            .unwrap();
        let snap = handle.snapshot();
        let (report, events) = run_swarm_to_completion(handle).await.unwrap();
        if cancelled {
            assert_eq!(report.outcome, SwarmOutcome::Cancelled);
        } else {
            assert!(matches!(report.outcome, SwarmOutcome::Blocked { .. }));
        }
        assert_eq!(report.rounds_completed, 2);
        assert_eq!(report.last_reviewed_round, Some(1));
        assert!(report.checks.is_empty());
        assert_eq!(report.unresolved_findings, live.findings);
        assert_eq!(snap.checks, report.checks);
        assert_eq!(snap.last_reviewed_round, report.last_reviewed_round);
        assert_eq!(snap.findings, report.unresolved_findings);
        assert_eq!(snap.report.as_ref(), Some(&report));
        assert_eq!(backend.verify_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.review_calls.load(Ordering::Relaxed), 1);
        assert!(events.iter().any(|e| matches!(e, SwarmEvent::CheckCompleted {round:1,check} if check.status == CheckStatus::Failed)));
        assert!(events.iter().any(|e| matches!(e, SwarmEvent::ReviewCompleted {round:1, verdict} if verdict.has_blocking_findings())));
        assert!(events.iter().all(|e| !matches!(
            e,
            SwarmEvent::CheckCompleted { round: 2, .. }
                | SwarmEvent::ReviewCompleted { round: 2, .. }
        )));
        assert!(report
            .board_entries
            .iter()
            .any(|entry| entry.round == 1 && entry.kind == BoardEntryKind::VerificationFailed));
        assert!(report
            .board_entries
            .iter()
            .any(|entry| entry.round == 1 && entry.kind == BoardEntryKind::ReviewFinding));
        let shown = report.render_text();
        assert!(
            shown.contains("Round 2 review: no completed review recorded (last review: round 1)")
        );
        assert!(shown.contains("Unresolved findings (1, last review: round 1)"));
        assert!(shown.contains("Round 2 verification checks: none executed"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["last_reviewed_round"], 1);
        // Older consumers can still read all old fields; old reports loaded into
        // new code cannot acquire a fresh review from absent provenance.
        let mut old = json;
        old.as_object_mut().unwrap().remove("last_reviewed_round");
        let old: super::SwarmReport = serde_json::from_value(old).unwrap();
        assert_eq!(old.last_reviewed_round, None);
        assert!(old.render_text().contains("review round unknown"));
    }
}

struct VoteAloneBackend {
    always_approve: bool,
    check_status: CheckStatus,
    fail_first_check_only: bool,
    empty_checks: bool,
    review_calls: AtomicU32,
    verify_calls: AtomicU32,
}

impl SwarmBackend for VoteAloneBackend {
    fn plan<'a>(
        &'a self,
        _request: &'a str,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            let checks = if self.empty_checks {
                Vec::new()
            } else {
                vec![PlannedCheck {
                    name: "cargo test".to_owned(),
                    command: "cargo test".to_owned(),
                }]
            };
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "plan".to_owned(),
                    tasks: vec![PlannedTask {
                        id: "t1".to_owned(),
                        worker_name: "w1".to_owned(),
                        title: "task".to_owned(),
                        instructions: "do it".to_owned(),
                        context_files: Vec::new(),
                        owned_files: vec!["a.txt".to_owned()],
                    }],
                    checks,
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            std::fs::write(cwd.join("a.txt"), format!("round {}\n", input.round)).unwrap();
            Ok(WorkerOutput {
                summary: format!("round {}", input.round),
                handoff_note: None,
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn review<'a>(
        &'a self,
        _input: ReviewInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            self.review_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved: self.always_approve,
                    summary: "LGTM".to_owned(),
                    findings: Vec::new(),
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            let n = self.verify_calls.fetch_add(1, Ordering::Relaxed) + 1;
            let status = if self.fail_first_check_only {
                if n == 1 {
                    CheckStatus::Failed
                } else {
                    CheckStatus::Passed
                }
            } else {
                self.check_status
            };
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status,
                    exit_code: Some(if status == CheckStatus::Passed { 0 } else { 1 }),
                    output: format!("status={}", status.as_str()),
                    duration_ms: 1,
                },
                usage: CallUsage::default(),
            })
        })
    }
}

#[tokio::test]
async fn failed_blocked_or_missing_checks_override_reviewer_approval() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Failed,
        fail_first_check_only: true,
        empty_checks: false,
        review_calls: AtomicU32::new(0),
        verify_calls: AtomicU32::new(0),
    });
    let handle = start_swarm_with_backend(
        base_request(dir.path(), "check gate"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        backend,
    )
    .unwrap();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();
    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(report.rounds_completed, 2);
    assert!(events.iter().any(|e| matches!(
        e,
        SwarmEvent::TaskUpdated { task } if task.status == TaskStatus::Reopened
    )));

    // Blocked check -> explicitly Blocked, never Verified.
    let dir2 = tempfile::tempdir().unwrap();
    let blocked_backend = Arc::new(VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Blocked,
        fail_first_check_only: false,
        empty_checks: false,
        review_calls: AtomicU32::new(0),
        verify_calls: AtomicU32::new(0),
    });
    let handle2 = start_swarm_with_backend(
        base_request(dir2.path(), "blocked check"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        blocked_backend,
    )
    .unwrap();
    let (report2, events2) = run_swarm_to_completion(handle2).await.unwrap();
    assert!(
        matches!(&report2.outcome, SwarmOutcome::Blocked { reason } if reason.contains("cargo test"))
    );
    assert_eq!(report2.checks[0].status, CheckStatus::Blocked);
    let last_verifier = events2.iter().rev().find_map(|event| {
        let SwarmEvent::WorkerUpdated { worker } = event else {
            return None;
        };
        (worker.role == SwarmRole::Verifier).then_some(worker.state)
    });
    assert_eq!(last_verifier, Some(WorkerState::Blocked));
    assert!(!events2.iter().any(|event| matches!(event,
        SwarmEvent::WorkerUpdated { worker } if worker.role == SwarmRole::Verifier && worker.state == WorkerState::Done
    )));
    assert!(!events2
        .iter()
        .any(|e| matches!(e, SwarmEvent::ReviewCompleted { .. })));

    // Empty checks fail fast after planning without mutating disk.
    let dir3 = tempfile::tempdir().unwrap();
    let empty_backend = Arc::new(VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Passed,
        fail_first_check_only: false,
        empty_checks: true,
        review_calls: AtomicU32::new(0),
        verify_calls: AtomicU32::new(0),
    });
    let handle3 = start_swarm_with_backend(
        base_request(dir3.path(), "no checks"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        empty_backend,
    )
    .unwrap();
    let (report3, _) = run_swarm_to_completion(handle3).await.unwrap();
    assert!(matches!(report3.outcome, SwarmOutcome::Blocked { .. }));
    assert!(!dir3.path().join("a.txt").exists());
}

#[tokio::test]
async fn a_skipped_required_check_preserves_evidence_and_never_calls_the_reviewer() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Skipped,
        fail_first_check_only: false,
        empty_checks: false,
        review_calls: AtomicU32::new(0),
        verify_calls: AtomicU32::new(0),
    });
    let handle = start_swarm_with_backend(
        base_request(dir.path(), "a required check was skipped"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("fixture"),
        Arc::clone(&backend) as Arc<dyn SwarmBackend>,
    )
    .unwrap();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();
    assert!(
        matches!(report.outcome, SwarmOutcome::Blocked { ref reason } if reason.contains("'cargo test' skipped"))
    );
    assert_eq!(report.checks.len(), 1);
    assert_eq!(report.checks[0].status, CheckStatus::Skipped);
    assert_eq!(backend.verify_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.review_calls.load(Ordering::Relaxed), 0);
    assert!(report
        .board_entries
        .iter()
        .any(|e| e.kind == BoardEntryKind::VerificationBlocked && e.summary.contains("(skipped)")));
    assert!(events.iter().any(|e| matches!(e, SwarmEvent::WorkerUpdated {worker} if worker.role == SwarmRole::Verifier && worker.state == WorkerState::Blocked)));
    assert!(!events.iter().any(|e| matches!(e, SwarmEvent::WorkerUpdated {worker} if worker.role == SwarmRole::Verifier && worker.state == WorkerState::Done)));
    assert!(!events
        .iter()
        .any(|e| matches!(e, SwarmEvent::ReviewCompleted { .. })));
}

// No model, shell, or writes. Each actual worker entry tells the test which
// task arrived and waits for an explicit release, never a timing assumption.
#[derive(Debug)]
enum FixtureExit {
    Return,
    Panic,
    Error(BackendError),
    HoldCleanup {
        armed: tokio::sync::oneshot::Sender<()>,
        draining: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

struct HeldAnalysisBackend {
    overlap: bool,
    tasks: usize,
    started:
        tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<FixtureExit>)>,
}

impl SwarmBackend for HeldAnalysisBackend {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            let tasks = ["alpha", "beta", "gamma"]
                .into_iter()
                .take(self.tasks)
                .map(|name| PlannedTask {
                    id: name.into(),
                    worker_name: name.into(),
                    title: name.into(),
                    instructions: "inspect".into(),
                    context_files: vec![],
                    owned_files: vec![if self.overlap { "shared" } else { name }.into()],
                })
                .collect();
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "inspect".into(),
                    tasks,
                    checks: vec![PlannedCheck {
                        name: "inert".into(),
                        command: "check fixture".into(),
                    }],
                },
                usage: CallUsage::default(),
            })
        })
    }
    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        _: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            let (release, wait) = tokio::sync::oneshot::channel();
            self.started
                .send((input.task.worker_name, release))
                .unwrap();
            tokio::select! {
                () = cancel.cancelled() => Err(BackendError::Cancelled.into()),
                res = wait => match res.unwrap() {
                    FixtureExit::Return => Ok(WorkerOutput { summary: "Analysis only; no file changed".into(), ..WorkerOutput::default() }),
                    FixtureExit::Panic => panic!("inert synthetic worker panic"),
                    FixtureExit::Error(kind) => Err(kind.into()),
                    FixtureExit::HoldCleanup { armed, draining, release } => {
                        armed.send(()).unwrap();
                        cancel.cancelled().await;
                        draining.send(()).unwrap();
                        release.await.unwrap();
                        Err(BackendError::Cancelled.into())
                    }
                }
            }
        })
    }
    fn review<'a>(
        &'a self,
        _: ReviewInput,
        _: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async {
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved: true,
                    summary: "fixture unchanged".into(),
                    findings: vec![],
                },
                usage: CallUsage::default(),
            })
        })
    }
    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        _: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status: CheckStatus::Passed,
                    exit_code: Some(0),
                    output: "fixture unchanged".into(),
                    duration_ms: 0,
                },
                usage: CallUsage::default(),
            })
        })
    }
}

async fn observe_held_worker(agents: usize, overlap: bool, stop: bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let mut handle = start_swarm_with_backend(base_request(dir.path(), "inspect"), SwarmPreset::Eco,
            PresetLimits { max_agents: agents, max_rounds: 1, token_budget: 1_000 }, default_assignments("offline"),
            Arc::new(HeldAnalysisBackend { overlap, tasks: 2, started: tx })).unwrap();
        let (first, release) = entered.recv().await.unwrap();
        let other = if first == "alpha" { "beta" } else { "alpha" };
        if overlap {
            loop {
                if matches!(handle.events.recv().await.unwrap(), SwarmEvent::WriteConflictSerialized { waiting_worker, .. } if waiting_worker == other) { break; }
            }
        }
        let snap = handle.snapshot();
        assert_eq!(snap.tasks.iter().find(|t| t.assigned_to == first).unwrap().status, TaskStatus::Running);
        assert_eq!(snap.tasks.iter().find(|t| t.assigned_to == other).unwrap().status, TaskStatus::Pending);
        assert_eq!(snap.roster.iter().find(|w| w.name == first).unwrap().state, WorkerState::Working);
        assert_eq!(snap.roster.iter().find(|w| w.name == other).unwrap().state, WorkerState::Waiting);
        if stop {
            handle.stop();
            let (report, events) = run_swarm_to_completion(handle).await.unwrap();
            assert_eq!(report.outcome, SwarmOutcome::Cancelled);
            assert!(!events.iter().any(|evt| matches!(evt, SwarmEvent::TaskUpdated { task } if task.assigned_to == other && task.status == TaskStatus::Running)));
            assert!(entered.try_recv().is_err());
            drop(release);
        } else {
            release.send(FixtureExit::Return).unwrap();
            let (second, release_second) = entered.recv().await.unwrap();
            assert_eq!(second, other);
            let snap = handle.snapshot();
            assert_eq!(snap.tasks.iter().find(|t| t.assigned_to == first).unwrap().status, TaskStatus::Completed);
            assert_eq!(snap.tasks.iter().find(|t| t.assigned_to == second).unwrap().status, TaskStatus::Running);
            release_second.send(FixtureExit::Return).unwrap();
            let (report, _) = run_swarm_to_completion(handle).await.unwrap();
            assert_eq!(report.outcome, SwarmOutcome::Verified);
            assert!(report.board_entries.iter().all(|entry| entry.kind != BoardEntryKind::PatchApplied));
            assert_eq!(report.board_entries.iter().filter(|entry| entry.kind == BoardEntryKind::TaskCompleted).count(), 2);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }).await.expect("worker gate failed to progress");
}

#[tokio::test]
async fn panicking_worker_gets_its_own_blocked_terminal_state_and_other_worker_is_cancelled() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let mut handle = start_swarm_with_backend(base_request(dir.path(), "inert panic fixture"), SwarmPreset::Eco,
            PresetLimits { max_agents: 1, max_rounds: 1, token_budget: 1_000 }, default_assignments("fixture"),
            Arc::new(HeldAnalysisBackend { overlap: false, tasks: 3, started: tx })).unwrap();
        let (finished_worker, first) = entered.recv().await.unwrap();
        first.send(FixtureExit::Return).unwrap();
        let (failed_worker, second) = entered.recv().await.unwrap();
        let prior = handle.snapshot();
        assert!(prior.active);
        assert_eq!(prior.tasks.iter().find(|t| t.assigned_to == finished_worker).unwrap().status, TaskStatus::Completed);
        assert_eq!(prior.tasks.iter().find(|t| t.assigned_to == failed_worker).unwrap().status, TaskStatus::Running);
        second.send(FixtureExit::Panic).unwrap();
        handle.reap().await.unwrap();
        let snap = handle.snapshot();
        assert!(!snap.active);
        assert!(matches!(snap.outcome, Some(SwarmOutcome::Blocked {ref reason}) if reason.contains("panicked")));
        assert_eq!(snap.tasks.len(), 3);
        for task in &snap.tasks {
            let worker = snap.roster.iter().find(|w| w.name == task.assigned_to).unwrap();
            if task.assigned_to == failed_worker {
                assert_eq!(task.status, TaskStatus::Blocked);
                assert_eq!(worker.state, WorkerState::Blocked);
            } else if task.assigned_to == finished_worker {
                assert_eq!(task, prior.tasks.iter().find(|t| t.assigned_to == finished_worker).unwrap());
                assert_eq!(worker.state, WorkerState::Done);
            } else {
                assert_eq!(task.status, TaskStatus::Cancelled);
                assert_eq!(worker.state, WorkerState::Cancelled);
            }
        }
        let (report, events) = run_swarm_to_completion(handle).await.unwrap();
        assert_eq!(report.tasks, snap.tasks);
        assert!(events.iter().any(|e| matches!(e, SwarmEvent::TaskUpdated {task} if task.assigned_to == failed_worker && task.status == TaskStatus::Blocked)));
        assert!(!events.iter().any(|e| matches!(e, SwarmEvent::ReviewCompleted {..})));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }).await.expect("worker pool must reap a panic and its peer");
}

#[tokio::test]
async fn cancelled_phase_preserves_accepted_parallel_failure_while_peer_drains() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for blocked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = start_swarm_with_backend(
                base_request(dir.path(), "inert peer cleanup"),
                SwarmPreset::Eco,
                PresetLimits {
                    max_agents: 2,
                    max_rounds: 1,
                    token_budget: 100,
                },
                default_assignments("fixture"),
                Arc::new(HeldAnalysisBackend {
                    overlap: false,
                    tasks: 2,
                    started: tx,
                }),
            )
            .unwrap();
            let (failed, complete) = entered.recv().await.unwrap();
            let (peer, hold) = entered.recv().await.unwrap();
            let (armed, wait_armed) = tokio::sync::oneshot::channel();
            let (draining, wait_draining) = tokio::sync::oneshot::channel();
            let (release, wait_release) = tokio::sync::oneshot::channel();
            hold.send(FixtureExit::HoldCleanup {
                armed,
                draining,
                release: wait_release,
            })
            .unwrap();
            wait_armed.await.unwrap();
            let reason = "worker failed before the user stopped the run";
            let error = if blocked {
                BackendError::Blocked(reason.into())
            } else {
                BackendError::Failed(reason.into())
            };
            complete.send(FixtureExit::Error(error)).unwrap();
            // The peer can begin draining only because the coordinator has
            // accepted the *other* worker's failure and cancelled this round.
            wait_draining.await.unwrap();
            assert!(!handle.cancel_token().is_cancelled());
            let before = handle.snapshot();
            let accepted = before
                .tasks
                .iter()
                .find(|t| t.assigned_to == failed)
                .unwrap();
            let expected = if blocked {
                TaskStatus::Blocked
            } else {
                TaskStatus::Failed
            };
            assert_eq!(accepted.status, expected);
            let accepted_reason = fixture_task_error_reason(reason, blocked);
            assert_eq!(accepted.reason.as_deref(), Some(accepted_reason.as_str()));
            handle.stop();
            release.send(()).unwrap();
            handle.reap().await.unwrap();
            let after = handle.snapshot();
            assert_eq!(after.outcome, Some(SwarmOutcome::Cancelled));
            assert!(!after.active);
            assert!(after.tasks.contains(accepted));
            let old_role = before.roster.iter().find(|w| w.name == failed).unwrap();
            assert!(after.roster.contains(old_role));
            assert_eq!(
                after
                    .tasks
                    .iter()
                    .find(|t| t.assigned_to == peer)
                    .unwrap()
                    .status,
                TaskStatus::Cancelled
            );
            let (report, events) = run_swarm_to_completion(handle).await.unwrap();
            assert_eq!(report.tasks, after.tasks);
            let last_failed_task = events.iter().rev().find_map(|event| {
                let SwarmEvent::TaskUpdated { task } = event else {
                    return None;
                };
                (task.assigned_to == failed).then_some(task)
            });
            assert_eq!(last_failed_task, Some(accepted));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    })
    .await
    .expect("accepted failure and held peer cleanup must terminate");
}

#[tokio::test]
async fn single_slot_reports_only_the_admitted_worker_and_no_fabricated_patch() {
    observe_held_worker(1, false, false).await;
}

#[tokio::test]
async fn conflicting_file_lease_keeps_other_worker_queued() {
    observe_held_worker(2, true, false).await;
}

#[tokio::test]
async fn cancellation_never_promotes_a_queued_worker() {
    observe_held_worker(1, false, true).await;
}

struct ConflictingWritesBackend {
    second_saw_first_in_scoped_context: Mutex<bool>,
}

impl SwarmBackend for ConflictingWritesBackend {
    fn plan<'a>(
        &'a self,
        _request: &'a str,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "two workers touch shared.txt".to_owned(),
                    tasks: vec![
                        PlannedTask {
                            id: "dup".to_owned(),
                            worker_name: "dup_worker".to_owned(),
                            title: "Append first".to_owned(),
                            instructions: "append first".to_owned(),
                            context_files: vec!["shared.txt".to_owned()],
                            owned_files: vec!["shared.txt".to_owned()],
                        },
                        // Intentionally duplicate id & worker_name to verify deduplication.
                        PlannedTask {
                            id: "dup".to_owned(),
                            worker_name: "dup_worker".to_owned(),
                            title: "Append second".to_owned(),
                            instructions: "append second".to_owned(),
                            context_files: vec!["shared.txt".to_owned()],
                            owned_files: vec!["shared.txt".to_owned()],
                        },
                    ],
                    checks: vec![PlannedCheck {
                        name: "both".to_owned(),
                        command: "verify both".to_owned(),
                    }],
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            use std::fmt::Write as _;
            // Serialized second worker must receive fresh scoped context containing first worker's edit.
            if input.scoped_files_context.contains("dup_worker") {
                *self.second_saw_first_in_scoped_context.lock().unwrap() = true;
            }
            let path = cwd.join("shared.txt");
            let mut body = std::fs::read_to_string(&path).unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = writeln!(body, "{}", input.task.worker_name);
            std::fs::write(&path, body).unwrap();
            Ok(WorkerOutput {
                summary: format!("appended {}", input.task.worker_name),
                handoff_note: None,
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn review<'a>(
        &'a self,
        _input: ReviewInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async {
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved: true,
                    summary: "clean".to_owned(),
                    findings: Vec::new(),
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            let body = std::fs::read_to_string(cwd.join("shared.txt")).unwrap_or_default();
            let ok = body.contains("user-edit")
                && body.contains("dup_worker\n")
                && body.contains("dup_worker_2\n");
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status: if ok {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    },
                    exit_code: Some(if ok { 0 } else { 1 }),
                    output: body,
                    duration_ms: 1,
                },
                usage: CallUsage::default(),
            })
        })
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "covers serialization, context refresh, sibling parallelism, and glob/wildcard escalation"
)]
async fn conflicting_writes_serialize_refresh_context_dedup_workers_and_preserve_user_edits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shared.txt"), "user-edit\n").unwrap();
    std::fs::write(dir.path().join("untouched.txt"), "keep-me\n").unwrap();

    let backend = Arc::new(ConflictingWritesBackend {
        second_saw_first_in_scoped_context: Mutex::new(false),
    });
    let handle = start_swarm_with_backend(
        base_request(dir.path(), "concurrent edits"),
        SwarmPreset::Balanced,
        PresetLimits {
            max_agents: 2,
            max_rounds: 2,
            token_budget: 10_000,
        },
        default_assignments("m"),
        Arc::clone(&backend) as Arc<dyn SwarmBackend>,
    )
    .unwrap();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();

    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert!(events.iter().any(
        |e| matches!(e, SwarmEvent::WriteConflictSerialized { file, .. } if file == "shared.txt")
    ));
    assert!(
        *backend.second_saw_first_in_scoped_context.lock().unwrap(),
        "second serialized worker must see fresh scoped_files_context written by first worker"
    );
    assert_eq!(report.tasks.len(), 2);
    assert_ne!(report.tasks[0].id, report.tasks[1].id);
    assert_ne!(report.tasks[0].assigned_to, report.tasks[1].assigned_to);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("untouched.txt")).unwrap(),
        "keep-me\n"
    );

    // Disjoint sibling files under the same directory acquire concurrently without contention.
    let coord = WriteCoordinator::new(dir.path().to_path_buf());
    let cancel = CancellationToken::new();
    let mut sibling_contentions = 0usize;
    let lease_a = coord
        .acquire("w_a", &["src/a.rs".to_owned()], &cancel, |_| {
            sibling_contentions += 1;
        })
        .await
        .unwrap();
    let lease_b = coord
        .acquire("w_b", &["src/b.rs".to_owned()], &cancel, |_| {
            sibling_contentions += 1;
        })
        .await
        .unwrap();
    assert_eq!(
        sibling_contentions, 0,
        "disjoint sibling files under src/ must run in parallel without contention"
    );

    // Ancestor directory lock ("src") still serializes against descendant ("src/a.rs").
    let dir_contended = Arc::new(Mutex::new(false));
    let dir_flag = Arc::clone(&dir_contended);
    let coord_dir = coord.clone();
    let cancel_dir = cancel.clone();
    let dir_waiter = tokio::spawn(async move {
        let _dir_lease = coord_dir
            .acquire("w_dir", &["src".to_owned()], &cancel_dir, |_| {
                *dir_flag.lock().unwrap() = true;
            })
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        *dir_contended.lock().unwrap(),
        "directory lock src must wait on active child src/a.rs"
    );
    drop(lease_a);
    drop(lease_b);
    dir_waiter.await.unwrap();

    // Directory-scoped glob ("src/*.rs") serializes against "src/lib.rs".
    let lease_lib = coord
        .acquire("w_lib", &["src/lib.rs".to_owned()], &cancel, |_| {})
        .await
        .unwrap();
    let glob_contended = Arc::new(Mutex::new(false));
    let glob_flag = Arc::clone(&glob_contended);
    let coord_glob = coord.clone();
    let cancel_glob = cancel.clone();
    let glob_waiter = tokio::spawn(async move {
        let _glob_lease = coord_glob
            .acquire("w_glob", &["src/*.rs".to_owned()], &cancel_glob, |_| {
                *glob_flag.lock().unwrap() = true;
            })
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        *glob_contended.lock().unwrap(),
        "directory-scoped glob src/*.rs must wait on active src/lib.rs"
    );
    drop(lease_lib);
    glob_waiter.await.unwrap();

    // Wildcard "*" / "." write lease serializes against named file locks too.
    let lease_named = coord
        .acquire("w_named", &["src/lib.rs".to_owned()], &cancel, |_| {})
        .await
        .unwrap();
    let contended = Arc::new(Mutex::new(false));
    let contended_flag = Arc::clone(&contended);
    let coord_w = coord.clone();
    let cancel_w = cancel.clone();
    let waiter = tokio::spawn(async move {
        let _wild = coord_w
            .acquire("w_wild", &[".".to_owned()], &cancel_w, |_| {
                *contended_flag.lock().unwrap() = true;
            })
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        *contended.lock().unwrap(),
        "root/wildcard write must wait on named lock"
    );
    drop(lease_named);
    waiter.await.unwrap();
}

#[cfg(unix)]
#[test]
fn workspace_snapshot_and_scoped_context_reject_symlinks_and_enforce_policy() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOP_SECRET_VALUE").unwrap();

    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("ok.txt"), "safe").unwrap();
    symlink(&secret, ws.path().join("link.txt")).unwrap();

    let policy = Policy::read_only([ws.path().to_path_buf()]);
    let snap = WorkspaceSnapshot::capture(ws.path(), &policy);
    let ctx =
        snap.read_scoped_context(&["link.txt".to_owned(), "ok.txt".to_owned()], 4096, &policy);
    assert!(!ctx.contains("TOP_SECRET_VALUE"));
    assert!(ctx.contains("safe"));

    // Policy::strict() blocks reading even workspace files.
    let strict_ctx = snap.read_scoped_context(&["ok.txt".to_owned()], 4096, &Policy::strict());
    assert!(strict_ctx.is_empty());
}

enum ControlMode {
    NoProgress,
    SlowForCancel,
    HeavyTokens,
    QuotaExhausted,
    RecursiveAttempt,
}

struct ControlBackend(ControlMode);

impl SwarmBackend for ControlBackend {
    fn plan<'a>(
        &'a self,
        _request: &'a str,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "control".to_owned(),
                    tasks: vec![PlannedTask {
                        id: "t1".to_owned(),
                        worker_name: "w1".to_owned(),
                        title: "work".to_owned(),
                        instructions: "work".to_owned(),
                        context_files: Vec::new(),
                        owned_files: vec!["x.txt".to_owned()],
                    }],
                    checks: vec![PlannedCheck {
                        name: "test".to_owned(),
                        command: "test".to_owned(),
                    }],
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        _input: WorkerInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            match self.0 {
                ControlMode::NoProgress => {
                    std::fs::write(cwd.join("x.txt"), "same-broken-content\n").unwrap();
                    Ok(WorkerOutput {
                        summary: "unchanged".to_owned(),
                        handoff_note: None,
                        usage: CallUsage {
                            input_tokens: 10,
                            output_tokens: 10,
                            cached_input_tokens: 0,
                            ..Default::default()
                        },
                    })
                }
                ControlMode::SlowForCancel => {
                    tokio::select! {
                        () = cancel.cancelled() => Err(StepError::from(BackendError::Cancelled)),
                        () = tokio::time::sleep(Duration::from_secs(10)) => Ok(WorkerOutput::default()),
                    }
                }
                ControlMode::HeavyTokens => Ok(WorkerOutput {
                    summary: "heavy".to_owned(),
                    handoff_note: None,
                    usage: CallUsage {
                        input_tokens: 500,
                        output_tokens: 500,
                        cached_input_tokens: 0,
                        ..Default::default()
                    },
                }),
                ControlMode::QuotaExhausted => Err(StepError::new(
                    BackendError::Paused(PauseReason::QuotaExhausted {
                        role: SwarmRole::Worker,
                        provider_id: "cheap".to_owned(),
                        detail: "429 exceeded your current quota".to_owned(),
                        resets_at: Some("2026-12-21T00:00:00Z".to_owned()),
                    }),
                    CallUsage {
                        input_tokens: 42,
                        output_tokens: 8,
                        cached_input_tokens: 0,
                        ..Default::default()
                    },
                )),
                ControlMode::RecursiveAttempt => {
                    let nested = start_swarm_with_backend(
                        base_request(cwd, "nested"),
                        SwarmPreset::Eco,
                        SwarmPreset::Eco.default_limits(),
                        default_assignments("m"),
                        Arc::new(Self(ControlMode::NoProgress)),
                    );
                    assert!(
                        nested.is_err(),
                        "recursive swarm inside a worker must be rejected"
                    );
                    Err(StepError::from(BackendError::Blocked(
                        "recursive swarm refused".to_owned(),
                    )))
                }
            }
        })
    }

    fn review<'a>(
        &'a self,
        _input: ReviewInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async {
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved: false,
                    summary: "still broken".to_owned(),
                    findings: vec![ReviewFinding {
                        id: "f1".to_owned(),
                        severity: FindingSeverity::Blocking,
                        file: Some("x.txt".to_owned()),
                        summary: "still broken".to_owned(),
                        suggestion: None,
                    }],
                },
                usage: CallUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status: CheckStatus::Failed,
                    exit_code: Some(1),
                    output: "failed".to_owned(),
                    duration_ms: 1,
                },
                usage: CallUsage::default(),
            })
        })
    }
}

#[tokio::test]
async fn no_progress_cancellation_budget_quota_and_recursion_guards() {
    let dir = tempfile::tempdir().unwrap();

    // 1. No progress stops early on repeated identical failure before max_rounds=5.
    let h = start_swarm_with_backend(
        base_request(dir.path(), "stuck"),
        SwarmPreset::Deep,
        SwarmPreset::Deep.default_limits(),
        default_assignments("m"),
        Arc::new(ControlBackend(ControlMode::NoProgress)),
    )
    .unwrap();
    let (r, _) = run_swarm_to_completion(h).await.unwrap();
    assert!(matches!(
        r.outcome,
        SwarmOutcome::NoProgress {
            consecutive_failures: 2,
            ..
        }
    ));
    assert_eq!(r.rounds_completed, 2);

    // 2. Cooperative cancellation via handle.stop().
    let h_cancel = start_swarm_with_backend(
        base_request(dir.path(), "cancel me"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        Arc::new(ControlBackend(ControlMode::SlowForCancel)),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    h_cancel.stop();
    let (r_cancel, _) = run_swarm_to_completion(h_cancel).await.unwrap();
    assert_eq!(r_cancel.outcome, SwarmOutcome::Cancelled);

    // 3. Budget exhaustion keeps used_tokens consistent with report.usage.total_tokens.
    let h_budget = start_swarm_with_backend(
        base_request(dir.path(), "budget"),
        SwarmPreset::Eco,
        PresetLimits {
            max_agents: 1,
            max_rounds: 3,
            token_budget: 200,
        },
        default_assignments("m"),
        Arc::new(ControlBackend(ControlMode::HeavyTokens)),
    )
    .unwrap();
    let (r_budget, _) = run_swarm_to_completion(h_budget).await.unwrap();
    assert!(matches!(
        r_budget.outcome,
        SwarmOutcome::BudgetExhausted { used_tokens, .. } if used_tokens == r_budget.usage.total_tokens
    ));

    // 4. Quota exhaustion pauses without paid fallback AND preserves pre-failure token spend.
    let h_quota = start_swarm_with_backend(
        base_request(dir.path(), "quota"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        Arc::new(ControlBackend(ControlMode::QuotaExhausted)),
    )
    .unwrap();
    let (r_quota, events_quota) = run_swarm_to_completion(h_quota).await.unwrap();
    assert!(matches!(
        r_quota.outcome,
        SwarmOutcome::Paused {
            reason: PauseReason::QuotaExhausted { .. }
        }
    ));
    assert_eq!(r_quota.usage.total_tokens, 20 + 50);
    assert!(events_quota
        .iter()
        .any(|e| matches!(e, SwarmEvent::Paused { .. })));

    // 5. Recursive swarm prevented inside a swarm worker.
    let h_rec = start_swarm_with_backend(
        base_request(dir.path(), "recursive"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        default_assignments("m"),
        Arc::new(ControlBackend(ControlMode::RecursiveAttempt)),
    )
    .unwrap();
    let (r_rec, _) = run_swarm_to_completion(h_rec).await.unwrap();
    assert!(matches!(
        r_rec.outcome,
        SwarmOutcome::Blocked { ref reason } if reason == "recursive swarm refused"
    ));
}

#[test]
fn every_preset_roundtrips_while_explicit_flags_win() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut config = SwarmUserConfig::default();
    for (index, preset) in SwarmPreset::ALL.into_iter().enumerate() {
        config
            .set_preset_limits(
                preset,
                PresetLimits {
                    max_agents: index + 1,
                    max_rounds: 5,
                    token_budget: 50_000 + index as u64,
                },
            )
            .unwrap();
    }
    config.save(&path).unwrap();
    let loaded = SwarmUserConfig::load(&path).unwrap();
    assert_eq!(config, loaded);

    for (index, preset) in SwarmPreset::ALL.into_iter().enumerate() {
        let input = format!(
            "--preset {} --rounds 7 --budget 20000 fixture task",
            preset.as_str()
        );
        let SwarmSlashAction::Run { overrides, .. } = parse_swarm_slash_args(&input).unwrap()
        else {
            panic!("expected run intent");
        };
        let (selected, limits) = resolve_limits(&loaded, &overrides).unwrap();
        assert_eq!(selected, preset);
        assert_eq!(limits.max_agents, index + 1);
        assert_eq!(limits.max_rounds, 7);
        assert_eq!(limits.token_budget, 20_000);
    }
}

#[test]
fn slash_quoted_run_options_leave_the_task_verbatim() {
    let task = "fix user's  JSON: {\"two words\": \"don't trim\"}\n  keep --rounds '9'  ";
    let input = format!(
        r#"--agents "2" --rounds '3' --budget "4096" --preset 'eco' --worker-model "fixture/code" {task}"#
    );
    let SwarmSlashAction::Run { prompt, overrides } = parse_swarm_slash_args(&input).unwrap()
    else {
        panic!("expected a task");
    };
    assert_eq!(prompt, task);
    assert_eq!(overrides.max_agents, Some(2));
    assert_eq!(overrides.max_rounds, Some(3));
    assert_eq!(overrides.token_budget, Some(4096));
    assert_eq!(overrides.preset, Some(SwarmPreset::Eco));
    assert_eq!(
        overrides.role_models.worker.as_deref(),
        Some("fixture/code")
    );

    let literal = r#"--agents "not a number"  is part of the task's example"#;
    assert_eq!(
        parse_swarm_slash_args(&format!("-- {literal}")).unwrap(),
        SwarmSlashAction::Run {
            prompt: literal.to_owned(),
            overrides: SwarmRunOverrides::default(),
        }
    );
}

#[test]
fn slash_quoted_role_and_preset_controls_do_not_rewrite_prose() {
    assert_eq!(
        parse_swarm_slash_args(r#"roles 'worker' "fixture/code""#).unwrap(),
        SwarmSlashAction::RoleSet {
            role: SwarmRole::Worker,
            model: Some("fixture/code".to_owned()),
        }
    );
    assert_eq!(
        parse_swarm_slash_args("role reviewer 'inherit'").unwrap(),
        SwarmSlashAction::RoleSet {
            role: SwarmRole::Reviewer,
            model: None
        }
    );
    assert_eq!(
        parse_swarm_slash_args(r#"preset 'deep' --rounds "4" --agents '2'"#).unwrap(),
        SwarmSlashAction::PresetEdit {
            preset: SwarmPreset::Deep,
            max_agents: Some(2),
            max_rounds: Some(4),
            token_budget: None,
        }
    );
    assert_eq!(
        parse_swarm_slash_args(r#"presets "balanced""#).unwrap(),
        SwarmSlashAction::PresetSelect {
            preset: SwarmPreset::Balanced
        }
    );
    for task in [
        "role based auth isn't working",
        "role worker handles the user's request",
        "role worker input/output formats have changed",
        "role user's description needs updating",
        r#"preset "display text" has  two spaces"#,
        "preset buttons don't select a model",
    ] {
        assert!(matches!(parse_swarm_slash_args(task).unwrap(),
            SwarmSlashAction::Run { prompt, .. } if prompt == task));
    }
}

#[test]
fn slash_rejects_malformed_control_operands_without_echoing_them() {
    for input in [
        r#"--agents "PRIVATE_VALUE 2"#,
        "--worker-model 'PRIVATE_VALUE two words",
        r#"role worker "PRIVATE_VALUE two words"#,
        r#"role worker "PRIVATE_VALUE"suffix"#,
        r#"role worker "PRIVATE_VALUE" extra"#,
        r#"role worker" PRIVATE_VALUE"#,
        r#"role worker PRIVATE_VALUE' extra"#,
        r#"preset eco' --agents PRIVATE_VALUE"#,
        r#"presets 'PRIVATE_VALUE"#,
        r#"preset eco --budget 'PRIVATE_VALUE" task"#,
        r#"--project-file "PRIVATE_VALUE task"#,
        r#"--preset "PRIVATE_VALUE" task"#,
    ] {
        let err = parse_swarm_slash_args(input).unwrap_err();
        assert!(!format!("{err:#}").contains("PRIVATE_VALUE"));
    }
}

#[test]
fn slash_quoted_project_operands_keep_native_manifest_out_of_the_task() {
    // Pure intake only: no filesystem, native execution, or provider request.
    let spec = serde_json::json!({
        "program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
        "argv":["-f","/work/rules.awk"],"cwd":"/work","inputs":["rules.awk"],
        "runtime":[],"cases":[{"stdin":"two words","expected_stdout":"PRIVATE_CASE"}],
        "timeout_ms":750
    });
    let input = format!(
        r#"--project-file "rules.awk" --check-native 'rules.awk' {spec:#} --budget '731' fix user's  rule"#
    );
    let SwarmSlashAction::ProjectRun {
        prompt,
        overrides,
        selection,
    } = parse_swarm_slash_args(&input).unwrap()
    else {
        panic!("expected private project scope");
    };
    assert_eq!(prompt, "fix user's  rule");
    assert_eq!(overrides.token_budget, Some(731));
    assert_eq!(selection.files(), &["rules.awk"]);
    let checks = selection.builtin_checks();
    assert_eq!(checks.len(), 1);
    assert!(!checks[0].planned().command.contains("PRIVATE_CASE"));
    let err =
        parse_swarm_slash_args(&format!("-- explain --check-native rules.awk {spec}")).unwrap_err();
    assert!(!format!("{err:#}").contains("PRIVATE_CASE"));
    // Operand quoting doesn't widen the project filename allowlist.
    assert!(parse_swarm_slash_args(r#"--project-file "two words.awk" document this"#).is_err());
}

#[test]
fn slash_private_native_control_respects_quoted_file_boundaries() {
    let spec = r#"{"sample":"PRIVATE_CASE"}"#;
    for input in [
        format!(r#"document --check-native "two words.awk" {spec}"#),
        format!("-- document --check-native='two words.awk' ' {spec}'"),
        format!("document --check-native {spec}"),
        r#"document --check-native "two words PRIVATE_CASE"#.to_owned(),
    ] {
        let err = parse_swarm_slash_args(&input).unwrap_err();
        assert!(!format!("{err:#}").contains("PRIVATE_CASE"));
    }
    for task in [
        "document --check-native",
        "explain --check-native in the user's guide",
        r#"document --check-native "two words.awk" in the guide"#,
    ] {
        assert!(matches!(parse_swarm_slash_args(task).unwrap(),
            SwarmSlashAction::Run { prompt, .. } if prompt == task));
    }
}

#[test]
fn slash_malformed_private_native_controls_are_denied_without_echo() {
    // Pure, redacted intake; malformed FILE/control text isn't a task.
    let marker = r#"{"sample":"PRIVATE_PLACEHOLDER"}"#;
    for input in [
        format!(r#"document --check-native example" path" {marker}"#),
        format!("document --check-native=example' path' {marker}"),
        format!(r#"-- document --check-native example "path" {marker}"#),
        format!(r#"document --check-native example{marker}"#),
    ] {
        let error = parse_swarm_slash_args(&input).unwrap_err();
        assert!(!format!("{error:#}").contains("PRIVATE_PLACEHOLDER"));
    }
    for task in [
        "document --check-native user's option",
        "explain --check-native in the user's guide",
        r#"document --check-native "example path" in the guide"#,
        r#"explain --check-native with "example text""#,
        r#"describe --check-native in the guide and JSON notation like {"example":1}"#,
    ] {
        assert!(matches!(parse_swarm_slash_args(task).unwrap(),
            SwarmSlashAction::Run { prompt, .. } if prompt == task));
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "keeps preset, routing, guard, parser, and cost checks together"
)]
fn role_routing_presets_overrides_cross_provider_guard_and_cost_accounting() {
    let providers: Vec<Provider> = serde_json::from_value(serde_json::json!([
        { "id": "cheap", "base_url": "http://127.0.0.1:1", "reasoning_efforts": [] },
        { "id": "strong", "base_url": "http://127.0.0.1:2", "reasoning_efforts": [] }
    ]))
    .unwrap();

    // Editable presets + persistence preserving sibling sections.
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "[runtime.context]\nauto_compact_tokens = 1000\n").unwrap();
    let mut cfg = SwarmUserConfig::default();
    cfg.set_preset_limits(
        SwarmPreset::Eco,
        PresetLimits {
            max_agents: 1,
            max_rounds: 2,
            token_budget: 25_000,
        },
    )
    .unwrap();
    cfg.roles
        .set(SwarmRole::Reviewer, Some("strong/pro".to_owned()));
    cfg.pricing.insert(
        "cheap/mini".to_owned(),
        ModelPricing {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cached_input_usd_per_million: Some(0.5),
        },
    );
    cfg.save(&cfg_path).unwrap();
    let loaded = SwarmUserConfig::load(&cfg_path).unwrap();
    assert_eq!(loaded.limits_for(SwarmPreset::Eco).token_budget, 25_000);
    assert!(std::fs::read_to_string(&cfg_path)
        .unwrap()
        .contains("auto_compact_tokens = 1000"));

    // Explicit limits take precedence over presets.
    let overrides = SwarmRunOverrides {
        preset: Some(SwarmPreset::Eco),
        max_agents: Some(4),
        max_rounds: None,
        token_budget: Some(99_000),
        ..SwarmRunOverrides::default()
    };
    let (preset, lim) = resolve_limits(&loaded, &overrides).unwrap();
    assert_eq!(preset, SwarmPreset::Eco);
    assert_eq!(lim.max_agents, 4);
    assert_eq!(lim.max_rounds, 2);
    assert_eq!(lim.token_budget, 99_000);

    // Cross-provider requires explicit consent.
    let err = resolve_role_assignments_with_providers(
        &providers,
        &providers[0],
        "cheap/mini",
        None,
        &loaded,
        &SwarmRunOverrides::default(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        PauseReason::CrossProviderNotConfigured {
            role: SwarmRole::Reviewer,
            ..
        }
    ));

    // Even in single-provider setups, an unconfigured built-in prefix (openrouter/...)
    // must pause instead of silently routing to the default provider.
    let mut single_override = SwarmRunOverrides::default();
    single_override
        .role_models
        .set(SwarmRole::Reviewer, Some("openrouter/claude".to_owned()));
    let err_single = resolve_role_assignments_with_providers(
        &providers[..1],
        &providers[0],
        "mini",
        None,
        &SwarmUserConfig::default(),
        &single_override,
    )
    .unwrap_err();
    assert!(matches!(err_single, PauseReason::MissingProvider { .. }));

    // Parsed run intent and legacy global consent cannot authorize a destination.
    let SwarmSlashAction::Run {
        overrides: legacy_overrides,
        ..
    } = parse_swarm_slash_args("--allow-cross-provider fixture task").unwrap()
    else {
        panic!("expected run intent");
    };
    let mut legacy_cfg = loaded.clone();
    legacy_cfg.allow_cross_provider_context = true;
    legacy_cfg.save(&cfg_path).unwrap();
    assert!(matches!(
        resolve_role_assignments_with_providers(
            &providers,
            &providers[0],
            "cheap/mini",
            Some("medium"),
            &SwarmUserConfig::load(&cfg_path).unwrap(),
            &legacy_overrides,
        ),
        Err(PauseReason::CrossProviderNotConfigured { .. })
    ));

    let mut allowed = loaded.clone();
    allowed.allowed_providers.insert("strong".to_owned());
    allowed.save(&cfg_path).unwrap();
    let resolved = resolve_role_assignments_with_providers(
        &providers,
        &providers[0],
        "cheap/mini",
        Some("medium"),
        &SwarmUserConfig::load(&cfg_path).unwrap(),
        &SwarmRunOverrides::default(),
    )
    .unwrap();
    assert_eq!(resolved.session_model, "cheap/mini");
    assert_eq!(resolved.session_provider_id, "cheap");
    for role in [SwarmRole::Coordinator, SwarmRole::Worker] {
        let assignment = resolved.get(role);
        assert_eq!(assignment.provider_id, "cheap");
        assert_eq!(assignment.model_slug, "mini");
        assert_eq!(assignment.effort.as_deref(), Some("medium"));
        assert!(!assignment.cross_provider);
    }
    assert_eq!(resolved.get(SwarmRole::Reviewer).provider_id, "strong");
    assert_eq!(resolved.get(SwarmRole::Reviewer).model_slug, "pro");
    assert_eq!(resolved.get(SwarmRole::Reviewer).effort, None);

    // Cost shown only when pricing is known for every consuming role.
    let mut usage = super::config::UsageSummary::default();
    usage.record(
        SwarmRole::Worker,
        1_000_000,
        500_000,
        500_000,
        loaded.pricing_for("cheap", "mini"),
    );
    assert!(usage.estimated_cost_usd.is_some());
    usage.record(SwarmRole::Reviewer, 1000, 1000, 0, None);
    assert!(usage.estimated_cost_usd.is_none());

    // No profile (including a keyless local endpoint or inherited login)
    // can create a legacy ordinary client that evades the counted host.
    assert!(matches!(
        super::config::build_isolated_role_client(
            resolved.get(SwarmRole::Worker),
            "oms",
            "0.1.0",
            false,
        ),
        Err(PauseReason::ProviderBudgetUnenrolled {
            role: SwarmRole::Worker,
            ..
        })
    ));
    assert!(matches!(
        super::config::build_isolated_role_client(
            resolved.get(SwarmRole::Verifier),
            "oms",
            "0.1.0",
            false,
        ),
        Err(PauseReason::VerifierModelUnavailable)
    ));

    // An unconfigured custom prefix is not a model on the active provider.
    let mut absent_override = SwarmRunOverrides::default();
    absent_override.role_models.set(
        SwarmRole::Reviewer,
        Some("missing-gateway/model".to_owned()),
    );
    assert!(matches!(
        resolve_role_assignments_with_providers(
            &providers[..1],
            &providers[0],
            "mini",
            None,
            &SwarmUserConfig::default(),
            &absent_override,
        ),
        Err(PauseReason::MissingProvider {
            role: SwarmRole::Reviewer,
            ..
        })
    ));
    absent_override
        .role_models
        .set(SwarmRole::Reviewer, Some("cheap/vendor/model".to_owned()));
    let qualified = resolve_role_assignments_with_providers(
        &providers[..1],
        &providers[0],
        "mini",
        None,
        &SwarmUserConfig::default(),
        &absent_override,
    )
    .unwrap();
    assert_eq!(qualified.get(SwarmRole::Reviewer).provider_id, "cheap");
    assert_eq!(
        qualified.get(SwarmRole::Reviewer).model_slug,
        "vendor/model"
    );

    // Natural prompts containing "role" or "--verbose" stay prompts, not parser errors.
    assert_eq!(
        parse_swarm_slash_args("role").unwrap(),
        SwarmSlashAction::RoleShow
    );
    assert!(matches!(
        parse_swarm_slash_args("role based auth is broken").unwrap(),
        SwarmSlashAction::Run { prompt, .. } if prompt == "role based auth is broken"
    ));
    assert!(matches!(
        parse_swarm_slash_args("fix the --verbose flag").unwrap(),
        SwarmSlashAction::Run { prompt, .. } if prompt == "fix the --verbose flag"
    ));
    assert!(matches!(
        parse_swarm_slash_args("--agents 2 fix user's login").unwrap(),
        SwarmSlashAction::Run { prompt, overrides }
            if prompt == "fix user's login" && overrides.max_agents == Some(2)
    ));
}

#[tokio::test]
async fn shared_board_wakes_worker_on_targeted_correction_without_replaying_feed() {
    let board = MessageBoard::new();
    board.post(super::board::NewBoardEntry {
        round: 1,
        author: "coordinator".to_owned(),
        role: SwarmRole::Coordinator,
        target: Some("other_worker".to_owned()),
        task_id: None,
        kind: BoardEntryKind::Handoff,
        summary: "for someone else".to_owned(),
        detail: None,
    });
    assert!(board.drain_relevant("worker_1", Some("t1")).is_empty());

    let board_clone = board.clone();
    let cancel = CancellationToken::new();
    let waiter = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            board_clone
                .wait_relevant("worker_1", Some("t1"), &cancel)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    board.post_user_correction(
        1,
        Some("worker_1".to_owned()),
        "preserve trailing newline".to_owned(),
    );
    let received = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].kind, BoardEntryKind::UserCorrection);
    assert!(board.drain_relevant("worker_1", Some("t1")).is_empty());

    // Unacknowledged peek leaves the watermark untouched until ack_watermark is called.
    board.post_user_correction(
        2,
        Some("worker_1".to_owned()),
        "unacked correction".to_owned(),
    );
    let (peeked, seq) = board
        .wait_relevant_unacked("worker_1", Some("t1"), &cancel)
        .await;
    assert_eq!(peeked.len(), 1);
    assert_eq!(board.peek_relevant("worker_1", Some("t1")).0.len(), 1);
    board.ack_watermark("worker_1", seq);
    assert!(board.drain_relevant("worker_1", Some("t1")).is_empty());
}

#[cfg(target_os = "linux")]
struct MockSingleRunner {
    passes: bool,
    tokens: u64,
}

#[cfg(target_os = "linux")]
impl SingleAgentRunner for MockSingleRunner {
    fn run_task<'a>(
        &'a self,
        _prompt: &'a str,
        cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, (bool, CallUsage)> {
        Box::pin(async move {
            // Verify shared workspace setup hook seeded the isolated temp workspace.
            let seeded = cwd.join("seed.txt").exists();
            (
                self.passes && seeded,
                CallUsage {
                    input_tokens: self.tokens,
                    output_tokens: self.tokens / 2,
                    cached_input_tokens: 0,
                    ..Default::default()
                },
            )
        })
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn single_agent_vs_swarm_comparison_tracks_pass_rates_tokens_and_cost() {
    let mut cfg = SwarmUserConfig::default();
    let pricing = ModelPricing {
        input_usd_per_million: 2.0,
        output_usd_per_million: 4.0,
        cached_input_usd_per_million: None,
    };
    cfg.pricing.insert("local/m".to_owned(), pricing);
    let fixture = super::benchmark::BenchmarkFixture::from_files(vec![
        ("seed.txt".into(), b"seeded\n".to_vec()),
        (
            "auth.rs".into(),
            b"pub fn persist() -> bool { false }\n".to_vec(),
        ),
    ])
    .unwrap();
    let repaired: super::benchmark::AcceptanceCheck = Arc::new(|dir| {
        Ok(std::fs::read(dir.join("auth.rs"))? == b"pub fn persist() -> bool { true }\n")
    });

    let cases = vec![
        BenchmarkCase {
            task_id: "buggy-first-attempt".to_owned(),
            prompt: "fix login".to_owned(),
            fixture: fixture.clone(),
            acceptance: Arc::clone(&repaired),
            single_runner: Box::new(MockSingleRunner {
                passes: false,
                tokens: 200,
            }),
            swarm_backend: Arc::new(RepairScenarioBackend::new()),
        },
        BenchmarkCase {
            task_id: "simple-edit".to_owned(),
            prompt: "simple".to_owned(),
            fixture,
            acceptance: repaired,
            single_runner: Box::new(MockSingleRunner {
                passes: true,
                tokens: 100,
            }),
            swarm_backend: Arc::new(VoteAloneBackend {
                always_approve: true,
                check_status: CheckStatus::Passed,
                fail_first_check_only: false,
                empty_checks: false,
                review_calls: AtomicU32::new(0),
                verify_calls: AtomicU32::new(0),
            }),
        },
    ];
    let mut owner = super::benchmark::BenchmarkRunOwner::default();
    let report = compare_single_vs_swarm(
        &mut owner,
        cases,
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("m"),
        cfg,
        Some(pricing),
    )
    .await
    .unwrap();

    assert_eq!(report.rows.len(), 2);
    assert_eq!(report.retained_workspaces.len(), 4);
    assert_eq!(owner.state(), super::benchmark::BenchmarkRunState::Returned);
    assert_eq!(owner.retained_workspaces(), report.retained_workspaces);
    assert!(report
        .retained_workspaces
        .iter()
        .all(|(path, _)| path.is_dir()));
    assert!(serde_json::to_value(&report)
        .unwrap()
        .get("retained_workspaces")
        .is_none());
    assert_eq!(
        report.evidence,
        super::benchmark::ComparisonEvidence::RunnerReported
    );
    assert!(!report.rows[0].single_agent.passed && report.rows[0].swarm.passed);
    assert!((report.single_agent_pass_rates.both_passed - 0.0).abs() < f64::EPSILON);
    assert!((report.swarm_pass_rates.both_passed - 0.5).abs() < f64::EPSILON);
    assert!((report.single_agent_pass_rates.independent_acceptance - 0.0).abs() < f64::EPSILON);
    assert!((report.single_agent_pass_rates.strategy_reported - 0.5).abs() < f64::EPSILON);
    assert!((report.swarm_pass_rates.independent_acceptance - 0.5).abs() < f64::EPSILON);
    assert!((report.swarm_pass_rates.strategy_reported - 1.0).abs() < f64::EPSILON);
    // The second baseline and swarm both report success without fixing the
    // target. Neither should get credit under the shared independent oracle.
    for arm in [&report.rows[1].single_agent, &report.rows[1].swarm] {
        assert!(arm.strategy_reported_pass);
        assert!(!arm.acceptance_passed && !arm.passed);
    }
    assert!(report.swarm_total_tokens > report.single_agent_total_tokens);
    assert!(report.single_agent_cost_usd.is_some());
    assert!(report.swarm_cost_usd.is_some());
}

#[tokio::test]
async fn benchmark_null_runner_without_checks_does_not_claim_success() {
    // Verify AgentSingleAgentRunner compiles and fails cleanly when checks fail.
    let single = AgentSingleAgentRunner::new(LlmClient::new_null(), Vec::new());
    let tmp = tempfile::tempdir().unwrap();
    let (passed, _) = single
        .run_task("noop", tmp.path(), &CancellationToken::new())
        .await;
    assert!(!passed);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn benchmark_panicked_runner_returns_retention_not_metrics() {
    struct PanicRunner;
    impl SingleAgentRunner for PanicRunner {
        fn run_task<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
            _: &'a CancellationToken,
        ) -> BoxFuture<'a, (bool, CallUsage)> {
            Box::pin(async {
                panic!("synthetic panic payload should not become result");
            })
        }
    }
    let case = BenchmarkCase {
        task_id: "inert".into(),
        prompt: "inert fixture".into(),
        fixture: super::benchmark::BenchmarkFixture::from_files(vec![(
            "fixture.txt".into(),
            b"ordinary".to_vec(),
        )])
        .unwrap(),
        acceptance: Arc::new(|_| Ok(true)),
        single_runner: Box::new(PanicRunner),
        swarm_backend: Arc::new(VoteAloneBackend {
            always_approve: true,
            check_status: CheckStatus::Passed,
            fail_first_check_only: false,
            empty_checks: false,
            review_calls: AtomicU32::new(0),
            verify_calls: AtomicU32::new(0),
        }),
    };
    let mut owner = super::benchmark::BenchmarkRunOwner::default();
    let error = compare_single_vs_swarm(
        &mut owner,
        vec![case],
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("m"),
        SwarmUserConfig::default(),
        None,
    )
    .await
    .unwrap_err();
    let retained = error
        .downcast_ref::<super::benchmark::BenchmarkRetentionError>()
        .unwrap();
    assert_eq!(retained.retained_workspaces.len(), 2);
    assert!(retained.to_string().contains("runner panicked"));
    assert!(!retained.to_string().contains("synthetic panic payload"));
    for (path, _) in &retained.retained_workspaces {
        assert_eq!(
            std::fs::read(path.join("fixture.txt")).unwrap(),
            b"ordinary"
        );
    }
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn benchmark_owner_retains_inventory_after_future_drop_without_claiming_join() {
    use super::benchmark::{BenchmarkRunOwner, BenchmarkRunState};
    struct WaitingRunner {
        entered: Arc<tokio::sync::Notify>,
        stopping: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    }
    impl SingleAgentRunner for WaitingRunner {
        fn run_task<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, (bool, CallUsage)> {
            Box::pin(async move {
                *self.stopping.lock().unwrap() = Some(cancel.clone());
                self.entered.notify_one();
                std::future::pending().await
            })
        }
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let stopping = Arc::new(std::sync::Mutex::new(None));
    let case = || BenchmarkCase {
        task_id: "inert".into(),
        prompt: "inert fixture".into(),
        fixture: super::benchmark::BenchmarkFixture::from_files(vec![(
            "fixture.txt".into(),
            b"ordinary".to_vec(),
        )])
        .unwrap(),
        acceptance: Arc::new(|_| panic!("dropped comparison must not report acceptance")),
        single_runner: Box::new(WaitingRunner {
            entered: Arc::clone(&entered),
            stopping: Arc::clone(&stopping),
        }),
        swarm_backend: Arc::new(VoteAloneBackend {
            always_approve: true,
            check_status: CheckStatus::Passed,
            fail_first_check_only: false,
            empty_checks: false,
            review_calls: AtomicU32::new(0),
            verify_calls: AtomicU32::new(0),
        }),
    };
    let mut owner = BenchmarkRunOwner::default();
    assert_eq!(owner.state(), BenchmarkRunState::Ready);
    let mut future = Box::pin(compare_single_vs_swarm(
        &mut owner,
        vec![case()],
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("m"),
        SwarmUserConfig::default(),
        None,
    ));
    tokio::select! {
        () = entered.notified() => {},
        _ = &mut future => panic!("benchmark finished unexpectedly"),
    }
    drop(future);
    assert_eq!(owner.state(), BenchmarkRunState::Interrupted);
    assert!(stopping.lock().unwrap().as_ref().unwrap().is_cancelled());
    let retained = owner.retained_workspaces();
    assert_eq!(retained.len(), 2);
    assert_eq!(owner.retained_workspaces(), retained);
    for (path, _) in &retained {
        assert_eq!(
            std::fs::read(path.join("fixture.txt")).unwrap(),
            b"ordinary"
        );
    }
    let refused = compare_single_vs_swarm(
        &mut owner,
        vec![case()],
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("m"),
        SwarmUserConfig::default(),
        None,
    )
    .await;
    assert!(refused
        .unwrap_err()
        .to_string()
        .contains("already been used"));
    assert_eq!(owner.state(), BenchmarkRunState::Interrupted);
    assert_eq!(owner.retained_workspaces(), retained);
}

#[test]
fn benchmark_fixture_rejects_ambiguous_or_nonportable_names() {
    use super::benchmark::BenchmarkFixture;
    for names in [
        vec!["../outside"],
        vec!["../"],
        vec!["/absolute"],
        vec!["CON.txt"],
        vec!["x", "x/y"],
        vec!["Y/z", "y"],
        vec!["ok.txt", "OK.TXT"],
        vec!["A/x", "a/y"],
        vec!["a\\b.txt"],
        vec![".private"],
        vec!["a//b"],
    ] {
        assert!(
            BenchmarkFixture::from_files(names.iter().map(|n| ((*n).into(), vec![])).collect())
                .is_err(),
            "{names:?}"
        );
    }
}

#[tokio::test]
async fn benchmark_empty_suite_has_no_measured_rate() {
    let mut owner = super::benchmark::BenchmarkRunOwner::default();
    let result = compare_single_vs_swarm(
        &mut owner,
        vec![],
        SwarmPreset::Balanced,
        SwarmPreset::Balanced.default_limits(),
        default_assignments("m"),
        SwarmUserConfig::default(),
        None,
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("no pass rate"));
}

fn tool_call_sse(name: &str, args: serde_json::Value) -> ResponseTemplate {
    let item = serde_json::json!({
        "type": "function_call",
        "call_id": "call_w1",
        "name": name,
        "arguments": args.to_string(),
    });
    let output_item = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": item,
    });
    let completed = serde_json::json!({
        "type": "response.completed",
        "response": {
            "usage": { "input_tokens": 25, "output_tokens": 15, "total_tokens": 40 }
        }
    });
    let body = format!("data: {output_item}\n\ndata: {completed}\n\n");
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "mounts two isolated mock servers and runs full live backend"
)]
async fn live_agent_swarm_backend_isolates_credentials_and_runs_real_shell_check() {
    let worker_server = MockServer::start().await;
    let reviewer_server = MockServer::start().await;

    let check_cmd = if cfg!(windows) {
        "Select-String -Quiet SWARM_OK hello.txt"
    } else {
        "grep -q SWARM_OK hello.txt"
    };
    let plan_json = serde_json::json!({
        "summary": "write hello",
        "tasks": [{
            "id": "t1",
            "worker_name": "writer",
            "title": "write marker",
            "instructions": "create hello.txt",
            "context_files": [],
            "owned_files": ["hello.txt"]
        }],
        "checks": [{
            "name": "marker",
            "command": check_cmd
        }]
    })
    .to_string();

    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer WORKER_KEY"))
        .and(|req: &Request| String::from_utf8_lossy(&req.body).contains("swarm coordinator"))
        .respond_with(completion_response(&plan_json))
        .expect(1)
        .mount(&worker_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer WORKER_KEY"))
        .and(|req: &Request| {
            let s = String::from_utf8_lossy(&req.body);
            s.contains("isolated swarm worker") && !s.contains("function_call_output")
        })
        .respond_with(tool_call_sse(
            "write_file",
            serde_json::json!({"path": "hello.txt", "content": "SWARM_OK\n"}),
        ))
        .expect(1)
        .mount(&worker_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer WORKER_KEY"))
        .and(|req: &Request| {
            let s = String::from_utf8_lossy(&req.body);
            s.contains("isolated swarm worker") && s.contains("function_call_output")
        })
        .respond_with(completion_response("Created hello.txt"))
        .expect(1)
        .mount(&worker_server)
        .await;

    // Fresh reviewer receives BOTH the unified diff AND current-round check evidence!
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer REVIEWER_KEY"))
        .and(|req: &Request| {
            let s = String::from_utf8_lossy(&req.body);
            s.contains("fresh, independent code reviewer")
                && s.contains("+SWARM_OK")
                && s.contains("[passed] exit=0 marker")
        })
        .respond_with(completion_response(
            r#"{"approved":true,"summary":"diff and check match request","findings":[]}"#,
        ))
        .expect(1)
        .mount(&reviewer_server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let mut assignments = default_assignments("worker-model");
    assignments.roles.insert(
        SwarmRole::Reviewer,
        RoleAssignment {
            role: SwarmRole::Reviewer,
            execution_kind: super::RoleExecutionKind::Model,
            provider_id: "strong".to_owned(),
            model_slug: "reviewer-model".to_owned(),
            reference: "strong/reviewer-model".to_owned(),
            effort: None,
            inherited_from_session: false,
            cross_provider: true,
        },
    );

    let worker_client = LlmClient::new_http(worker_server.uri(), "WORKER_KEY", "worker-model");
    let reviewer_client =
        LlmClient::new_http(reviewer_server.uri(), "REVIEWER_KEY", "reviewer-model");
    let mut clients = BTreeMap::new();
    clients.insert(SwarmRole::Coordinator, worker_client.clone());
    clients.insert(SwarmRole::Worker, worker_client.clone());
    clients.insert(SwarmRole::Reviewer, reviewer_client);
    clients.insert(SwarmRole::Verifier, worker_client);

    let backend = Arc::new(AgentSwarmBackend::new(
        clients,
        Policy::workspace_write([dir.path().to_path_buf()]),
        assignments.clone(),
    ));
    let handle = start_swarm_with_backend(
        base_request(dir.path(), "create hello marker"),
        SwarmPreset::Eco,
        SwarmPreset::Eco.default_limits(),
        assignments,
        backend,
    )
    .unwrap();
    let (report, _) = run_swarm_to_completion(handle).await.unwrap();

    assert_eq!(
        report.outcome,
        SwarmOutcome::Verified,
        "synthetic check evidence: {:?}",
        report.checks
    );
    assert_eq!(report.checks.len(), 1);
    assert_eq!(report.checks[0].status, CheckStatus::Passed);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "SWARM_OK\n"
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RevokedPhase {
    Planner,
    Worker,
    Verifier,
    Reviewer,
    CoordinatorFailure,
}

struct RevocationFixture {
    phase: RevokedPhase,
    held_error: Option<BackendError>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    plans: AtomicU32,
    workers: AtomicU32,
    verifies: AtomicU32,
    reviews: AtomicU32,
}

impl RevocationFixture {
    fn new(phase: RevokedPhase) -> Arc<Self> {
        Self::with_reply(phase, None)
    }

    fn with_reply(phase: RevokedPhase, held_error: Option<BackendError>) -> Arc<Self> {
        Arc::new(Self {
            phase,
            held_error,
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            plans: AtomicU32::new(0),
            workers: AtomicU32::new(0),
            verifies: AtomicU32::new(0),
            reviews: AtomicU32::new(0),
        })
    }

    fn run(self: &Arc<Self>, cwd: &Path) -> super::SwarmHandle {
        let mut req = base_request(cwd, "Confirm an inert fixture");
        req.policy = Policy::strict();
        start_swarm_with_backend(
            req,
            SwarmPreset::Eco,
            PresetLimits {
                max_agents: 1,
                max_rounds: 1,
                token_budget: 100,
            },
            default_assignments("fixture"),
            Arc::<Self>::clone(self),
        )
        .unwrap()
    }

    async fn pause_on(&self, phase: RevokedPhase) -> Result<(), StepError> {
        if self.phase == phase {
            self.entered.notify_one();
            // Complete cleanup only when the test releases this fixture; no
            // operation writes a file or runs a command.
            self.release.notified().await;
            if let Some(error) = &self.held_error {
                return Err(StepError::new(
                    error.clone(),
                    CallUsage {
                        input_tokens: 4,
                        output_tokens: 3,
                        cached_input_tokens: 0,
                        ..Default::default()
                    },
                ));
            }
        }
        Ok(())
    }
}

impl SwarmBackend for RevocationFixture {
    fn plan<'a>(
        &'a self,
        _request: &'a str,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            self.plans.fetch_add(1, Ordering::SeqCst);
            self.pause_on(RevokedPhase::Planner).await?;
            assert_ne!(
                self.phase,
                RevokedPhase::CoordinatorFailure,
                "fixture coordinator failure"
            );
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "Fixture plan".into(),
                    tasks: vec![PlannedTask {
                        id: "fixture".into(),
                        worker_name: "fixture-worker".into(),
                        title: "Propose synthetic edit".into(),
                        instructions: "Return a harmless marker".into(),
                        context_files: Vec::new(),
                        owned_files: vec!["fixture.txt".into()],
                    }],
                    checks: vec![PlannedCheck {
                        name: "fixture check".into(),
                        command: "not executed by fixture".into(),
                    }],
                },
                usage: CallUsage::default(),
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        _input: WorkerInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async {
            self.workers.fetch_add(1, Ordering::SeqCst);
            self.pause_on(RevokedPhase::Worker).await?;
            Ok(WorkerOutput {
                summary: "fixture worker marker".into(),
                handoff_note: Some("fixture handoff marker".into()),
                usage: CallUsage::default(),
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async {
            self.verifies.fetch_add(1, Ordering::SeqCst);
            self.pause_on(RevokedPhase::Verifier).await?;
            Ok(VerifyOutput {
                check: CheckRecord {
                    name: check.name.clone(),
                    command: check.command.clone(),
                    status: CheckStatus::Passed,
                    exit_code: Some(0),
                    output: "fixture check marker".into(),
                    duration_ms: 0,
                },
                usage: CallUsage::default(),
            })
        })
    }

    fn review<'a>(
        &'a self,
        _input: ReviewInput,
        _cwd: &'a Path,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async {
            self.reviews.fetch_add(1, Ordering::SeqCst);
            if self.phase != RevokedPhase::Reviewer {
                return Err(
                    BackendError::Failed("revoked fixture must not reach review".into()).into(),
                );
            }
            self.pause_on(RevokedPhase::Reviewer).await?;
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved: true,
                    summary: "late review result".into(),
                    findings: Vec::new(),
                },
                usage: CallUsage::default(),
            })
        })
    }
}

#[tokio::test]
async fn revocation_holds_owner_and_rejects_late_worker_or_verifier_results() {
    for phase in [RevokedPhase::Worker, RevokedPhase::Verifier] {
        let tmp = tempfile::tempdir().unwrap();
        let backend = RevocationFixture::new(phase);
        let mut handle = backend.run(tmp.path());
        tokio::time::timeout(Duration::from_secs(5), backend.entered.notified())
            .await
            .expect("fixture reached the held operation");

        // Exceed the UI's drain batch without reading events. The sender
        // cannot deadlock on channel capacity during the revocation join.
        for _ in 0..512 {
            handle
                .try_queue_correction(&handle.run_id, None, "inert queued fixture entry".into())
                .expect("held synthetic run accepts board entries before revocation");
        }
        assert!(handle.events.len() > 256);
        assert!(handle.revoke(Duration::from_millis(5)).await.is_err());
        assert!(handle.cancel_token().is_cancelled());
        assert!(
            handle.snapshot().active,
            "timeout must not claim the run is gone"
        );
        backend.release.notify_one();
        handle.revoke(Duration::from_secs(5)).await.unwrap();

        let events: Vec<_> = std::iter::from_fn(|| handle.events.try_recv().ok()).collect();
        let final_report = handle.snapshot().report.expect("owned run completed");
        assert!(matches!(final_report.outcome, SwarmOutcome::Cancelled));
        assert!(matches!(events.last(), Some(SwarmEvent::Finished { .. })));
        assert_eq!(backend.reviews.load(Ordering::SeqCst), 0);
        assert_eq!(
            backend.verifies.load(Ordering::SeqCst),
            u32::from(phase == RevokedPhase::Verifier)
        );
        assert!(!events.iter().any(|e| matches!(
            e, SwarmEvent::CheckCompleted { check, .. } if check.status == CheckStatus::Passed
        )));
        if phase == RevokedPhase::Worker {
            assert!(!final_report.board_entries.iter().any(|e| matches!(
                e.kind,
                BoardEntryKind::TaskCompleted
                    | BoardEntryKind::PatchApplied
                    | BoardEntryKind::Handoff
            )));
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}

async fn cancel_held_coordination_phase(phase: RevokedPhase, role: SwarmRole) {
    let tmp = tempfile::tempdir().unwrap();
    let backend = RevocationFixture::new(phase);
    let mut handle = backend.run(tmp.path());
    tokio::time::timeout(Duration::from_secs(5), backend.entered.notified())
        .await
        .expect("inert backend entered the intended phase");
    let before = handle.snapshot();
    assert!(before.active);
    handle.stop();
    backend.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), handle.reap())
        .await
        .unwrap()
        .unwrap();

    let final_state = handle.snapshot();
    assert!(!final_state.active);
    assert_eq!(final_state.outcome, Some(SwarmOutcome::Cancelled));
    let expected = final_state.roster.iter().find(|w| w.role == role).unwrap();
    assert_eq!(expected.state, WorkerState::Cancelled);
    assert!(expected.current_task.is_none());
    assert!(final_state
        .roster
        .iter()
        .all(|w| !matches!(w.state, WorkerState::Working | WorkerState::Waiting)));
    assert_eq!(
        before.roster.iter().find(|w| w.role == role).unwrap().state,
        WorkerState::Working
    );
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();
    assert_eq!(report.outcome, SwarmOutcome::Cancelled);
    assert_eq!(report.tasks, final_state.tasks);
    let last_role = events.iter().rev().find_map(|ev| {
        let SwarmEvent::WorkerUpdated { worker } = ev else {
            return None;
        };
        (worker.role == role).then_some(worker)
    });
    assert_eq!(last_role, Some(expected));
    assert!(events
        .iter()
        .all(|e| !matches!(e, SwarmEvent::ReviewCompleted { .. })));
    let reviewing = phase == RevokedPhase::Reviewer;
    assert_eq!(backend.plans.load(Ordering::SeqCst), 1);
    for calls in [&backend.workers, &backend.verifies, &backend.reviews] {
        assert_eq!(calls.load(Ordering::SeqCst), u32::from(reviewing));
    }
    if reviewing {
        assert_eq!(before.tasks.len(), 1);
        assert_eq!(before.tasks[0].status, TaskStatus::Completed);
        assert_eq!(
            before.tasks[0].reason.as_deref(),
            Some("fixture worker marker")
        );
        assert_eq!(final_state.tasks, before.tasks);
        assert_eq!(report.checks, before.checks);
        assert!(before
            .roster
            .iter()
            .filter(|w| w.role != role)
            .all(|w| { w.state == WorkerState::Done && final_state.roster.contains(w) }));
    } else {
        assert!(final_state.tasks.is_empty());
        assert!(events
            .iter()
            .all(|e| !matches!(e, SwarmEvent::Planned { .. })));
    }
    assert!(report.board_entries.iter().all(|e| !matches!(
        e.kind,
        BoardEntryKind::ReviewApproved
            | BoardEntryKind::ReviewFinding
            | BoardEntryKind::PatchApplied
    )));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn cancelled_phase_planner_discards_late_success_and_stops_roster() {
    cancel_held_coordination_phase(RevokedPhase::Planner, SwarmRole::Coordinator).await;
}

#[tokio::test]
async fn cancelled_phase_reviewer_keeps_previous_completed_task_and_reason() {
    cancel_held_coordination_phase(RevokedPhase::Reviewer, SwarmRole::Reviewer).await;
}

// The established task-level display distinguishes a blocked check from a
// backend failure; compare the complete accepted string, not just a substring.
fn fixture_task_error_reason(reason: &str, blocked: bool) -> String {
    if blocked {
        format!("blocked: {reason}")
    } else {
        reason.to_owned()
    }
}

const ERROR_PHASES: [(RevokedPhase, SwarmRole); 3] = [
    (RevokedPhase::Planner, SwarmRole::Coordinator),
    (RevokedPhase::Worker, SwarmRole::Worker),
    (RevokedPhase::Reviewer, SwarmRole::Reviewer),
];

async fn observe_ordered_error(
    phase: RevokedPhase,
    role: SwarmRole,
    cancel_first: bool,
    blocked: bool,
) {
    let tmp = tempfile::tempdir().unwrap();
    let reason = "inert fixture backend returned an error";
    let error = if blocked {
        BackendError::Blocked(reason.into())
    } else {
        BackendError::Failed(reason.into())
    };
    let backend = RevocationFixture::with_reply(phase, Some(error));
    let mut handle = backend.run(tmp.path());
    tokio::time::timeout(Duration::from_secs(5), backend.entered.notified())
        .await
        .expect("held backend entered its phase");
    if cancel_first {
        handle.stop();
    }
    backend.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), handle.reap())
        .await
        .unwrap()
        .unwrap();
    if !cancel_first {
        handle.stop();
    }
    let snap = handle.snapshot();
    let member = snap.roster.iter().find(|m| m.role == role).unwrap();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();
    let last = events.iter().rev().find_map(|event| {
        let SwarmEvent::WorkerUpdated { worker } = event else {
            return None;
        };
        (worker.role == role).then_some(worker)
    });
    assert_eq!(last, Some(member));
    assert!(!snap.active);
    assert!(member.current_task.is_none());
    if cancel_first {
        assert_eq!(report.outcome, SwarmOutcome::Cancelled);
        assert_eq!(member.state, WorkerState::Cancelled);
        assert!(events.iter().all(|event| !matches!(event, SwarmEvent::WorkerUpdated {worker} if worker.role == role && matches!(worker.state, WorkerState::Blocked | WorkerState::Failed))));
    } else {
        assert_eq!(
            report.outcome,
            SwarmOutcome::Blocked {
                reason: reason.into()
            }
        );
        let expected = if blocked {
            WorkerState::Blocked
        } else {
            WorkerState::Failed
        };
        assert_eq!(member.state, expected);
    }
    if phase == RevokedPhase::Worker {
        assert_eq!(report.tasks.len(), 1);
        if cancel_first {
            assert_eq!(report.tasks[0].status, TaskStatus::Cancelled);
            assert!(report.tasks[0].reason.is_none(), "discarded a late error");
        } else {
            let expected = if blocked {
                TaskStatus::Blocked
            } else {
                TaskStatus::Failed
            };
            assert_eq!(report.tasks[0].status, expected);
            let accepted_reason = fixture_task_error_reason(reason, blocked);
            assert_eq!(
                report.tasks[0].reason.as_deref(),
                Some(accepted_reason.as_str())
            );
        }
    }
    assert_eq!(report.usage.total_tokens, 7);
    assert_eq!(backend.plans.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.workers.load(Ordering::SeqCst),
        u32::from(phase != RevokedPhase::Planner)
    );
    assert_eq!(
        backend.verifies.load(Ordering::SeqCst),
        u32::from(phase == RevokedPhase::Reviewer)
    );
    assert_eq!(
        backend.reviews.load(Ordering::SeqCst),
        u32::from(phase == RevokedPhase::Reviewer)
    );
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn cancelled_phase_late_backend_errors_are_not_accepted_as_failures() {
    for (phase, role) in ERROR_PHASES {
        for blocked in [false, true] {
            observe_ordered_error(phase, role, true, blocked).await;
        }
    }
}

#[tokio::test]
async fn cancelled_phase_does_not_erase_a_failure_accepted_before_stop() {
    for (phase, role) in ERROR_PHASES {
        for blocked in [false, true] {
            observe_ordered_error(phase, role, false, blocked).await;
        }
    }
}

#[tokio::test]
async fn joined_revoke_accounting_requires_exact_owner_and_successful_join() {
    let tmp = tempfile::tempdir().unwrap();
    let backend = RevocationFixture::with_reply(
        RevokedPhase::Worker,
        Some(BackendError::Failed("private diagnostic".into())),
    );
    let mut handle = backend.run(tmp.path());
    tokio::time::timeout(Duration::from_secs(5), backend.entered.notified())
        .await
        .unwrap();
    // A timeout must not return a partial (or default) ledger.
    assert!(handle
        .revoke_with_accounting(Duration::from_millis(5))
        .await
        .is_err());
    backend.release.notify_one();
    let ledger = handle
        .revoke_with_accounting(Duration::from_secs(5))
        .await
        .unwrap()
        .expect("joined final report");
    assert_eq!(ledger.total_tokens, 7); // Confirmed despite discarding the late worker result.
    assert_eq!(ledger.by_role[&SwarmRole::Worker].requests, 1);
    handle.run_id = "different owner".into();
    assert!(handle
        .revoke_with_accounting(Duration::from_secs(5))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn revocation_reports_abnormal_coordinator_and_closes_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let backend = RevocationFixture::new(RevokedPhase::CoordinatorFailure);
    let mut handle = backend.run(tmp.path());
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = handle.events.recv().await {
            assert!(!matches!(event, SwarmEvent::Finished { .. }));
        }
    })
    .await
    .expect("coordinator panic must not leave the stream open");
    let error = handle.reap().await.unwrap_err();
    assert!(error
        .to_string()
        .contains("coordinator did not shut down cleanly"));
    assert!(
        handle
            .revoke_with_accounting(Duration::from_secs(1))
            .await
            .is_err(),
        "failed reap cannot be retried as success"
    );
    assert_eq!(backend.verifies.load(Ordering::SeqCst), 0);
    assert_eq!(backend.reviews.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn revocation_before_coordinator_start_does_not_admit_planning() {
    let tmp = tempfile::tempdir().unwrap();
    // This fixture only panics if the coordinator is invoked. Current-thread
    // execution guarantees revoke is observed before the spawned task polls.
    let backend = RevocationFixture::new(RevokedPhase::CoordinatorFailure);
    let handle = backend.run(tmp.path());
    handle.stop();
    let (report, events) = run_swarm_to_completion(handle).await.unwrap();
    assert!(matches!(report.outcome, SwarmOutcome::Cancelled));
    assert!(!events
        .iter()
        .any(|event| matches!(event, SwarmEvent::Planned { .. })));
}

#[test]
fn revocation_discards_partial_workspace_and_context_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(tmp.path().join("sub/b.txt"), "two\n").unwrap();
    let policy = Policy::new(
        crate::policy::ReadMode::Workspace,
        crate::policy::WriteMode::Denied,
        [tmp.path().to_owned()],
    );
    let mut complete_walk = 0;
    let baseline = WorkspaceSnapshot::capture_while(tmp.path(), &policy, || {
        complete_walk += 1;
        true
    })
    .unwrap();
    let mut until_revoke = 0;
    assert!(WorkspaceSnapshot::capture_while(tmp.path(), &policy, || {
        until_revoke += 1;
        until_revoke < complete_walk
    })
    .is_none());
    assert_eq!(until_revoke, complete_walk);

    std::fs::write(tmp.path().join("a.txt"), "edited ordinary fixture\n").unwrap();
    let mut complete_diff = 0;
    let diff = baseline
        .diff_while(&policy, || {
            complete_diff += 1;
            true
        })
        .unwrap();
    assert_eq!(diff.changed_files, ["a.txt"]);
    assert!(diff.unified_diff.contains("edited ordinary fixture"));
    let mut until_revoke = 0;
    assert!(baseline
        .diff_while(&policy, || {
            until_revoke += 1;
            until_revoke < complete_diff
        })
        .is_none());

    let names = ["a.txt".into(), "sub/b.txt".into()];
    let mut complete_context = 0;
    let context = baseline
        .scoped_context_while(&names, 1024, &policy, || {
            complete_context += 1;
            true
        })
        .unwrap();
    assert!(context.contains("edited ordinary fixture") && context.contains("two"));
    let mut until_revoke = 0;
    assert!(baseline
        .scoped_context_while(&names, 1024, &policy, || {
            until_revoke += 1;
            until_revoke < complete_context
        })
        .is_none());
}

mod targeted_corrections;

mod workspace_review;
