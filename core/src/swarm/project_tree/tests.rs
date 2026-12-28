use super::*;
use crate::agent::{AgentState, UiKind};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::MiddlewareActivation;
use crate::session::{client::Conversation, store::SessionStore};
use crate::swarm::{CheckStatus, ReviewVerdict, SwarmHostIntake};
use std::path::Path;
use std::time::{Duration, Instant};

fn session(root: &Path) -> Conversation {
    let agent = AgentState::new(LlmClient::new_null(), root)
        .with_policy(Policy::workspace_write([root.to_owned()]))
        .with_ui_kind(&UiKind::Cli)
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        })
        .with_session_store(Arc::new(SessionStore::in_memory()));
    Conversation::spawn_unchecked(agent)
}
fn expiry() -> Instant {
    Instant::now() + Duration::from_secs(20)
}
fn admit(
    host: &mut SwarmHostIntake,
    convo: &Conversation,
    names: &[&str],
) -> PrivateProjectWorktree {
    let offer = host
        .prepare_project_worktree(
            convo,
            ProjectSelection::new(names.iter().map(|s| (*s).to_owned()).collect()).unwrap(),
        )
        .unwrap();
    let code = offer.code().to_owned();
    host.confirm_project_worktree(offer, &code, convo, expiry())
        .unwrap()
}
fn observe(tree: &PrivateProjectWorktree, names: &[&str]) -> ProjectObservation {
    tree.observe(&names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
        .unwrap()
}
fn edit(file: &ProjectFile, replacement: &str) -> ProjectEdit {
    ProjectEdit {
        name: file.name.clone(),
        file_id: file.file_id,
        version: file.version,
        before_sha256: file.sha256.clone(),
        text: Some(replacement.to_owned()),
        executable: None,
    }
}

struct FileCheck {
    name: &'static str,
    expected: &'static str,
    visited: Option<std::path::PathBuf>,
}
impl ProjectLocalVerifier for FileCheck {
    fn verify(
        &mut self,
        input: &mut ProjectCheckInput<'_>,
        cancel: &ProjectCheckCancellation<'_>,
    ) -> Result<Vec<CheckRecord>> {
        ensure!(!cancel.is_cancelled(), "fixture cancelled");
        self.visited = Some(input.fixture_source_path().to_owned());
        let passed = input.read_selected(self.name)? == Some(self.expected);
        Ok(vec![CheckRecord {
            name: "compare selected private file bytes".into(),
            command: "native fixture read and equality assertion".into(),
            status: if passed {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            },
            exit_code: Some(if passed { 0 } else { 1 }),
            output: "synthetic check result".into(),
            duration_ms: 0,
        }])
    }
}
fn approved_verdict() -> ReviewVerdict {
    ReviewVerdict {
        approved: true,
        summary: "inert independent comparison".into(),
        findings: Vec::new(),
    }
}

/// Exercise the release intake/offer/confirmation boundary without activating
/// the external verifier or any provider. The oracle below is test-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn approved_native_exact_scope_is_visible_only_locally_and_stale_or_synthetic_is_rejected() {
    use crate::swarm::native_disclosure::{
        builtin_check as disclose_check, project_scope, quoted_path_text,
    };
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let inputs = ["rules.awk", "data.txt"];
    for path in [inputs[0], inputs[1], "neighbor.txt"] {
        std::fs::write(root.join(path), format!("private bytes of {path}")).unwrap();
    }
    let chosen = ProjectSelection::new(vec![
        "rules.awk".into(),
        "data.txt".into(),
        "neighbor.txt".into(),
    ])
    .unwrap();
    let json = serde_json::json!({
        "program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
        "argv":["-f","/work/rules.awk"],"cwd":"/work","inputs":inputs,
        "runtime":[{"path":"/usr/lib/x86_64-linux-gnu/libc.so.6","mount":"/lib/x86_64-linux-gnu/libc.so.6","sha256":"1".repeat(64)}],
        "cases":[{"stdin":"hidden input\n", "expected_stdout":"HIDDEN_EXPECTED\n"}], "timeout_ms":1500
    });
    let recipe =
        builtin_check::BuiltinProjectCheck::approved_native("rules.awk".into(), &json.to_string())
            .unwrap();
    let canonical = quoted_path_text(recipe.native_manifest().unwrap().0);
    let plan = recipe.planned();
    let selected = chosen.with_builtin_checks(vec![recipe.clone()]).unwrap();
    let mut convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let project = host.prepare_project_worktree(&convo, selected).unwrap();
    let text = project_scope(&project, None).join("\n");
    assert!(
        text.contains(&canonical)
            && text.contains("does not authorize launching the declared program")
    );
    assert!(!text.contains("private bytes"));
    assert!(text.contains("read and rehash the displayed installed ELF program and runtime files"));
    let code = project.code().to_owned();
    let mut tree = host
        .confirm_project_worktree(project, &code, &convo, expiry())
        .unwrap();
    let offer = host
        .prepare_builtin_project_check(&convo, &tree, recipe.clone())
        .unwrap();
    let lines = disclose_check(&offer).join("\n");
    assert!(
        !lines.contains("read and rehash the displayed installed ELF program and runtime files")
    );
    assert!(lines.contains(&canonical) && lines.contains(&tree.tree_sha256()));
    for path in inputs {
        assert!(lines.contains(&format!("Frozen native input {}", quoted_path_text(path))));
        assert!(lines.contains(&digest(format!("private bytes of {path}").as_bytes())));
    }
    assert!(!lines.contains("neighbor.txt") && !lines.contains("private bytes"));
    assert!(!plan.command.contains("HIDDEN_EXPECTED"));
    let cancel = CancellationToken::new();
    assert!(host
        .confirm_builtin_project_check(&convo, &tree, offer, "incorrect", expiry(), &cancel)
        .is_err());

    let stale = host
        .prepare_builtin_project_check(&convo, &tree, recipe)
        .unwrap();
    let code = stale.code().to_owned();
    let files = observe(&tree, &["data.txt"]);
    let updated = edit(&files.files()[0], "updated immutable version");
    tree.accept_edits(files, vec![updated], &cancel).unwrap();
    assert!(host
        .confirm_builtin_project_check(&convo, &tree, stale, &code, expiry(), &cancel)
        .is_err());
    // A synthetic fixture can copy the public names but cannot have native provenance.
    let mut check = FileCheck {
        name: "rules.awk",
        expected: "private bytes of rules.awk",
        visited: None,
    };
    let mut synthetic = tree
        .prepare_check_job(&cancel)
        .unwrap()
        .run_fixture(&mut check, &cancel, None, None)
        .unwrap();
    synthetic.checks[0].name = plan.name;
    synthetic.checks[0].command = plan.command;
    assert_eq!(
        synthetic.evidence,
        ProjectCheckEvidence::SyntheticTypedFixture
    );
    assert!(tree.accept_check_job(synthetic, &cancel).is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("data.txt")).unwrap(),
        "private bytes of data.txt"
    );
    convo.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn approved_native_rejects_every_execute_bit_on_exact_declared_inputs_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let declared = ["rules.awk", "support.txt"];
    let names = ["rules.awk", "support.txt", "ordinary.txt"];
    for path in names {
        std::fs::write(root.join(path), "inert fixture").unwrap();
    }
    let set_mode = |path: &str, mode| {
        std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for path in names {
        set_mode(path, 0o600);
    }
    let recipe = builtin_check::BuiltinProjectCheck::approved_native(
        "rules.awk".into(),
        &serde_json::json!({
            "program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
            "argv":["-f","/work/rules.awk"],"cwd":"/work","inputs":declared,
            "runtime":[],"cases":[{"stdin":"2","expected_stdout":"4"}],"timeout_ms":1000
        })
        .to_string(),
    )
    .unwrap();
    let selection = ProjectSelection::new(names.map(str::to_owned).to_vec())
        .unwrap()
        .with_builtin_checks(vec![recipe])
        .unwrap();
    let mut convo = session(&root);
    let mut host = SwarmHostIntake::default();
    for path in declared {
        for bit in [0o100, 0o010, 0o001] {
            set_mode(path, 0o600 | bit);
            let offer = host
                .prepare_project_worktree(&convo, selection.clone())
                .unwrap();
            let code = offer.code().to_owned();
            let denied = host.confirm_project_worktree(offer, &code, &convo, expiry());
            assert!(
                denied
                    .err()
                    .is_some_and(|e| e.to_string().contains("no executable bits")),
                "{path} with execute bit {bit:o} must be refused"
            );
            set_mode(path, 0o600);
        }
    }
    // The neighboring file is selected for ordinary edits, but is NOT an
    // input to the native case. Its normal Git-mode projection is unchanged.
    for bit in [0o100, 0o010, 0o001] {
        set_mode("ordinary.txt", 0o600 | bit);
        let offer = host
            .prepare_project_worktree(&convo, selection.clone())
            .unwrap();
        let code = offer.code().to_owned();
        let tree = host
            .confirm_project_worktree(offer, &code, &convo, expiry())
            .unwrap();
        assert_eq!(
            observe(&tree, &["ordinary.txt"]).files()[0].executable,
            bit == 0o100
        );
        assert_eq!(
            std::fs::metadata(root.join("ordinary.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600 | bit
        );
    }
    convo.shutdown().await;
}

#[tokio::test]
async fn project_worktree_admission_compare_commit_and_export_leave_dirty_original_alone() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("alpha.rs"),
        "fn before() {}\r\n// dirty before swarm",
    )
    .unwrap();
    std::fs::write(root.join("beta.txt"), "original\n").unwrap();
    std::fs::write(root.join(".env"), "INERT_PRIVATE_FIXTURE_DO_NOT_COPY").unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let mut tree = admit(&mut host, &convo, &["alpha.rs", "beta.txt"]);
    let private_before = tree.disk.host_root().to_owned();
    assert_ne!(private_before, root);
    assert_eq!(
        std::fs::read_to_string(private_before.join("alpha.rs")).unwrap(),
        "fn before() {}\r\n// dirty before swarm"
    );
    assert!(!private_before.join(".env").exists());
    assert!(tree.observe(&[".env".into()]).is_err());
    let stale = observe(&tree, &["alpha.rs"]);
    let alpha = observe(&tree, &["alpha.rs"]);
    let beta = observe(&tree, &["beta.txt"]);
    // An outside human edit to the original is not proposed to the private tree.
    std::fs::write(root.join("alpha.rs"), "concurrent editor work\n").unwrap();
    let proposal = edit(&alpha.files()[0], "fn after() {}\r\n// dirty before swarm");
    let cancel = CancellationToken::new();
    let receipt = tree.accept_edits(alpha, vec![proposal], &cancel).unwrap();
    assert_eq!(receipt.revision, 1);
    assert_eq!(receipt.changed_files, vec!["alpha.rs"]);
    assert!(
        private_before.is_dir(),
        "unproven cleanup ownership requires retention"
    );
    let old = edit(&stale.files()[0], "stale overwrite must not happen");
    assert!(tree.accept_edits(stale, vec![old], &cancel).is_err());
    let disjoint = edit(&beta.files()[0], "");
    assert_eq!(
        tree.accept_edits(beta, vec![disjoint], &cancel)
            .unwrap()
            .revision,
        2
    );
    assert_eq!(
        std::fs::read_to_string(root.join("alpha.rs")).unwrap(),
        "concurrent editor work\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("beta.txt")).unwrap(),
        "original\n"
    );

    assert_review_export(&tree, &mut host, &convo, &root);
}

fn assert_review_export(
    tree: &PrivateProjectWorktree,
    host: &mut SwarmHostIntake,
    convo: &Conversation,
    root: &Path,
) {
    let cancel = CancellationToken::new();
    let review = tree.review_input().unwrap();
    assert_eq!(review.changed_files(), &["alpha.rs", "beta.txt"]);
    assert!(review.patch().contains("-fn before() {}\r\n"));
    assert!(review.patch().contains("+fn after() {}\r\n"));
    assert!(review.patch().contains("\\ No newline at end of file"));
    assert!(!review.patch().contains("concurrent editor work"));
    assert!(!review.patch().contains("INERT_PRIVATE_FIXTURE"));
    let mut checker = FileCheck {
        name: "alpha.rs",
        expected: "fn after() {}\r\n// dirty before swarm",
        visited: None,
    };
    let checked = tree.verify_current(&mut checker, &cancel).unwrap();
    let verified_root = checker.visited.as_deref().unwrap();
    assert_ne!(verified_root, tree.disk.host_root());
    assert!(
        verified_root.is_dir(),
        "verification source is retained when cleanup identity is unproven"
    );
    let accepted =
        crate::swarm::orchestrator::project_execution::AcceptedIndependentReview::fixture(
            review,
            approved_verdict(),
        );
    let reviewed = tree.accept_review(accepted, checked).unwrap();
    let offer = host
        .prepare_project_patch_export(convo, tree, &reviewed)
        .unwrap();
    let expected = offer.patch().to_owned();
    assert!(host
        .confirm_project_patch_export(convo, tree, offer, "wrong", expiry())
        .is_err());
    // No original file changes when an export confirmation is declined.
    assert_eq!(
        std::fs::read_to_string(root.join("alpha.rs")).unwrap(),
        "concurrent editor work\n"
    );
    assert!(host.can_retry_project_patch_export(convo, tree, &reviewed));
    host.cancel_project_patch_export();
    assert!(host.can_retry_project_patch_export(convo, tree, &reviewed));
    assert_existing_export_destination_is_not_replaced(tree, host, convo, &reviewed);
    assert!(host.can_retry_project_patch_export(convo, tree, &reviewed));
    let offer = host
        .prepare_project_patch_export(convo, tree, &reviewed)
        .unwrap();
    let code = offer.code().to_owned();
    let patch = host
        .confirm_project_patch_export(convo, tree, offer, &code, expiry())
        .unwrap();
    assert_eq!(patch.text(), expected);
    assert_eq!(patch.sha256(), digest(expected.as_bytes()));
    assert_eq!(
        std::fs::read(patch.destination()).unwrap(),
        expected.as_bytes()
    );
    assert!(!patch.destination().starts_with(root));
    assert!(!host.can_retry_project_patch_export(convo, tree, &reviewed));
    assert!(host
        .prepare_project_patch_export(convo, tree, &reviewed)
        .is_err());
    patch.discard_fixture();
    assert_eq!(
        std::fs::read_to_string(root.join("alpha.rs")).unwrap(),
        "concurrent editor work\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("beta.txt")).unwrap(),
        "original\n"
    );
}

fn assert_existing_export_destination_is_not_replaced(
    tree: &PrivateProjectWorktree,
    host: &mut SwarmHostIntake,
    convo: &Conversation,
    reviewed: &ReviewedProjectPatch,
) {
    let offer = host
        .prepare_project_patch_export(convo, tree, reviewed)
        .unwrap();
    let code = offer.code().to_owned();
    let occupied = offer.destination().parent().unwrap().to_owned();
    std::fs::create_dir_all(&occupied).unwrap();
    let marker = occupied.join("changes.patch");
    std::fs::write(&marker, "inert unrelated fixture").unwrap();
    assert!(host
        .confirm_project_patch_export(convo, tree, offer, &code, expiry())
        .is_err());
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "inert unrelated fixture"
    );
    std::fs::remove_file(marker).unwrap();
    std::fs::remove_dir(occupied).unwrap();
}

#[tokio::test]
async fn project_worktree_rejects_out_of_scope_batch_and_stale_confirmation() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("alpha.txt"), "0").unwrap();
    std::fs::write(root.join("beta.txt"), "1").unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let mut tree = admit(&mut host, &convo, &["alpha.txt", "beta.txt"]);
    let cancel = CancellationToken::new();
    let initial = tree.tree_sha256();
    let worker = observe(&tree, &["alpha.txt"]);
    let first = edit(&worker.files()[0], "2");
    let mut forged = edit(&worker.files()[0], "bad");
    forged.name = "beta.txt".into();
    assert!(tree
        .accept_edits(worker, vec![first, forged], &cancel)
        .is_err());
    assert_eq!(tree.revision(), 0);
    assert_eq!(tree.tree_sha256(), initial);
    let worker = observe(&tree, &["alpha.txt", "beta.txt"]);
    let first = edit(&worker.files()[0], "2");
    let mut forged = edit(&worker.files()[1], "bad");
    forged.before_sha256 = "bad".into();
    assert!(tree
        .accept_edits(worker, vec![first, forged], &cancel)
        .is_err());
    assert_eq!(tree.revision(), 0);
    let mut checker = FileCheck {
        name: "alpha.txt",
        expected: "0",
        visited: None,
    };
    let checked = tree.verify_current(&mut checker, &cancel).unwrap();
    let reviewed = tree
        .accept_review(
            crate::swarm::orchestrator::project_execution::AcceptedIndependentReview::fixture(
                tree.review_input().unwrap(),
                approved_verdict(),
            ),
            checked,
        )
        .unwrap();
    let offer = host
        .prepare_project_patch_export(&convo, &tree, &reviewed)
        .unwrap();
    let code = offer.code().to_owned();
    let worker = observe(&tree, &["alpha.txt"]);
    let update = edit(&worker.files()[0], "new");
    tree.accept_edits(worker, vec![update], &cancel).unwrap();
    assert!(host
        .confirm_project_patch_export(&convo, &tree, offer, &code, expiry())
        .is_err());
    // The same host's ordinary session/permission invalidation revokes the tree.
    host.discard_pending();
    assert!(tree.observe(&["alpha.txt".into()]).is_err());
    assert!(tree.review_input().is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("alpha.txt")).unwrap(),
        "0"
    );
}

#[tokio::test]
async fn project_worktree_authority_denies_foreign_observation_and_unapproved_selection() {
    for path in [
        "../a",
        "/tmp/a",
        ".env",
        ".git/config",
        "id_rsa",
        "key.pem",
        "nested/../a",
        "COM1.txt",
        "a.",
        "a\\b",
    ] {
        assert!(ProjectSelection::new(vec![path.into()]).is_err(), "{path}");
    }
    assert!(ProjectSelection::new(vec!["a.txt".into(), "A.txt".into()]).is_err());
    assert!(ProjectSelection::new(vec!["a".into(), "A/b.txt".into()]).is_err());
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "ordinary").unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let offer = host
        .prepare_project_worktree(&convo, ProjectSelection::new(vec!["a.txt".into()]).unwrap())
        .unwrap();
    assert!(host
        .confirm_project_worktree(offer, "bad", &convo, expiry())
        .is_err());
    let a = admit(&mut host, &convo, &["a.txt"]);
    let observed = observe(&a, &["a.txt"]);
    let forged = edit(&observed.files()[0], "bad");
    let mut other = SwarmHostIntake::default();
    let mut b = admit(&mut other, &convo, &["a.txt"]);
    assert!(b
        .accept_edits(observed, vec![forged], &CancellationToken::new())
        .is_err());
    assert_eq!(b.revision(), 0);
}

#[tokio::test]
async fn project_worktree_disk_tamper_is_not_a_receipt_or_new_baseline() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "ordinary").unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let mut tree = admit(&mut host, &convo, &["a.txt"]);
    let work = observe(&tree, &["a.txt"]);
    let proposal = edit(&work.files()[0], "proposed");
    std::fs::write(tree.disk.host_root().join("a.txt"), "tampered outside host").unwrap();
    assert!(tree
        .accept_edits(work, vec![proposal], &CancellationToken::new())
        .is_err());
    assert!(tree.review_input().is_err());
    assert_eq!(tree.revision(), 0);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "ordinary"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn project_worktree_refuses_symlink_selected_paths_and_never_copies_target() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("data.txt"), "INERT EXTERNAL").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("data.txt"), root.join("a.txt")).unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    for candidate in ["a.txt", "linked/data.txt"] {
        let offer = host
            .prepare_project_worktree(
                &convo,
                ProjectSelection::new(vec![candidate.into()]).unwrap(),
            )
            .unwrap();
        let code = offer.code().to_owned();
        assert!(host
            .confirm_project_worktree(offer, &code, &convo, expiry())
            .is_err());
    }
    assert_eq!(
        std::fs::read_to_string(outside.path().join("data.txt")).unwrap(),
        "INERT EXTERNAL"
    );
}

#[cfg(unix)]
#[test]
fn project_worktree_patch_is_git_compatible_with_crlf_and_no_final_line_feed() {
    let initial = "first\r\nno final terminator";
    let after = "first\r\nnew final terminator";
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::write(root.join("a.txt"), initial).unwrap();
    std::fs::write(root.join("b.txt"), "one\n").unwrap();
    let mut patch = String::new();
    storage::append_replacement_patch(&mut patch, "a.txt", initial, after);
    storage::append_replacement_patch(&mut patch, "b.txt", "one\n", "");
    let patch_file = root.join("fixture.patch");
    std::fs::write(&patch_file, patch).unwrap();
    let run = |check: bool| {
        let mut git = std::process::Command::new("git");
        git.current_dir(root)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("apply");
        if check {
            git.arg("--check");
        }
        git.arg("--").arg(&patch_file).output().unwrap()
    };
    let checked = run(true);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let applied = run(false);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), after.as_bytes());
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"");
}

struct DisposableFixture {
    corrupt_input: bool,
    revoke: Option<Arc<ProjectGate>>,
}

impl ProjectLocalVerifier for DisposableFixture {
    fn verify(
        &mut self,
        input: &mut ProjectCheckInput<'_>,
        stopping: &ProjectCheckCancellation<'_>,
    ) -> Result<Vec<CheckRecord>> {
        input.write_output("generated.txt", "inert build output")?;
        assert_ne!(input.fixture_output_path(), input.fixture_source_path());
        assert_eq!(
            std::fs::read_to_string(input.fixture_output_path().join("generated.txt"))?,
            "inert build output"
        );
        assert!(input.read_selected("generated.txt").is_err());
        assert!(input.read_selected("../ordinary.txt").is_err());
        assert!(input.write_output("../ordinary.txt", "denied").is_err());
        input.write_output("a.txt", "separate output name, not source")?;
        assert_eq!(input.read_selected("a.txt")?, Some("ordinary source"));
        if self.corrupt_input {
            std::fs::write(
                input.fixture_source_path().join("a.txt"),
                "changed by synthetic verifier",
            )?;
        }
        if let Some(owner) = &self.revoke {
            owner.revoke();
            assert!(stopping.is_cancelled());
        }
        Ok(vec![CheckRecord {
            name: "fixture".into(),
            command: "native fixture output check".into(),
            status: CheckStatus::Passed,
            exit_code: Some(0),
            output: String::new(),
            duration_ms: 0,
        }])
    }
}

#[tokio::test]
async fn project_worktree_verification_never_publishes_scratch_outputs_or_revoked_evidence() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "ordinary source").unwrap();
    let convo = session(&root);
    let mut host = SwarmHostIntake::default();
    let tree = admit(&mut host, &convo, &["a.txt"]);
    let mut fixture = DisposableFixture {
        corrupt_input: false,
        revoke: None,
    };
    let cancel = CancellationToken::new();
    assert_eq!(
        tree.verify_current(&mut fixture, &cancel)
            .unwrap()
            .evidence(),
        ProjectCheckEvidence::SyntheticTypedFixture
    );
    assert!(!tree.disk.host_root().join("generated.txt").exists());
    fixture.corrupt_input = true;
    assert!(tree.verify_current(&mut fixture, &cancel).is_err());
    assert_eq!(
        std::fs::read_to_string(tree.disk.host_root().join("a.txt")).unwrap(),
        "ordinary source"
    );
    fixture.corrupt_input = false;
    fixture.revoke = Some(Arc::clone(&tree.owner));
    assert!(tree.verify_current(&mut fixture, &cancel).is_err());
    assert!(tree.review_input().is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "ordinary source"
    );
}

#[tokio::test]
async fn project_worktree_owner_modes_are_exclusive_even_with_umask_022() {
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD: &str = "OMS_INERT_WORKTREE_MODE_CHILD";
    let name = "swarm::project_tree::tests::project_worktree_owner_modes_are_exclusive_even_with_umask_022";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("umask 022; exec \"$@\"")
            .arg("fixture")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/a.txt"), "ordinary fixture").unwrap();
    let conversation = session(&root);
    let mut host = SwarmHostIntake::default();
    let tree = admit(&mut host, &conversation, &["nested/a.txt"]);
    let permission = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(permission(tree.disk.host_root()), 0o700);
    assert_eq!(permission(&tree.disk.host_root().join("nested")), 0o700);
    assert_eq!(
        permission(&tree.disk.host_root().join("nested/a.txt")),
        0o600
    );
    assert_eq!(
        tree.disk.host_root().parent(),
        Some(tree.placement.host_parent())
    );
    struct Modes;
    impl ProjectLocalVerifier for Modes {
        fn verify(
            &mut self,
            input: &mut ProjectCheckInput<'_>,
            _: &ProjectCheckCancellation<'_>,
        ) -> Result<Vec<CheckRecord>> {
            use std::os::unix::fs::PermissionsExt as _;
            let directory = input.fixture_source_path();
            assert_eq!(
                std::fs::metadata(directory)?.permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(directory.join("nested/a.txt"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            Ok(Vec::new())
        }
    }
    tree.verify_current(&mut Modes, &CancellationToken::new())
        .unwrap();
}

#[tokio::test]
async fn project_worktree_rejects_native_tmpdir_under_project_or_git_ancestor_before_capture() {
    const CHILD: &str = "OMS_INERT_WORKTREE_TEMP_PROJECT";
    let name="swarm::project_tree::tests::project_worktree_rejects_native_tmpdir_under_project_or_git_ancestor_before_capture";
    if let Some(project) = std::env::var_os(CHILD) {
        let path = std::path::PathBuf::from(project);
        let temp = std::env::temp_dir();
        let conversation = session(&path);
        let mut host = SwarmHostIntake::default();
        let result = host.prepare_project_worktree(
            &conversation,
            ProjectSelection::new(vec!["a.txt".into()]).unwrap(),
        );
        let Err(error) = result else {
            panic!("private staging should be refused before confirmation")
        };
        assert!(
            error
                .to_string()
                .contains("private temporary parent is inside")
                || error
                    .to_string()
                    .contains("private temporary parent is not controlled"),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(path.join("a.txt")).unwrap(),
            "ordinary fixture"
        );
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("source");
    std::fs::create_dir_all(project.join("tmp")).unwrap();
    std::fs::write(project.join("a.txt"), "ordinary fixture").unwrap();
    let unrelated = fixture.path().join("other-git");
    std::fs::create_dir_all(unrelated.join(".git")).unwrap();
    std::fs::create_dir_all(unrelated.join("tmp")).unwrap();
    let bare = fixture.path().join("bare");
    std::fs::create_dir_all(bare.join("objects")).unwrap();
    std::fs::create_dir_all(bare.join("tmp")).unwrap();
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/fixture").unwrap();
    let untrusted = fixture.path().join("untrusted");
    std::fs::create_dir_all(&untrusted).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&untrusted, std::fs::Permissions::from_mode(0o777)).unwrap();
    for temp in [
        project.join("tmp"),
        unrelated.join("tmp"),
        bare.join("tmp"),
        untrusted,
    ] {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, &project)
            .env("TMPDIR", &temp)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn project_worktree_refuses_selected_hardlink_identity() {
    let project = tempfile::tempdir().unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    std::fs::write(
        unrelated.path().join("unselected.txt"),
        "inert external text",
    )
    .unwrap();
    std::fs::hard_link(
        unrelated.path().join("unselected.txt"),
        project.path().join("a.txt"),
    )
    .unwrap();
    let conversation = session(&project.path().canonicalize().unwrap());
    let mut host = SwarmHostIntake::default();
    let offer = host
        .prepare_project_worktree(
            &conversation,
            ProjectSelection::new(vec!["a.txt".into()]).unwrap(),
        )
        .unwrap();
    let code = offer.code().to_owned();
    assert!(host
        .confirm_project_worktree(offer, &code, &conversation, expiry())
        .is_err());
    assert_eq!(
        std::fs::read_to_string(unrelated.path().join("unselected.txt")).unwrap(),
        "inert external text"
    );
}

#[tokio::test]
async fn project_worktree_rejects_project_directory_replacement_after_offer() {
    let parent = tempfile::tempdir().unwrap();
    let source = parent.path().join("project");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "original fixture").unwrap();
    let conversation = session(&source.canonicalize().unwrap());
    let mut host = SwarmHostIntake::default();
    let offer = host
        .prepare_project_worktree(
            &conversation,
            ProjectSelection::new(vec!["a.txt".into()]).unwrap(),
        )
        .unwrap();
    let code = offer.code().to_owned();
    std::fs::rename(&source, parent.path().join("retired")).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "different fixture").unwrap();
    assert!(host
        .confirm_project_worktree(offer, &code, &conversation, expiry())
        .is_err());
    assert_eq!(
        std::fs::read_to_string(source.join("a.txt")).unwrap(),
        "different fixture"
    );
}

#[tokio::test]
async fn project_worktree_rejects_same_content_replacements_and_directory_mode_changes() {
    use std::os::unix::fs::PermissionsExt as _;
    struct ChangedEntry(u8);
    impl ProjectLocalVerifier for ChangedEntry {
        fn verify(
            &mut self,
            input: &mut ProjectCheckInput<'_>,
            _: &ProjectCheckCancellation<'_>,
        ) -> Result<Vec<CheckRecord>> {
            let root = input.fixture_source_path();
            let nested = root.join("nested");
            match self.0 {
                0 => {
                    std::fs::rename(nested.join("a.txt"), root.join("old.txt"))?;
                    std::fs::write(nested.join("a.txt"), "same")?;
                    std::fs::set_permissions(
                        nested.join("a.txt"),
                        std::fs::Permissions::from_mode(0o600),
                    )?;
                }
                1 => {
                    std::fs::rename(&nested, root.join("old"))?;
                    std::fs::create_dir_all(&nested)?;
                    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o700))?;
                    std::fs::write(nested.join("a.txt"), "same")?;
                    std::fs::set_permissions(
                        nested.join("a.txt"),
                        std::fs::Permissions::from_mode(0o600),
                    )?;
                }
                2 => std::fs::set_permissions(nested, std::fs::Permissions::from_mode(0o755))?,
                _ => {
                    std::fs::remove_file(nested.join("a.txt"))?;
                    std::fs::write(nested.join("a.txt"), "same")?;
                    std::fs::set_permissions(
                        nested.join("a.txt"),
                        std::fs::Permissions::from_mode(0o600),
                    )?;
                }
            }
            Ok(Vec::new())
        }
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested")).unwrap();
    std::fs::write(root.path().join("nested/a.txt"), "same").unwrap();
    let convo = session(root.path());
    let mut host = SwarmHostIntake::default();
    let tree = admit(&mut host, &convo, &["nested/a.txt"]);
    for kind in 0..4 {
        assert!(tree
            .verify_current(&mut ChangedEntry(kind), &CancellationToken::new())
            .is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join("nested/a.txt")).unwrap(),
            "same"
        );
    }
}

#[tokio::test]
async fn project_worktree_explicit_creation_deletion_and_executable_scope() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("remove.txt"), "old\n").unwrap();
    std::fs::write(root.path().join("empty.txt"), "").unwrap();
    std::fs::write(root.path().join("script.sh"), "inert data\n").unwrap();
    std::fs::write(root.path().join("ordinary.txt"), "no mode change").unwrap();
    let convo = session(root.path());
    let mut host = SwarmHostIntake::default();
    let selection = ProjectSelection::with_manifest(
        vec![
            "remove.txt".into(),
            "empty.txt".into(),
            "script.sh".into(),
            "ordinary.txt".into(),
        ],
        vec!["new.txt".into(), "new-empty.txt".into()],
        vec!["script.sh".into()],
        vec!["remove.txt".into(), "empty.txt".into()],
    )
    .unwrap();
    let offer = host.prepare_project_worktree(&convo, selection).unwrap();
    let code = offer.code().to_owned();
    let mut tree = host
        .confirm_project_worktree(offer, &code, &convo, expiry())
        .unwrap();
    let cancel = CancellationToken::new();
    let observed = observe(&tree, &["ordinary.txt"]);
    let mut bad = edit(&observed.files()[0], "no mode change");
    bad.executable = Some(true);
    assert!(tree.accept_edits(observed, vec![bad], &cancel).is_err());
    let observed = observe(&tree, &["ordinary.txt"]);
    let mut denied = edit(&observed.files()[0], "");
    denied.text = None;
    assert!(tree.accept_edits(observed, vec![denied], &cancel).is_err());
    let names = [
        "remove.txt",
        "empty.txt",
        "script.sh",
        "new.txt",
        "new-empty.txt",
    ];
    let observed = observe(&tree, &names);
    let mut changes = Vec::new();
    for file in observed.files() {
        let mut change = edit(file, "");
        match file.name.as_str() {
            "remove.txt" | "empty.txt" => change.text = None,
            "script.sh" => {
                change.text = file.text.clone();
                change.executable = Some(true);
            }
            "new.txt" => change.text = Some("new content\n".into()),
            "new-empty.txt" => {}
            _ => panic!("unexpected selected file"),
        }
        changes.push(change);
    }
    assert_eq!(
        tree.accept_edits(observed, changes, &cancel)
            .unwrap()
            .revision,
        1
    );
    assert!(!tree.disk.host_root().join("remove.txt").exists());
    assert_eq!(
        std::fs::metadata(tree.disk.host_root().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read(tree.disk.host_root().join("new-empty.txt")).unwrap(),
        b""
    );
    let patch = tree.review_input().unwrap().patch().to_owned();
    assert_explicit_git_patch(root.path(), &patch);
    assert!(root.path().join("remove.txt").exists());
    assert!(!root.path().join("new.txt").exists());
    assert_eq!(
        std::fs::metadata(root.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
}

fn assert_explicit_git_patch(root: &Path, patch: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let fresh = tempfile::tempdir().unwrap();
    for name in ["remove.txt", "empty.txt", "script.sh", "ordinary.txt"] {
        std::fs::copy(root.join(name), fresh.path().join(name)).unwrap();
    }
    let patch_file = fresh.path().join("reviewed.patch");
    std::fs::write(&patch_file, patch).unwrap();
    for check in [true, false] {
        let mut git = std::process::Command::new("git");
        git.current_dir(fresh.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", fresh.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("apply");
        if check {
            git.arg("--check");
        }
        let result = git.arg("--").arg(&patch_file).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert!(!fresh.path().join("remove.txt").exists());
    assert!(!fresh.path().join("empty.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fresh.path().join("new.txt")).unwrap(),
        "new content\n"
    );
    assert_eq!(
        std::fs::read(fresh.path().join("new-empty.txt")).unwrap(),
        b""
    );
    assert_eq!(
        std::fs::metadata(fresh.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0o100
    );
}

#[test]
fn project_worktree_edit_requires_explicit_text_or_null() {
    let mut edit =
        serde_json::json!({"name":"a.txt","file_id":1,"version":0,"before_sha256":"fixture"});
    assert!(serde_json::from_value::<ProjectEdit>(edit.clone()).is_err());
    edit["text"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<ProjectEdit>(edit.clone())
        .unwrap()
        .text
        .is_none());
    edit["text"] = serde_json::json!("");
    assert_eq!(
        serde_json::from_value::<ProjectEdit>(edit)
            .unwrap()
            .text
            .as_deref(),
        Some("")
    );
}

#[tokio::test]
async fn project_worktree_refuses_non_utf8_project_path_before_source_selection() {
    use std::os::unix::ffi::OsStringExt as _;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join(std::ffi::OsString::from_vec(
        b"ordinary-project-\xff".to_vec(),
    ));
    std::fs::create_dir_all(&root).unwrap();
    // A missing selected input proves that admission refuses the unshowable
    // root itself, before even attempting to capture any source file.
    let conversation = session(&root);
    let mut host = SwarmHostIntake::default();
    let Err(error) = host.prepare_project_worktree(
        &conversation,
        ProjectSelection::new(vec!["not-present.txt".into()]).unwrap(),
    ) else {
        panic!("unshowable project must not produce an approval offer")
    };
    assert!(
        error
            .to_string()
            .contains("project path cannot be shown exactly"),
        "{error}"
    );
}

#[test]
fn project_selection_rejects_absent_file_and_descendant_ancestry() {
    // This is an ordinary finite selected path manifest. Neither spelling
    // is read from disk before the conflicting future shapes are refused.
    for names in [
        vec!["dir".into(), "dir/child.txt".into()],
        vec!["DIR".into(), "dir/child.txt".into()],
    ] {
        assert!(ProjectSelection::with_manifest(vec![], names, vec![], vec![]).is_err());
    }
    assert!(ProjectSelection::with_manifest(
        vec!["existing.txt".into()],
        vec!["dir/a.txt".into(), "dir/b.txt".into()],
        vec![],
        vec![]
    )
    .is_ok());
}
