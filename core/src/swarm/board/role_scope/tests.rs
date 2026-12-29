use super::*;
use crate::swarm::{BoardEntryKind, NewBoardEntry, ReviewFinding};
use serde_json::json;

fn task() -> PlannedTask {
    PlannedTask {
        id: "b".into(),
        worker_name: "worker_b".into(),
        title: "fix requested".into(),
        instructions: "edit only owned".into(),
        context_files: vec!["shared.json".into()],
        owned_files: vec!["b.js".into()],
    }
}

fn finding(file: Option<&str>, text: &str) -> ReviewFinding {
    ReviewFinding {
        id: "F1".into(),
        severity: FindingSeverity::Blocking,
        file: file.map(ToOwned::to_owned),
        summary: text.into(),
        suggestion: Some(format!("repair {text}")),
    }
}

fn verdict(findings: Vec<ReviewFinding>) -> ReviewVerdict {
    ReviewVerdict {
        approved: findings.is_empty(),
        summary: "PRIVATE_MAIN_REVIEW_TRANSCRIPT".into(),
        findings,
    }
}

fn handoff(from: &str, note: &str) -> NewBoardEntry {
    NewBoardEntry {
        round: 1,
        author: from.into(),
        role: SwarmRole::Worker,
        target: None,
        task_id: Some(format!("{from}_task")),
        kind: BoardEntryKind::Handoff,
        summary: note.into(),
        detail: None,
    }
}

#[test]
fn mapped_check_and_review_use_only_assigned_files_never_raw_check_or_oracle() {
    let board = MessageBoard::new();
    let recipes = [BuiltinProjectCheck::javascript(
        "b.js".into(),
        r#"[{"input":"SENSITIVE_INPUT","expected":"SENSITIVE_EXPECTED"}]"#,
    )
    .unwrap()];
    let check = recipes[0].planned();
    let record = CheckRecord {
        name: check.name,
        command: check.command,
        status: CheckStatus::Failed,
        exit_code: Some(1),
        output: "SENSITIVE_OUTPUT".into(),
        duration_ms: 3,
    };
    board.record_round_scope(
        1,
        &verdict(vec![
            finding(Some("b.js"), "use both operands"),
            finding(Some("hidden"), "SENSITIVE_NEIGHBOR"),
        ]),
        &[&record],
    );
    let notes = board.foreign_worker_notes(&task(), 2, &[], &recipes);
    notes.require_actionable_repair(true).unwrap();
    let text = serde_json::to_string(&notes.failures).unwrap();
    for expected in [
        "use both operands",
        "failed_check",
        "independent_review",
        "JavaScript",
        "b.js",
    ] {
        assert!(text.contains(expected));
    }
    for private in [
        "SENSITIVE",
        "PRIVATE_MAIN_REVIEW_TRANSCRIPT",
        "sha256",
        "hidden",
    ] {
        assert!(!text.contains(private));
    }
    assert!(board
        .foreign_worker_notes(&task(), 3, &[], &recipes)
        .require_actionable_repair(true)
        .is_err());
}

#[test]
fn absent_or_unscoped_independent_evidence_blocks_instead_of_charging_a_blind_retry() {
    let board = MessageBoard::new();
    for findings in [
        vec![finding(Some("other.json"), "not for b")],
        vec![
            finding(Some("b.js"), "local"),
            finding(None, "project-wide"),
        ],
    ] {
        board.record_round_scope(1, &verdict(findings), &[]);
        let notes = board.foreign_worker_notes(&task(), 2, &[], &[]);
        assert!(notes.require_actionable_repair(true).is_err());
        notes.require_actionable_repair(false).unwrap();
    }
}

#[test]
fn approved_native_multi_input_failure_never_blames_the_primary_or_shares_private_cases() {
    let b = task();
    let a = PlannedTask {
        id: "a".into(),
        worker_name: "worker_a".into(),
        owned_files: vec!["a.awk".into()],
        ..b.clone()
    };
    let tasks = [a, b];
    let spec = json!({"program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
        "argv":["-f","/work/a.awk"],"cwd":"/work","inputs":["a.awk","b.js"],"runtime":[],
        "cases":[{"stdin":"PRIVATE_INPUT","expected_stdout":"PRIVATE_ORACLE"}],"timeout_ms":1000});
    let recipes =
        [BuiltinProjectCheck::approved_native("a.awk".into(), &spec.to_string()).unwrap()];
    let planned = recipes[0].planned();
    let fail = CheckRecord {
        name: planned.name,
        command: planned.command,
        status: CheckStatus::Failed,
        exit_code: None,
        output: "PRIVATE_PROCESS_OUTPUT".into(),
        duration_ms: 1,
    };
    assert!(localized_repair_tasks(&tasks, &verdict(vec![]), &[&fail], &recipes).is_err());
    let review = verdict(vec![finding(Some("b.js"), "Fix the file-specific defect")]);
    assert_eq!(
        localized_repair_tasks(&tasks, &review, &[&fail], &recipes).unwrap(),
        HashSet::from(["b".into()])
    );
    let board = MessageBoard::new();
    board.record_round_scope(1, &review, &[&fail]);
    let owner = board.foreign_worker_notes(&tasks[1], 2, &[], &recipes);
    owner.require_actionable_repair(true).unwrap();
    let notes = serde_json::to_string(&owner.failures).unwrap();
    assert!(
        notes.contains("file-specific") && !notes.contains("PRIVATE") && !notes.contains("a.awk")
    );
    assert!(board
        .foreign_worker_notes(&tasks[0], 2, &[], &recipes)
        .require_actionable_repair(true)
        .is_err());
}

#[test]
fn unread_authentic_handoff_requires_shared_files_and_never_replays_or_copies_neighbor_context() {
    let board = MessageBoard::new();
    let correct = board.post_worker_handoff(
        handoff("worker_a", "SENSITIVE_PREDECESSOR_FREE_TEXT"),
        &["private_a".into(), "shared.json".into()],
    );
    board.post_worker_handoff(
        handoff("worker_c", "SECRET_UNRELATED"),
        &["private_c".into()],
    );
    board.post(handoff("worker_a", "SECRET_UNBOUND"));
    let unread = board.drain_worker_input("worker_b", "b");
    let notes = board.foreign_worker_notes(&task(), 1, &unread, &[]);
    let handoffs = serde_json::to_value(notes.handoffs).unwrap();
    assert_eq!(handoffs.as_array().unwrap().len(), 1);
    assert_eq!(handoffs[0]["round"], 1);
    assert_eq!(handoffs[0]["from"], "worker_a");
    assert_eq!(handoffs[0]["shared_files"], json!(["shared.json"]));
    let actual = handoffs.to_string();
    for private in ["SENSITIVE", "SECRET", "private_a", "private_c"] {
        assert!(!actual.contains(private));
    }
    assert!(actual.contains("current selected file contents"));
    let mut wrong = correct;
    wrong.summary = "SECRET_REPLACEMENT".into();
    assert!(board
        .foreign_worker_notes(&task(), 1, &[wrong], &[])
        .handoffs
        .is_empty());
    assert!(board
        .foreign_worker_notes(&task(), 1, &board.drain_worker_input("worker_b", "b"), &[])
        .handoffs
        .is_empty());
}

#[test]
fn when_every_failure_has_an_owner_do_not_retry_an_unrelated_foreign_worker() {
    let b = task();
    let a = PlannedTask {
        id: "a".into(),
        worker_name: "worker_a".into(),
        owned_files: vec!["a.json".into()],
        ..b.clone()
    };
    let tasks = [a, b];
    let recipe = BuiltinProjectCheck::json("a.json".into()).unwrap();
    let planned = recipe.planned();
    let mut check = CheckRecord {
        name: planned.name,
        command: planned.command,
        status: CheckStatus::Failed,
        exit_code: Some(1),
        output: "do not forward raw".into(),
        duration_ms: 1,
    };
    let ok = verdict(vec![]);
    let recipes = [recipe];
    assert_eq!(
        localized_repair_tasks(&tasks, &ok, &[&check], &recipes).unwrap(),
        HashSet::from(["a".into()])
    );
    assert_eq!(
        localized_repair_tasks(
            &tasks,
            &verdict(vec![finding(Some("b.js"), "repair b")]),
            &[&check],
            &recipes
        )
        .unwrap(),
        HashSet::from(["a".into(), "b".into()])
    );
    assert!(localized_repair_tasks(
        &tasks,
        &verdict(vec![finding(None, "global")]),
        &[&check],
        &recipes
    )
    .is_err());
    check.command.push_str(" unknown");
    assert!(localized_repair_tasks(&tasks, &ok, &[&check], &recipes).is_err());
}
