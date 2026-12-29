use super::*;
use crate::agent::{AgentState, UiKind};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::MiddlewareActivation;
use crate::session::{client::Conversation, store::SessionStore};
use crate::swarm::{ProjectEdit, ProjectSelection, SwarmHostIntake};
use std::os::unix::fs::PermissionsExt as _;

struct Fixture {
    _root: tempfile::TempDir,
    original: PathBuf,
    executable: PathBuf,
    conversation: Conversation,
    host: SwarmHostIntake,
    tree: PrivateProjectWorktree,
}

fn synthetic_session(root: &Path, client: LlmClient) -> Conversation {
    let agent = AgentState::new(client, root)
        .with_policy(Policy::workspace_write([root.to_owned()]))
        .with_ui_kind(&UiKind::Cli)
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        })
        .with_session_store(Arc::new(SessionStore::in_memory()));
    Conversation::spawn_unchecked(agent)
}

fn synthetic_executable(path: &Path, bytes: &str) {
    // These are ordinary data, not an actual executable or script, never run.
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    fn new() -> Self {
        Self::with_client(LlmClient::new_null())
    }

    fn with_client(client: LlmClient) -> Self {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("project");
        std::fs::create_dir_all(&original).unwrap();
        std::fs::write(original.join("a.txt"), "original fixture").unwrap();
        let executable = root.path().join("registered-synthetic-check");
        synthetic_executable(&executable, "ordinary inert executable identity fixture");
        let conversation = synthetic_session(&original, client);
        let mut host = SwarmHostIntake::default();
        let scope = ProjectSelection::new(vec!["a.txt".into()]).unwrap();
        let offer = host.prepare_project_worktree(&conversation, scope).unwrap();
        let code = offer.code().to_owned();
        let tree = host
            .confirm_project_worktree(
                offer,
                &code,
                &conversation,
                Instant::now() + Duration::from_secs(20),
            )
            .unwrap();
        Self {
            _root: root,
            original,
            executable,
            conversation,
            host,
            tree,
        }
    }

    fn recipe(&self) -> NativeCheckRecipe {
        NativeCheckRecipe {
            name: "fixed synthetic comparison".into(),
            executable: self.executable.clone(),
            arguments: vec!["--fixture".into(), "a.txt".into(), "output.txt".into()],
        }
    }

    fn registration(&mut self) -> NativeCheckRegistration {
        let recipe = self.recipe();
        let offer = self
            .host
            .prepare_native_check_registration(&self.conversation, &self.tree, recipe)
            .unwrap();
        let code = offer.code().to_owned();
        self.host
            .confirm_native_check_registration(&self.conversation, &self.tree, offer, &code)
            .unwrap()
    }

    fn offer(&mut self) -> NativeCheckOffer {
        let registration = self.registration();
        self.host
            .prepare_native_project_check(&self.conversation, &self.tree, registration)
            .unwrap()
    }

    fn confirm(&mut self, offer: NativeCheckOffer) -> Result<NativeCheckPermit> {
        let code = offer.code().to_owned();
        self.host
            .confirm_native_project_check(&self.conversation, &self.tree, offer, &code)
    }

    fn permit(&mut self) -> NativeCheckPermit {
        let offer = self.offer();
        self.confirm(offer).unwrap()
    }

    fn begin(&mut self, permit: NativeCheckPermit, token: &CancellationToken) -> Result<()> {
        self.host
            .begin_native_project_check(&self.conversation, &self.tree, permit, token)
    }

    fn edit(&mut self, replacement: &str) {
        let observation = self.tree.observe(&["a.txt".into()]).unwrap();
        let f = &observation.files()[0];
        let change = ProjectEdit {
            name: f.name.clone(),
            file_id: f.file_id,
            version: f.version,
            before_sha256: f.sha256.clone(),
            text: Some(replacement.into()),
            executable: None,
        };
        self.tree
            .accept_edits(observation, vec![change], &CancellationToken::new())
            .unwrap();
    }
}

#[tokio::test]
async fn native_project_check_permit_exact_consent_has_no_execution_or_receipt() {
    let mut f = Fixture::new();
    let offer = f.offer();
    let output = offer.output_directory().to_owned();
    assert_eq!(offer.run_id(), f.tree.run_id());
    assert_eq!(offer.session_id(), f.conversation.session_id());
    assert_eq!(offer.revision(), f.tree.revision());
    assert_eq!(offer.tree_sha256(), f.tree.tree_sha256());
    assert_eq!(offer.source_files(), &["a.txt"]);
    assert_eq!(offer.executable(), f.executable);
    assert_eq!(offer.arguments(), &["--fixture", "a.txt", "output.txt"]);
    assert_eq!(offer.name(), "fixed synthetic comparison");
    assert_eq!(offer.executable_sha256().len(), 64);
    assert!(!offer.network_allowed());
    assert_eq!(offer.max_output_files(), MAX_FILES);
    assert_eq!(offer.max_output_bytes(), MAX_TREE_BYTES);
    assert!(!output.starts_with(&f.original) && !output.exists());
    let permit = f.confirm(offer).unwrap();
    assert!(!output.exists());
    let error = f.begin(permit, &CancellationToken::new()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("executor is not enrolled; no check started"),
        "{error}"
    );
    assert!(!output.exists());
    assert_eq!(
        std::fs::read_to_string(f.original.join("a.txt")).unwrap(),
        "original fixture"
    );
}

#[tokio::test]
async fn native_project_check_permit_rejects_wrong_superseded_and_cancelled_challenges() {
    let mut f = Fixture::new();
    let first = f.offer();
    let second = f.offer();
    assert!(!Arc::ptr_eq(&first.epoch, &second.epoch));
    assert!(f.confirm(first).is_err());
    assert!(f.confirm(second).is_err());
    let offer = f.offer();
    assert!(f
        .host
        .confirm_native_project_check(&f.conversation, &f.tree, offer, "incorrect")
        .is_err());
    let offer = f.offer();
    f.host.cancel_native_project_check();
    assert!(f.confirm(offer).is_err());
    let permit = f.permit();
    f.host.cancel_native_project_check();
    assert!(f
        .begin(permit, &CancellationToken::new())
        .unwrap_err()
        .to_string()
        .contains("no longer current"));
}

#[tokio::test]
async fn native_project_check_permit_rejects_expiry_and_stop_before_handoff() {
    let mut f = Fixture::new();
    let mut offer = f.offer();
    offer.expires_at = Instant::now() - Duration::from_secs(1);
    assert!(f.confirm(offer).is_err());
    let mut permit = f.permit();
    permit.expires_at = Instant::now() - Duration::from_secs(1);
    assert!(f
        .begin(permit, &CancellationToken::new())
        .unwrap_err()
        .to_string()
        .contains("expired"));
    let permit = f.permit();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(f
        .begin(permit, &cancel)
        .unwrap_err()
        .to_string()
        .contains("cancelled"));
    let permit = f.permit();
    f.host.discard_pending();
    assert!(f.begin(permit, &CancellationToken::new()).is_err());
}

#[tokio::test]
async fn native_project_check_permit_rejects_other_run_and_changed_private_revision() {
    let mut first = Fixture::new();
    let other = Fixture::new();
    let stale = first.offer();
    assert_ne!(first.tree.run_id(), other.tree.run_id());
    assert!(stale
        .stamp
        .check_current(
            &other.tree,
            &first.conversation,
            Instant::now() + Duration::from_secs(20),
            None
        )
        .is_err());
    first.edit("private revision one");
    assert!(first
        .confirm(stale)
        .err()
        .expect("stale approval must be rejected")
        .to_string()
        .contains("private revision"));
    let permit = first.permit();
    first.edit("private revision two");
    assert!(first
        .begin(permit, &CancellationToken::new())
        .unwrap_err()
        .to_string()
        .contains("private revision"));
    let permit = first.permit();
    assert!(first
        .host
        .begin_native_project_check(
            &other.conversation,
            &first.tree,
            permit,
            &CancellationToken::new()
        )
        .is_err());
    assert_eq!(
        std::fs::read_to_string(first.original.join("a.txt")).unwrap(),
        "original fixture"
    );
}

#[tokio::test]
async fn native_project_check_permit_rejects_executable_bytes_or_identity_replacements() {
    let mut f = Fixture::new();
    let offer = f.offer();
    synthetic_executable(&f.executable, "changed inert fixture");
    let Err(error) = f.confirm(offer) else {
        panic!("changed executable cannot produce a permit")
    };
    assert!(
        error
            .to_string()
            .contains("executable identity or bytes changed"),
        "{error}"
    );
    let offer = f.offer();
    let same = std::fs::read_to_string(&f.executable).unwrap();
    std::fs::rename(&f.executable, f.executable.with_extension("old")).unwrap();
    synthetic_executable(&f.executable, &same);
    assert!(f.confirm(offer).is_err());
    let permit = f.permit();
    synthetic_executable(&f.executable, "another changed inert fixture");
    assert!(f
        .begin(permit, &CancellationToken::new())
        .unwrap_err()
        .to_string()
        .contains("executable identity or bytes changed"));
}

#[tokio::test]
async fn native_project_check_permit_refuses_occupied_private_output_reservation() {
    let mut f = Fixture::new();
    let offer = f.offer();
    let output = offer.output_directory().to_owned();
    assert!(!output.exists());
    let permit = f.confirm(offer).unwrap();
    std::fs::create_dir_all(&output).unwrap();
    let marker = output.join("existing.txt");
    std::fs::write(&marker, "ordinary unrelated fixture").unwrap();
    let error = f.begin(permit, &CancellationToken::new()).unwrap_err();
    assert!(
        error.to_string().contains("reservation is occupied"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "ordinary unrelated fixture"
    );
    std::fs::remove_file(marker).unwrap();
    std::fs::remove_dir(output).unwrap();
}

#[tokio::test]
async fn native_project_check_registration_reads_fixed_file_only_after_separate_confirmation() {
    let mut f = Fixture::new();
    std::fs::remove_file(&f.executable).unwrap();
    let recipe = f.recipe();
    // The selected file does not exist. Metadata preparation and wrong-code
    // rejection still occur before any attempt at its byte capture.
    let offer = f
        .host
        .prepare_native_check_registration(&f.conversation, &f.tree, recipe)
        .unwrap();
    assert_eq!(offer.executable(), f.executable);
    assert_eq!(offer.arguments(), &["--fixture", "a.txt", "output.txt"]);
    assert_eq!(offer.session_id(), f.conversation.session_id());
    assert_eq!(offer.run_id(), f.tree.run_id());
    let error = f
        .host
        .confirm_native_check_registration(&f.conversation, &f.tree, offer, "bad")
        .err()
        .expect("wrong code must reject");
    assert!(error.to_string().contains("did not match"), "{error}");
    let recipe = f.recipe();
    let offer = f
        .host
        .prepare_native_check_registration(&f.conversation, &f.tree, recipe)
        .unwrap();
    let code = offer.code().to_owned();
    assert!(f
        .host
        .confirm_native_check_registration(&f.conversation, &f.tree, offer, &code)
        .is_err());
    synthetic_executable(&f.executable, "ordinary newly confirmed fixture");
    let registration = f.registration();
    let mut other = Fixture::new();
    let error = other
        .host
        .prepare_native_project_check(&other.conversation, &other.tree, registration)
        .err()
        .expect("other run registration must be refused");
    assert!(
        error.to_string().contains("another session or run"),
        "{error}"
    );
}

fn assert_checker_scope_keeps_fixed_provider_run_cap(
    fixture: &mut Fixture,
    mut altered: crate::swarm::ProviderRoleRequest,
) {
    // The first confirmed native consent fixed the run ledger, even though
    // its unconsumed dispatch scope later expired. A distinct checker
    // registration/offer must not reset that previously confirmed ledger.
    altered.total_token_limit += 1;
    let budget_error = fixture
        .host
        .prepare_provider_role(&fixture.conversation, &fixture.tree, altered)
        .err()
        .expect("checker consent must not reset provider run allowance");
    assert!(
        budget_error
            .to_string()
            .contains("cannot change the existing project run budget"),
        "{budget_error}"
    );
}

#[tokio::test]
async fn native_project_check_and_provider_consent_do_not_substitute_or_reuse_pending_authority() {
    use crate::client::{
        restricted_budget::{AUTHORITY, MODEL},
        HttpClient,
    };
    use crate::providers::Preset;
    use crate::swarm::{ProviderRoleRequest, SwarmRole};

    // The profile has only a fictional credential. All provider handoffs
    // below are stale, so none can reach any transport, even if a later
    // implementation enrolls a real carrier.
    let client = LlmClient::Http(
        HttpClient::new(
            AUTHORITY,
            "fixture-inert-credential",
            "fixture-current-main",
        )
        .with_provider(&Preset::OpenAi.provider()),
    )
    .with_retry();
    let mut f = Fixture::with_client(client);
    let request = || ProviderRoleRequest {
        role: SwarmRole::Worker,
        provider_id: "openai".into(),
        model_slug: MODEL.into(),
        selected_files: vec!["a.txt".into()],
        task: "Inspect the inert fixture, do not execute anything".into(),
        total_token_limit: 120,
        total_count_requests: 2,
        total_generation_requests: 2,
        output_token_limit: 48,
    };
    let registration = f.registration();
    let provider_offer = f
        .host
        .prepare_provider_role(&f.conversation, &f.tree, request())
        .unwrap();
    let code = provider_offer.code().to_owned();
    let provider_consent = f
        .host
        .confirm_provider_role(
            &f.conversation,
            &f.tree,
            provider_offer,
            &code,
            Instant::now() + Duration::from_secs(20),
        )
        .unwrap();

    // An already accepted executable registration is not a pending modal
    // challenge: its run identity is still valid after provider consent.
    let check_offer = f
        .host
        .prepare_native_project_check(&f.conversation, &f.tree, registration)
        .unwrap();
    let error = f
        .host
        .consume_provider_role(&f.conversation, &f.tree, provider_consent)
        .unwrap_err();
    assert!(
        error.to_string().contains("approval expired or changed"),
        "{error}"
    );
    assert!(
        f.confirm(check_offer).is_err(),
        "stale native attempt must retire the pending challenge"
    );
    assert_checker_scope_keeps_fixed_provider_run_cap(&mut f, request());
    let permit = f.permit();
    let provider_offer = f
        .host
        .prepare_provider_role(&f.conversation, &f.tree, request())
        .unwrap();
    assert!(f
        .begin(permit, &CancellationToken::new())
        .unwrap_err()
        .to_string()
        .contains("no longer current"));
    let code = provider_offer.code().to_owned();
    assert!(f
        .host
        .confirm_provider_role(
            &f.conversation,
            &f.tree,
            provider_offer,
            &code,
            Instant::now() + Duration::from_secs(20)
        )
        .is_err());

    // Ordinary submission publication remains live; it changes the idle
    // session binding and necessarily retires the private run's grants.
    let registration = f.registration();
    let id = f.conversation.submitter().interrupt();
    assert!(id.starts_with("sub-"));
    assert!(f
        .host
        .prepare_native_project_check(&f.conversation, &f.tree, registration)
        .is_err());
    assert_eq!(
        std::fs::read_to_string(f.original.join("a.txt")).unwrap(),
        "original fixture"
    );
}

#[tokio::test]
async fn native_project_check_identity_read_start_refuses_prior_publication_or_cancel() {
    let f = Fixture::new();
    let expires = Instant::now() + Duration::from_secs(20);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(IdentityReadGuard::begin(&f.tree, &f.conversation, expires, Some(&cancel)).is_err());

    // Ordinary submission has already been published before requesting the
    // short owner/publication start ticket. No path open is attempted.
    let submit = f.conversation.submitter();
    assert!(submit.interrupt().starts_with("sub-"));
    let error = IdentityReadGuard::begin(&f.tree, &f.conversation, expires, None)
        .err()
        .expect("already changed session has no read-start ticket");
    assert!(
        error.to_string().contains("session changed before start"),
        "{error}"
    );
    let revoked = Fixture::new();
    revoked.tree.revoke();
    let error = IdentityReadGuard::begin(&revoked.tree, &revoked.conversation, expires, None)
        .err()
        .expect("previously revoked owner cannot start a read");
    assert!(error.to_string().contains("authority revoked"), "{error}");
}

#[tokio::test]
async fn native_project_check_identity_read_guard_refuses_observed_post_ticket_revocation() {
    for revoke_owner in [true, false] {
        let f = Fixture::new();
        let guard = IdentityReadGuard::begin(
            &f.tree,
            &f.conversation,
            Instant::now() + Duration::from_secs(20),
            None,
        )
        .unwrap();
        // The operation acquired its logical start while current. Revoke or
        // publish the ordinary next submission before entering any open.
        if revoke_owner {
            f.tree.revoke();
        } else {
            f.conversation.submitter().interrupt();
        }
        let absent = f.original.join("not-present.txt");
        let error = guard
            .open(&absent)
            .expect_err("observably stale read must refuse before the open");
        assert!(
            error.to_string().contains("authority revoked")
                || error.to_string().contains("session changed"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn native_project_check_identity_late_result_is_discarded_and_not_rehashed() {
    for revoke_owner in [true, false] {
        let mut f = Fixture::new();
        let recipe = f.recipe();
        let offer = f
            .host
            .prepare_native_check_registration(&f.conversation, &f.tree, recipe)
            .unwrap();
        // Model the registration's already approved logical start, then perform
        // an ordinary inert file read. Revocation occurs before result acceptance.
        let guard =
            IdentityReadGuard::begin(&f.tree, &f.conversation, offer.expires_at, None).unwrap();
        let held = guard.open(offer.executable()).unwrap();
        let digest = executable_digest(&held, &guard).unwrap();
        if revoke_owner {
            f.tree.revoke();
        } else {
            f.conversation.submitter().interrupt();
        }
        let error = offer
            .finish_capture(held, digest, &guard)
            .err()
            .expect("late read cannot issue registration");
        assert!(
            error.to_string().contains("session changed")
                || error.to_string().contains("authority revoked"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(f.original.join("a.txt")).unwrap(),
            "original fixture"
        );
    }
}
