//! Public scheduler/handle regression fixtures, with no model or network.
//! The two worker functions actually modify disjoint files; the local check
//! reads both files after every round. A fresh reviewer receives that check.
use super::{
    base_request, default_assignments, run_swarm_to_completion, start_swarm_with_backend,
    BoardEntryKind, BoxFuture, CallUsage, CancellationToken, CheckRecord, CheckStatus, PlanOutput,
    PlannedCheck, PlannedTask, PresetLimits, ReviewInput, ReviewOutput, ReviewVerdict, StepError,
    SwarmBackend, SwarmOutcome, SwarmPlan, SwarmPreset, VerifyOutput, WorkerInput, WorkerOutput,
};
use crate::swarm::{SwarmHandle, SwarmReport};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

const A: &str = "worker_a";
const B: &str = "worker_b";
const PRIVATE_A: &str = "synthetic instruction for A only";
const PRIVATE_B: &str = "synthetic instruction for B only";
const BROADCAST: &str = "synthetic instruction for every worker";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FirstRound {
    Green,
    FailedCheck,
    BlockingReview,
}

struct WorkerCall {
    name: String,
    round: u32,
    corrections: Vec<String>,
    // Include board detail and repair feedback to catch indirect routing too.
    update_context: String,
}

struct Fixture {
    first: FirstRound,
    hold_a_repair: bool,
    entered: Notify,
    resume: Notify,
    calls: Mutex<Vec<WorkerCall>>,
    checks: Mutex<Vec<CheckRecord>>,
    reviewed: Mutex<Vec<(u32, CheckRecord)>>,
    queued_to_live_mail: Mutex<Vec<String>>,
}

impl Fixture {
    fn start(
        root: &Path,
        first: FirstRound,
        hold_a_repair: bool,
        rounds: u32,
    ) -> (Arc<Self>, SwarmHandle) {
        let fixture = Arc::new(Self {
            first,
            hold_a_repair,
            entered: Notify::new(),
            resume: Notify::new(),
            calls: Mutex::default(),
            checks: Mutex::default(),
            reviewed: Mutex::default(),
            queued_to_live_mail: Mutex::default(),
        });
        let handle = start_swarm_with_backend(
            base_request(root, "synthetic disjoint two-worker change"),
            SwarmPreset::Balanced,
            PresetLimits {
                max_agents: 2,
                max_rounds: rounds,
                token_budget: 10_000,
            },
            default_assignments("inert"),
            Arc::clone(&fixture) as Arc<dyn SwarmBackend>,
        )
        .unwrap();
        (fixture, handle)
    }

    async fn hold(&self) {
        self.entered.notify_one();
        self.resume.notified().await;
    }

    async fn queue_while_held(&self, handle: &SwarmHandle, batch: &[(Option<&str>, &str)]) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("scheduler reached held role call");
        for &(name, message) in batch {
            let receipt = handle
                .try_queue_correction(&handle.run_id, name.map(str::to_owned), message.into())
                .expect("live handle accepted exact correction");
            assert_eq!(receipt.target.as_deref(), name);
            assert_eq!(receipt.summary, message);
        }
        self.resume.notify_one();
    }

    fn worker_rounds(&self, recipient: &str) -> Vec<u32> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.name == recipient)
            .map(|call| call.round)
            .collect()
    }

    fn received(&self, recipient: &str) -> Vec<(u32, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.name == recipient)
            .flat_map(|call| {
                call.corrections
                    .iter()
                    .cloned()
                    .map(move |body| (call.round, body))
            })
            .collect()
    }

    fn assert_scoped(&self) {
        for call in self.calls.lock().unwrap().iter() {
            let private_to_other = if call.name == A { PRIVATE_B } else { PRIVATE_A };
            assert!(
                !call.update_context.contains(private_to_other),
                "{} round {}",
                call.name,
                call.round
            );
        }
    }
}

impl SwarmBackend for Fixture {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Ok(PlanOutput {
                plan: SwarmPlan {
                    summary: "one file each".into(),
                    tasks: [A, B]
                        .into_iter()
                        .map(|worker| PlannedTask {
                            id: worker.into(),
                            worker_name: worker.into(),
                            title: worker.into(),
                            instructions: "edit your own fixture file".into(),
                            context_files: vec![],
                            owned_files: vec![format!("{worker}.txt")],
                        })
                        .collect(),
                    checks: vec![PlannedCheck {
                        name: "both files".into(),
                        command: "local fixture read".into(),
                    }],
                },
                usage: CallUsage::default(),
            })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            let name = &input.task.worker_name;
            let file = cwd.join(&input.task.owned_files[0]);
            let mut content = std::fs::read_to_string(&file).unwrap_or_else(|_| "ready".into());
            if name == B {
                content = match (input.round, self.first) {
                    (1, FirstRound::FailedCheck) => "bad-check".into(),
                    (1, FirstRound::BlockingReview) => "old-style".into(),
                    _ if content == "bad-check" || content == "old-style" => "ready".into(),
                    _ => content,
                };
            }
            let corrections: Vec<_> = input
                .board_updates
                .iter()
                .filter(|entry| entry.kind == BoardEntryKind::UserCorrection)
                .map(|entry| entry.summary.clone())
                .collect();
            // Translate instructions to file states; do not put their bodies
            // in shared diff/check/handoff evidence.
            for text in &corrections {
                content.push_str(match text.as_str() {
                    PRIVATE_A => ":a",
                    PRIVATE_B => ":b",
                    BROADCAST => ":shared",
                    _ => panic!("unexpected synthetic correction"),
                });
            }
            self.calls.lock().unwrap().push(WorkerCall {
                name: name.clone(),
                round: input.round,
                corrections,
                update_context: format!(
                    "{} {:?}",
                    serde_json::to_string(&input.board_updates).unwrap(),
                    input.repair_feedback
                ),
            });
            if self.hold_a_repair && input.round == 2 && name == A {
                self.hold().await;
                // A live mailbox can consume the board cursor as the role
                // closes. That queue acknowledgment cannot vouch for output.
                self.queued_to_live_mail.lock().unwrap().extend(
                    input
                        .board
                        .drain_relevant(name, Some(&input.task.id))
                        .into_iter()
                        .filter(|entry| entry.kind == BoardEntryKind::UserCorrection)
                        .map(|entry| entry.summary),
                );
            }
            std::fs::write(file, content).unwrap();
            Ok(WorkerOutput {
                summary: "worker returned".into(),
                ..Default::default()
            })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            let read = |who: &str| std::fs::read_to_string(cwd.join(format!("{who}.txt"))).unwrap();
            let (a, b) = (read(A), read(B));
            let good = a.starts_with("ready") && (b.starts_with("ready") || b == "old-style");
            let check = CheckRecord {
                name: check.name.clone(),
                command: check.command.clone(),
                status: if good {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                },
                exit_code: Some(i32::from(!good)),
                output: format!("{a}/{b}"),
                duration_ms: 0,
            };
            self.checks.lock().unwrap().push(check.clone());
            Ok(VerifyOutput {
                check,
                usage: CallUsage::default(),
            })
        })
    }

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        _: &'a Path,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            let [fresh] = input.checks.as_slice() else {
                panic!("one host check is required")
            };
            let checks = self.checks.lock().unwrap().clone();
            assert_eq!(checks.len(), input.round as usize);
            assert_eq!(checks.last(), Some(fresh));
            let approved = !(self.first == FirstRound::BlockingReview
                && input.diff.unified_diff.contains("old-style"));
            self.reviewed
                .lock()
                .unwrap()
                .push((input.round, fresh.clone()));
            if input.round == 1 {
                self.hold().await;
            }
            Ok(ReviewOutput {
                verdict: ReviewVerdict {
                    approved,
                    summary: if approved {
                        "accepted current diff"
                    } else {
                        "replace old-style"
                    }
                    .into(),
                    findings: vec![],
                },
                usage: CallUsage::default(),
            })
        })
    }
}

async fn drive(
    first: FirstRound,
    initial: &[(Option<&str>, &str)],
    later: &[(Option<&str>, &str)],
    rounds: u32,
) -> (Arc<Fixture>, SwarmReport) {
    let temp = tempfile::tempdir().unwrap();
    let (fixture, handle) = Fixture::start(temp.path(), first, !later.is_empty(), rounds);
    fixture.queue_while_held(&handle, initial).await;
    if !later.is_empty() {
        fixture.queue_while_held(&handle, later).await;
    }
    let (report, _) = tokio::time::timeout(Duration::from_secs(5), run_swarm_to_completion(handle))
        .await
        .expect("held calls released")
        .unwrap();
    (fixture, report)
}

#[tokio::test]
async fn targeted_correction_only_invokes_its_worker_after_green_checks() {
    let (fixture, report) = drive(FirstRound::Green, &[(Some(A), PRIVATE_A)], &[], 3).await;
    // First assertion intentionally reproduces the original scheduler's [2,2].
    assert_eq!(
        [
            fixture.worker_rounds(A).len(),
            fixture.worker_rounds(B).len()
        ],
        [2, 1]
    );
    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(fixture.received(A), [(2, PRIVATE_A.to_owned())]);
    assert!(fixture.received(B).is_empty());
    fixture.assert_scoped();
    let reviews = fixture.reviewed.lock().unwrap();
    assert_eq!(
        reviews
            .iter()
            .map(|(round, check)| (*round, check.output.as_str()))
            .collect::<Vec<_>>(),
        [(1, "ready/ready"), (2, "ready:a/ready")]
    );
    let reopened: Vec<_> = report
        .board_entries
        .iter()
        .filter(|entry| entry.kind == BoardEntryKind::TaskReopened)
        .map(|entry| entry.target.as_deref())
        .collect();
    assert_eq!(reopened, [Some(A)]);
}

#[tokio::test]
async fn simultaneous_distinct_corrections_or_broadcast_reach_their_recipients() {
    for (initial, expected_a, expected_b) in [
        (
            vec![(Some(A), PRIVATE_A), (Some(B), PRIVATE_B)],
            PRIVATE_A,
            PRIVATE_B,
        ),
        (vec![(None, BROADCAST)], BROADCAST, BROADCAST),
    ] {
        let (fixture, report) = drive(FirstRound::Green, &initial, &[], 3).await;
        assert_eq!(report.outcome, SwarmOutcome::Verified);
        assert_eq!(fixture.worker_rounds(A), [1, 2]);
        assert_eq!(fixture.worker_rounds(B), [1, 2]);
        assert_eq!(fixture.received(A), [(2, expected_a.to_owned())]);
        assert_eq!(fixture.received(B), [(2, expected_b.to_owned())]);
        fixture.assert_scoped();
    }
}

#[tokio::test]
async fn later_target_during_repair_cannot_verify_with_only_the_earlier_worker() {
    for rounds in [2, 3] {
        let (fixture, report) = drive(
            FirstRound::Green,
            &[(Some(A), PRIVATE_A)],
            &[(Some(B), PRIVATE_B)],
            rounds,
        )
        .await;
        assert_eq!(fixture.worker_rounds(A), [1, 2]);
        assert_eq!(fixture.received(A), [(2, PRIVATE_A.to_owned())]);
        if rounds == 2 {
            assert_eq!(report.outcome, SwarmOutcome::MaxRoundsReached { rounds });
            assert_eq!(fixture.worker_rounds(B), [1]);
            assert!(fixture.received(B).is_empty());
        } else {
            assert_eq!(report.outcome, SwarmOutcome::Verified);
            assert_eq!(fixture.worker_rounds(B), [1, 3]);
            assert_eq!(fixture.received(B), [(3, PRIVATE_B.to_owned())]);
            assert_eq!(report.checks[0].output, "ready:a/ready:b");
        }
        fixture.assert_scoped();
    }
}

#[tokio::test]
async fn later_broadcast_and_target_do_not_replay_an_earlier_private_correction() {
    let (fixture, report) = drive(
        FirstRound::Green,
        &[(Some(A), PRIVATE_A)],
        &[(None, BROADCAST), (Some(B), PRIVATE_B)],
        3,
    )
    .await;
    assert_eq!(report.outcome, SwarmOutcome::Verified);
    assert_eq!(fixture.worker_rounds(A), [1, 2, 3]);
    assert_eq!(fixture.worker_rounds(B), [1, 3]);
    assert_eq!(
        fixture.received(A),
        [(2, PRIVATE_A.to_owned()), (3, BROADCAST.to_owned())]
    );
    assert_eq!(
        fixture.received(B),
        [(3, BROADCAST.to_owned()), (3, PRIVATE_B.to_owned())]
    );
    assert_eq!(
        fixture.queued_to_live_mail.lock().unwrap().as_slice(),
        [BROADCAST]
    );
    assert_eq!(report.checks[0].output, "ready:a:shared/ready:shared:b");
    fixture.assert_scoped();
}

#[tokio::test]
async fn real_check_or_blocking_review_still_reopens_all_despite_a_targeted_correction() {
    for gate in [FirstRound::FailedCheck, FirstRound::BlockingReview] {
        let (fixture, report) = drive(gate, &[(Some(A), PRIVATE_A)], &[], 3).await;
        assert_eq!(report.outcome, SwarmOutcome::Verified);
        assert_eq!(fixture.worker_rounds(A), [1, 2]);
        assert_eq!(fixture.worker_rounds(B), [1, 2]);
        assert_eq!(fixture.received(A), [(2, PRIVATE_A.to_owned())]);
        assert!(fixture.received(B).is_empty());
        assert_eq!(report.checks[0].output, "ready:a/ready");
        let checks = fixture.checks.lock().unwrap();
        let expected = if gate == FirstRound::FailedCheck {
            CheckStatus::Failed
        } else {
            CheckStatus::Passed
        };
        assert_eq!(checks[0].status, expected);
        assert_eq!(checks[1].status, CheckStatus::Passed);
        fixture.assert_scoped();
    }
}
