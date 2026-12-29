//! Regression on the trusted, public scheduler path. No models or subprocesses:
//! the ordinary fixture writes a.txt, supplies a passing check and votes yes.
use super::{
    base_request, default_assignments, run_swarm_to_completion, start_swarm_with_backend,
    CheckStatus, SwarmEvent, SwarmOutcome, SwarmPreset, VoteAloneBackend,
};
use crate::swarm::SwarmReport;
use std::{fs, path::Path, sync::Arc};

async fn run(root: &Path) -> (SwarmReport, Vec<SwarmEvent>) {
    let backend = VoteAloneBackend {
        always_approve: true,
        check_status: CheckStatus::Passed,
        fail_first_check_only: false,
        empty_checks: false,
        review_calls: 0.into(),
        verify_calls: 0.into(),
    };
    let preset = SwarmPreset::Eco;
    let handle = start_swarm_with_backend(
        base_request(root, "edit ordinary fixture file"),
        preset,
        preset.default_limits(),
        default_assignments("fixture"),
        Arc::new(backend),
    )
    .unwrap();
    run_swarm_to_completion(handle).await.unwrap()
}

#[tokio::test]
async fn incomplete_file_walk_never_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let edited = root.join("a.txt");

    // A complete, small workspace with the same worker/check/reviewer succeeds.
    let (small, _) = run(root).await;
    assert_eq!(small.outcome, SwarmOutcome::Verified);
    assert_eq!(small.last_reviewed_round, Some(1));
    assert_eq!(fs::read_to_string(&edited).unwrap(), "round 1\n");

    // Use the actual file-count limit, not a test-only scheduler or cutoff.
    // Exactly 10,000 ordinary empty files sort before the worker's a.txt.
    for n in 0..10_000 {
        fs::File::create(root.join(format!("0-{n}"))).unwrap();
    }
    fs::write(&edited, "pre-existing user edit").unwrap();
    let (baseline, initial_events) = run(root).await;
    let retained = fs::read_to_string(&edited).unwrap();

    // Start again with exactly 10,000 files. The worker's real edit creates
    // the first omitted file; an empty partial diff must not go to review.
    fs::remove_file(&edited).unwrap();
    let (current, current_events) = run(root).await;
    assert_eq!(fs::read_to_string(edited).unwrap(), "round 1\n");
    assert!(
        matches!(&baseline.outcome, SwarmOutcome::Blocked { reason }
            if reason.contains("baseline") && reason.contains("limit") && reason.contains("10000"))
            && matches!(&current.outcome, SwarmOutcome::Blocked { reason }
                if reason.contains("current") && reason.contains("limit") && reason.contains("10000")),
        "limited baseline: {:?}; limited current snapshot: {:?}",
        baseline.outcome,
        current.outcome
    );
    assert_eq!(retained, "pre-existing user edit");
    assert_eq!(baseline.rounds_completed, 0);
    assert_eq!(baseline.usage.total_tokens, 0);
    assert!(baseline.checks.is_empty());
    assert_eq!(baseline.last_reviewed_round, None);
    assert!(!initial_events
        .iter()
        .any(|e| matches!(e, SwarmEvent::Planned { .. })));
    assert_eq!(current.rounds_completed, 1);
    assert_eq!(current.checks.len(), 1);
    assert_eq!(current.checks[0].status, CheckStatus::Passed);
    assert_eq!(current.last_reviewed_round, None);
    assert!(!current_events
        .iter()
        .any(|e| matches!(e, SwarmEvent::ReviewCompleted { .. })));
}
