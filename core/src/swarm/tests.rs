use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::benchmark::{
    compare_single_vs_swarm, AgentSingleAgentRunner, BenchmarkCase, SingleAgentRunner,
};
use super::board::{BoardEntryKind, MessageBoard};
use super::config::{
    parse_swarm_slash_args, resolve_limits, resolve_role_assignments_with_providers, ModelPricing,
    PauseReason, PresetLimits, ResolvedAssignments, RoleAssignment, SwarmPreset, SwarmRole,
    SwarmRunOverrides, SwarmSlashAction, SwarmUserConfig,
};
use super::events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, SwarmEvent, SwarmOutcome, SwarmPlan, TaskStatus,
};
use super::orchestrator::{
    run_swarm_to_completion, start_swarm_with_backend, AgentSwarmBackend, BackendError, BoxFuture,
    CallUsage, PlanOutput, ReviewInput, ReviewOutput, StepError, SwarmBackend, SwarmRequest,
    VerifyOutput, WorkerInput, WorkerOutput,
};
#[cfg(unix)]
use super::workspace::WorkspaceSnapshot;
use super::workspace::WriteCoordinator;
use crate::client::mock::completion_response;
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::providers::Provider;

fn default_assignments(model: &str) -> ResolvedAssignments {
    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        roles.insert(
            role,
            RoleAssignment {
                role,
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
}

impl RepairScenarioBackend {
    fn new() -> Self {
        Self {
            review_calls: AtomicU32::new(0),
            verify_calls: AtomicU32::new(0),
            saw_worker_conclusion_in_review: Mutex::new(false),
            saw_current_round_check_in_review: Mutex::new(false),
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

    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(report.rounds_completed, 2);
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

struct VoteAloneBackend {
    always_approve: bool,
    check_status: CheckStatus,
    fail_first_check_only: bool,
    empty_checks: bool,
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
    let (report2, _) = run_swarm_to_completion(handle2).await.unwrap();
    assert!(matches!(report2.outcome, SwarmOutcome::Blocked { .. }));

    // Empty checks fail fast after planning without mutating disk.
    let dir3 = tempfile::tempdir().unwrap();
    let empty_backend = Arc::new(VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Passed,
        fail_first_check_only: false,
        empty_checks: true,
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

    // With explicit consent, roles resolve cleanly while keeping session model unchanged.
    let allowed_overrides = SwarmRunOverrides {
        allow_cross_provider_context: true,
        ..SwarmRunOverrides::default()
    };
    let resolved = resolve_role_assignments_with_providers(
        &providers,
        &providers[0],
        "cheap/mini",
        Some("medium"),
        &loaded,
        &allowed_overrides,
    )
    .unwrap();
    assert_eq!(resolved.session_model, "cheap/mini");
    assert_eq!(resolved.get(SwarmRole::Worker).provider_id, "cheap");
    assert_eq!(resolved.get(SwarmRole::Reviewer).provider_id, "strong");
    assert_eq!(resolved.get(SwarmRole::Reviewer).model_slug, "pro");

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

    // Keyless local SAKANA_BASE_URL override works, while bundled default URL
    // without an API key pauses with MissingCredentials.
    let bundled_id = crate::providers::bundled().id.clone();
    let bundled_default_url = crate::providers::bundled().base_url.clone();
    let local_bundled: Provider = serde_json::from_value(serde_json::json!({
        "id": bundled_id,
        "base_url": "http://127.0.0.1:11434/v1",
        "env_keys": { "api_key": "SAKANA_SWARM_TEST_UNSET_API_KEY" },
        "reasoning_efforts": []
    }))
    .unwrap();
    let default_bundled: Provider = serde_json::from_value(serde_json::json!({
        "id": bundled_id,
        "base_url": bundled_default_url,
        "env_keys": { "api_key": "SAKANA_SWARM_TEST_UNSET_API_KEY" },
        "reasoning_efforts": []
    }))
    .unwrap();
    let bundled_assignment = RoleAssignment {
        role: SwarmRole::Worker,
        provider_id: bundled_id,
        model_slug: "local-model".to_owned(),
        reference: "local-model".to_owned(),
        effort: None,
        inherited_from_session: true,
        cross_provider: false,
    };
    assert!(
        super::config::build_isolated_role_client_for_provider(
            &local_bundled,
            &bundled_assignment,
            "oms",
            "0.1.0",
            false,
        )
        .is_ok(),
        "overridden local SAKANA_BASE_URL should work without an API key"
    );
    assert!(matches!(
        super::config::build_isolated_role_client_for_provider(
            &default_bundled,
            &bundled_assignment,
            "oms",
            "0.1.0",
            false,
        ),
        Err(PauseReason::MissingCredentials { .. })
    ));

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

struct MockSingleRunner {
    passes: bool,
    tokens: u64,
}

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
                },
            )
        })
    }
}

#[tokio::test]
async fn single_agent_vs_swarm_comparison_tracks_pass_rates_tokens_and_cost() {
    let mut cfg = SwarmUserConfig::default();
    let pricing = ModelPricing {
        input_usd_per_million: 2.0,
        output_usd_per_million: 4.0,
        cached_input_usd_per_million: None,
    };
    cfg.pricing.insert("local/m".to_owned(), pricing);
    let seeder: super::benchmark::WorkspaceSeeder = Arc::new(|dir: &Path| {
        std::fs::write(dir.join("seed.txt"), "seeded\n")?;
        std::fs::write(dir.join("auth.rs"), "pub fn persist() -> bool { false }\n")?;
        Ok(())
    });

    let cases = vec![
        BenchmarkCase {
            task_id: "buggy-first-attempt".to_owned(),
            prompt: "fix login".to_owned(),
            setup: Some(Arc::clone(&seeder)),
            single_runner: Box::new(MockSingleRunner {
                passes: false,
                tokens: 200,
            }),
            swarm_backend: Arc::new(RepairScenarioBackend::new()),
        },
        BenchmarkCase {
            task_id: "simple-edit".to_owned(),
            prompt: "simple".to_owned(),
            setup: Some(seeder),
            single_runner: Box::new(MockSingleRunner {
                passes: true,
                tokens: 100,
            }),
            swarm_backend: Arc::new(VoteAloneBackend {
                always_approve: true,
                check_status: CheckStatus::Passed,
                fail_first_check_only: false,
                empty_checks: false,
                verify_calls: AtomicU32::new(0),
            }),
        },
    ];
    let report = compare_single_vs_swarm(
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
    assert!((report.single_agent_pass_rate - 0.5).abs() < f64::EPSILON);
    assert!((report.swarm_pass_rate - 1.0).abs() < f64::EPSILON);
    assert!(report.swarm_total_tokens > report.single_agent_total_tokens);
    assert!(report.single_agent_cost_usd.is_some());
    assert!(report.swarm_cost_usd.is_some());

    // Verify AgentSingleAgentRunner compiles and fails cleanly when checks fail.
    let single = AgentSingleAgentRunner::new(LlmClient::new_null(), Vec::new());
    let tmp = tempfile::tempdir().unwrap();
    let (passed, _) = single
        .run_task("noop", tmp.path(), &CancellationToken::new())
        .await;
    assert!(!passed);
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

    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(report.checks.len(), 1);
    assert_eq!(report.checks[0].status, CheckStatus::Passed);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "SWARM_OK\n"
    );
}
