//! No operator service or account is activated by these scope and rejection tests.
use super::super::MAX_FILE_BYTES;
use super::*;

#[test]
fn fixed_oms_login_manifest_is_one_existing_slot_and_no_other_authority() {
    use crate::swarm::ProjectSelection;
    let path = fixed_login::PATH.to_owned();
    let recipe = BuiltinProjectCheck::oms_login();
    let exact = ProjectSelection::new(vec![path.clone()]).unwrap();
    assert!(exact.supports_oms_login_manifest());
    assert_eq!(recipe.path(), path);
    assert!(recipe.is_oms_login());
    assert!(recipe
        .planned()
        .command
        .contains(BuiltinProjectCheck::OMS_LOGIN_BASE));
    assert!(recipe.javascript_oracle().is_none());
    assert!(exact
        .clone()
        .with_builtin_checks(vec![recipe.clone()])
        .is_ok());
    assert!(exact
        .with_builtin_checks(vec![recipe.clone(), recipe.clone()])
        .is_err());
    for alternate in [
        ProjectSelection::new(vec!["elsewhere/prefs.rs".into()]).unwrap(),
        ProjectSelection::new(vec![path.clone(), "other.rs".into()]).unwrap(),
        ProjectSelection::with_manifest(vec![], vec![path.clone()], vec![], vec![]).unwrap(),
        ProjectSelection::with_manifest(vec![path.clone()], vec![], vec![path.clone()], vec![])
            .unwrap(),
        ProjectSelection::with_manifest(vec![path.clone()], vec![], vec![], vec![path.clone()])
            .unwrap(),
    ] {
        assert!(!alternate.supports_oms_login_manifest());
        assert!(alternate.with_builtin_checks(vec![recipe.clone()]).is_err());
    }
    let additional = ProjectSelection::new(vec![path, "a.json".into()]).unwrap();
    assert!(additional
        .clone()
        .with_builtin_checks(vec![
            recipe,
            BuiltinProjectCheck::json("a.json".into()).unwrap()
        ])
        .is_err());
    // JSON/pure JS scopes must not require this optional native service.
    assert!(additional
        .with_builtin_json_checks(vec!["a.json".into()])
        .unwrap()
        .preflight_builtin_worker()
        .is_ok());
}

fn fixed_fixture_slot() -> BTreeMap<String, Version> {
    let text = include_str!("../fixtures/oms_login_v1_public_prefs.rs.txt");
    BTreeMap::from([(
        fixed_login::PATH.to_owned(),
        Version {
            id: 1,
            number: 0,
            bytes: Some(text.to_owned()),
            executable: false,
            mode_change_allowed: false,
            deletion_allowed: false,
        },
    )])
}

#[test]
fn fixed_oms_login_requires_both_revision_and_whole_tree_digest() {
    use super::super::{tree_digest, HostVersionIndex};
    let mut files = fixed_fixture_slot();
    let version = HostVersionIndex::capture(7, &files);
    let approved = tree_digest(&files);
    files.get_mut(fixed_login::PATH).unwrap().bytes = Some("different selection".into());
    let different = tree_digest(&files);
    assert_ne!(approved, different);
    assert!(version.matches_tree(7, &approved));
    assert!(!version.matches_tree(8, &approved));
    assert!(!version.matches_tree(7, &different));
    assert!(!version.matches_tree(8, &different));
}

#[test]
fn fixed_oms_login_baseline_must_be_actual_pinned_file_or_known_negative() {
    let path = fixed_login::PATH;
    let mut files = fixed_fixture_slot();
    assert!(check_oms_login_baseline(&files).is_ok());
    let normal = files[path].bytes.as_deref().unwrap();
    let line = "        providers::set_startup_preference(namespace);";
    assert_eq!(normal.matches(line).count(), 1);
    let negative = normal.replace(
        line,
        "        drop(namespace); // #195 synthetic loss of startup preference",
    );
    files.get_mut(path).unwrap().bytes = Some(negative);
    assert!(check_oms_login_baseline(&files).is_ok());
    files.get_mut(path).unwrap().bytes = Some("a freshly edited private revision".into());
    assert!(check_oms_login_baseline(&files).is_err());
    // Edits to an admitted leaf are not required to be identical to the
    // original. They are still the ONLY bytes the worker can receive.
    assert_eq!(
        oms_login_source(&files).unwrap(),
        "a freshly edited private revision"
    );
    let original = fixed_fixture_slot();
    for change in 0..6 {
        let mut files = original.clone();
        let file = files.get_mut(path).unwrap();
        match change {
            0 => file.executable = true,
            1 => file.deletion_allowed = true,
            2 => file.mode_change_allowed = true,
            3 => file.bytes = None,
            4 => file.bytes = Some("X".repeat(MAX_FILE_BYTES + 1)),
            _ => {
                files.insert("other.rs".into(), original[path].clone());
            }
        }
        assert!(oms_login_source(&files).is_err());
        assert!(check_oms_login_baseline(&files).is_err());
    }
}

#[test]
fn only_fixed_oms_login_has_a_separate_bounded_execution_not_launch_deadline() {
    let now = Instant::now();
    let launch = now + Duration::from_secs(3);
    let fixed = BuiltinProjectCheck::oms_login();
    assert_eq!(
        fixed.execution_deadline(now, launch),
        now + Duration::from_secs(48 * 60)
    );
    let json = BuiltinProjectCheck::json("a.json".into()).unwrap();
    let js =
        BuiltinProjectCheck::javascript("a.js".into(), r#"[{"input":1,"expected":1}]"#).unwrap();
    for regular in [json, js] {
        assert_eq!(regular.execution_deadline(now, launch), launch);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_oms_login_replaced_original_is_not_the_pinned_project_before_any_allowlist_read() {
    let parent = tempfile::tempdir().unwrap();
    let chosen = parent.path().join("chosen");
    std::fs::create_dir_all(&chosen).unwrap();
    let placement = storage::ProjectPlacement::for_project(&chosen).unwrap();
    assert!(placement.check_original(&chosen).is_ok());
    let original_id = placement.original_identity().unwrap();
    std::fs::rename(&chosen, parent.path().join("old")).unwrap();
    std::fs::create_dir_all(&chosen).unwrap();
    assert_eq!(placement.original_identity().unwrap(), original_id);
    let replacement = storage::open_absolute_directory(&chosen).unwrap();
    assert_ne!(storage::dir_identity(&replacement).unwrap(), original_id);
    // The very same helper used at the wire callback and acceptance fails
    // on the pinned identity first, independent of whether the replacement
    // directory is itself separately registered by the operator.
    assert!(check_oms_login_origin(&placement)
        .unwrap_err()
        .to_string()
        .contains("directory identity changed"));
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_oms_login_stale_source_consent_and_fixture_cannot_start_or_be_evidence() {
    use crate::swarm::project_tree::{retention, storage::ProjectPlacement};
    let root = tempfile::tempdir().unwrap();
    let mut tree = PrivateProjectWorktree::from_confirmed_snapshot(
        fixed_fixture_slot(),
        ProjectGate::new(),
        ProjectPlacement::for_project(root.path()).unwrap(),
    )
    .unwrap();
    let recipe = BuiltinProjectCheck::oms_login();
    tree.builtin_checks = vec![recipe.clone()];
    let token = CancellationToken::new();
    let current_file = oms_login_source(&tree.files).unwrap();
    let source = (
        crate::swarm::project_tree::digest(current_file.as_bytes()),
        current_file.len(),
    );
    let current_tree = tree.tree_sha256();
    for reason in [
        "source", "run", "snapshot", "revision", "session", "retired", "launch", "runtime",
    ] {
        let mut job = tree.prepare_check_job(&token).unwrap();
        let session = CancellationToken::new();
        if reason == "retired" {
            session.cancel();
        }
        job.session = (reason != "session").then_some(session);
        let recent = Instant::now();
        let ended = recent - Duration::from_secs(1);
        let future = recent + Duration::from_secs(60);
        let permit = BuiltinCheckPermit {
            owner: if reason == "run" {
                ProjectGate::new()
            } else {
                Arc::clone(&tree.owner)
            },
            revision: u64::from(reason == "revision"),
            digest: if reason == "snapshot" {
                "other".into()
            } else {
                current_tree.clone()
            },
            fixed_source: Some(if reason == "source" {
                ("wrong raw hash".into(), source.1)
            } else {
                source.clone()
            }),
            recipe: recipe.clone(),
            launch_until: if reason == "launch" { ended } else { future },
            deadline: CheckDeadline::new(if reason == "runtime" {
                ended
            } else {
                recent + BuiltinProjectCheck::OMS_LOGIN_MAX_RUNTIME
            }),
        };
        assert!(run_builtin_check(job, permit, &token).is_err(), "{reason}");
    }
    // Labels and passing status can be copied by a synthetic or JSON
    // fixture; neither carries the enrolled authority.
    for evidence in [
        ProjectCheckEvidence::SyntheticTypedFixture,
        ProjectCheckEvidence::BuiltinHostChecks,
    ] {
        let planned = recipe.planned();
        let wrong = CompletedProjectCheck {
            owner: Arc::clone(&tree.owner),
            revision: tree.revision,
            digest: current_tree.clone(),
            session: Some(CancellationToken::new()),
            operation: token.clone(),
            deadline: Some(CheckDeadline::new(Instant::now() + Duration::from_secs(30))),
            retention: retention::CheckRetention::default(),
            evidence,
            checks: vec![CheckRecord {
                name: planned.name,
                command: planned.command,
                status: CheckStatus::Passed,
                exit_code: None,
                output: "synthetic fixture, never application evidence".into(),
                duration_ms: 0,
            }],
        };
        assert!(tree.accept_check_job(wrong, &token).is_err());
    }
}
