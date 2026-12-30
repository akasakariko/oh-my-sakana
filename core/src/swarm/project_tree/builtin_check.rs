//! Trusted JSON, pure JavaScript, fixed OMS login and explicitly approved
//! offline native case recipes. No model-supplied command or shell fallback.
//! Source inputs are exact immutable private revisions.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;

use super::{
    fixed_login, storage, CheckDeadline, CompletedProjectCheck, PrivateProjectWorktree,
    ProjectCheckCancellation, ProjectCheckEvidence, ProjectCheckJob, ProjectGate, Version,
};
use crate::session::client::Conversation;
use crate::swarm::{CheckRecord, CheckStatus, PlannedCheck};

mod portable;
use portable::{PortableOutcome, PortableRecipe};

/// Host-enrolled checks. Name and command are display metadata, not executable
/// strings. Model output cannot change the recipe or oracle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinProjectCheck {
    path: String,
    kind: BuiltinCheckKind,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum BuiltinCheckKind {
    Portable(PortableRecipe),
    OmsLogin,
    Native(super::approved_native::ApprovedNativeCheck),
}
pub(in crate::swarm) const MAX_JS_ORACLE_BYTES: usize = 4096;

// These are the public ordinary and deliberate persistence-negative versions
// of exactly cli/src/prefs.rs at the enrolled public OMS base. Restrict the
// *initial* selection, not an explicitly reviewed edit of this one input.
const OMS_LOGIN_BASE_PREFS: &str =
    "a8fed8560fe2f2f7f89a5a34f433a6fbd2ef0fb393087609ccc93fff0d360461";
const OMS_LOGIN_NEGATIVE_PREFS: &str =
    "73ccb6a33acd91449760538152e925b218ffa892a7ecfc3e8afd93884fe0ab3c";

fn oms_login_source(files: &BTreeMap<String, Version>) -> Result<&str> {
    let file = files
        .get(fixed_login::PATH)
        .context("fixed OMS login source not selected")?;
    ensure!(files.len() == 1 && !file.executable && !file.deletion_allowed && !file.mode_change_allowed,
        "fixed OMS login requires one non-executable existing prefs.rs with no mode or delete permissions");
    let source = file
        .bytes
        .as_deref()
        .context("fixed OMS login source was deleted or absent")?;
    ensure!(
        storage::safe_text(source),
        "fixed OMS login source is not bounded text"
    );
    Ok(source)
}

/// Both the original user-approved directory object (not merely its path)
/// and the independent operator enrollment must still refer to this root.
pub(super) fn check_oms_login_origin(placement: &storage::ProjectPlacement) -> Result<(u64, u64)> {
    let root = placement.original_path();
    placement.check_original(root)?;
    let original = placement.original_identity()?;
    ensure!(
        fixed_login::project_enrolled(root, original),
        "fixed OMS login project identity or operator enrollment changed"
    );
    Ok(original)
}

pub(super) fn check_oms_login_baseline(files: &BTreeMap<String, Version>) -> Result<()> {
    let bytes = oms_login_source(files)?.as_bytes();
    ensure!(matches!(super::digest(bytes).as_str(), OMS_LOGIN_BASE_PREFS | OMS_LOGIN_NEGATIVE_PREFS),
        "selected revision zero is neither the enrolled public prefs.rs nor its fixed negative control; no model or check started");
    Ok(())
}

impl BuiltinProjectCheck {
    #[cfg(test)]
    pub(super) fn is_portable(&self) -> bool {
        matches!(self.kind, BuiltinCheckKind::Portable(_))
    }

    // Test-only sealed scheduler adapter: actual typed evaluation on the
    // supplied immutable memory bytes, never a native process or receipt.
    #[cfg(test)]
    pub(super) fn run_portable_bytes(
        &self,
        text: Option<&str>,
        stopping: &ProjectCheckCancellation<'_>,
    ) -> Result<(CheckStatus, String)> {
        let BuiltinCheckKind::Portable(recipe) = &self.kind else {
            anyhow::bail!("portable fixture requires a JSON or pure JS recipe");
        };
        Ok(portable_record_parts(recipe.run(text, stopping)?))
    }

    pub const OMS_LOGIN_PATH: &'static str = fixed_login::PATH;
    pub const OMS_LOGIN_BASE: &'static str = fixed_login::BASE;
    pub const OMS_LOGIN_MAX_RUNTIME: Duration = Duration::from_secs(fixed_login::RUNTIME_S);

    /// This fixed recipe does not accept a user/model executable, path, or
    /// arguments. Selecting it is not project or native execution consent.
    pub fn oms_login() -> Self {
        Self {
            path: fixed_login::PATH.to_owned(),
            kind: BuiltinCheckKind::OmsLogin,
        }
    }
    pub fn is_oms_login(&self) -> bool {
        matches!(self.kind, BuiltinCheckKind::OmsLogin)
    }
    /// Metadata only; never grants authority or substitutes for a receipt.
    pub fn oms_login_available() -> bool {
        fixed_login::available()
    }
    fn execution_deadline(&self, confirmed: Instant, launch_until: Instant) -> Instant {
        if self.is_oms_login() {
            confirmed + Self::OMS_LOGIN_MAX_RUNTIME
        } else {
            launch_until
        }
    }
    fn checked_path(path: &str, suffix: &str) -> Result<()> {
        ensure!(
            path.len() <= 112
                && path.ends_with(suffix)
                && storage::safe_relative_name(path)
                && path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
            "select an explicit display-safe {suffix} project file"
        );
        Ok(())
    }
    pub fn json(path: String) -> Result<Self> {
        Self::checked_path(&path, ".json")?;
        Ok(Self {
            path,
            kind: BuiltinCheckKind::Portable(PortableRecipe::json()),
        })
    }
    /// Intake is pure: no filesystem discovery, executable launch, capability
    /// grant or provider request. The supplied manifest is never a model plan.
    pub fn approved_native(path: String, json: &str) -> Result<Self> {
        let spec = super::approved_native::ApprovedNativeCheck::new(&path, json)?;
        Ok(Self {
            path,
            kind: BuiltinCheckKind::Native(spec),
        })
    }
    pub(in crate::swarm) fn approved_native_prefix(
        path: String,
        rest: &str,
    ) -> Result<(Self, &str)> {
        let (spec, next) = super::approved_native::ApprovedNativeCheck::prefix(&path, rest)?;
        Ok((
            Self {
                path,
                kind: BuiltinCheckKind::Native(spec),
            },
            next,
        ))
    }
    pub(in crate::swarm) fn is_approved_native(&self) -> bool {
        matches!(self.kind, BuiltinCheckKind::Native(_))
    }
    /// Used only to attribute a failed check locally. Multi-input failure
    /// alone does not identify a particular worker or a particular bad file.
    pub(in crate::swarm) fn native_input_paths(&self) -> Option<&[String]> {
        self.native_spec()
            .map(super::approved_native::ApprovedNativeCheck::inputs)
    }
    pub(super) fn native_spec(&self) -> Option<&super::approved_native::ApprovedNativeCheck> {
        if let BuiltinCheckKind::Native(spec) = &self.kind {
            Some(spec)
        } else {
            None
        }
    }
    /// For the trusted, paged terminal disclosure only. The coordinator and
    /// reviewer get `planned()`, never this manifest, argv, cases or oracle.
    pub(in crate::swarm) fn native_manifest(&self) -> Option<(&str, &str, usize)> {
        self.native_spec()
            .map(|spec| (spec.manifest(), spec.digest(), spec.case_count()))
    }
    pub(in crate::swarm) fn preflight_approved_native(&self) -> Result<()> {
        self.native_spec().map_or(
            Ok(()),
            super::approved_native::ApprovedNativeCheck::preflight,
        )
    }
    /// The native project scope, unlike parsing or metadata-only readiness,
    /// explicitly authorizes reading these installed images locally. This is
    /// not permission to run the program, nor a case or reviewer receipt.
    pub(in crate::swarm) fn prepare_native_role(
        &self,
        cancels: &[CancellationToken],
    ) -> Result<()> {
        self.native_spec()
            .context("missing approved native enrollment")?
            .prepare_before_roles(&|| cancels.iter().any(CancellationToken::is_cancelled))
    }
    pub(super) fn check_native_files(&self, files: &BTreeMap<String, Version>) -> Result<()> {
        if let Some(spec) = self.native_spec() {
            ensure!(spec.inputs().iter().all(|path| files.get(path).is_some_and(|file|
                !file.executable && !file.mode_change_allowed && !file.deletion_allowed
                    && file.bytes.as_deref().is_some_and(storage::safe_text))),
                "approved native inputs must be present, non-executable, bounded selected text; no fallback");
        }
        Ok(())
    }
    /// Only native user commands register expectations; they are independent
    /// of mutable project bytes. Digest covers the actual canonical oracle.
    pub fn javascript(path: String, vectors_json: &str) -> Result<Self> {
        Self::checked_path(&path, ".js")?;
        Ok(Self {
            path,
            kind: BuiltinCheckKind::Portable(PortableRecipe::javascript(vectors_json)?),
        })
    }

    /// Exactly one JSON array with optional internal whitespace, preserving
    /// the following task/flag. Parse a bounded byte prefix only.
    pub(in crate::swarm) fn javascript_prefix(path: String, rest: &str) -> Result<(Self, &str)> {
        Self::checked_path(&path, ".js")?;
        let (recipe, next) = PortableRecipe::javascript_prefix(rest)?;
        Ok((
            Self {
                path,
                kind: BuiltinCheckKind::Portable(recipe),
            },
            next,
        ))
    }

    pub fn path(&self) -> &str {
        &self.path
    }
    /// Native approval only. Expected values are not part of model-facing
    /// commands and are never supplied to the evaluated function.
    pub fn javascript_oracle(&self) -> Option<(&str, &str, usize)> {
        match &self.kind {
            BuiltinCheckKind::Portable(recipe) => recipe.javascript_oracle(),
            BuiltinCheckKind::OmsLogin | BuiltinCheckKind::Native(_) => None,
        }
    }
    pub fn planned(&self) -> PlannedCheck {
        match &self.kind {
            BuiltinCheckKind::Portable(recipe) => recipe.planned(&self.path),
            BuiltinCheckKind::OmsLogin => PlannedCheck {
                name: format!("Fixed OMS two-terminal login: {}", fixed_login::PATH),
                command: format!(
                    "builtin:oms-login-v1 {} public-base:{}",
                    fixed_login::PATH,
                    fixed_login::BASE
                ),
            },

            BuiltinCheckKind::Native(spec) => PlannedCheck {
                name: format!("Approved offline native cases: {}", self.path),
                command: format!(
                    "builtin:approved-native {} manifest-sha256:{}",
                    self.path,
                    spec.digest()
                ),
            },
        }
    }
    pub(in crate::swarm) fn check_selected(&self, tree: &PrivateProjectWorktree) -> Result<()> {
        ensure!(
            tree.files.contains_key(&self.path) && tree.builtin_checks.contains(self),
            "built-in check path or oracle is outside the user-selected private project"
        );
        if self.is_oms_login() {
            ensure!(
                tree.builtin_checks.len() == 1,
                "fixed OMS login may not cover other checks"
            );
            check_oms_login_origin(&tree.placement)?;
            check_oms_login_baseline(&tree.baseline)?;
            oms_login_source(&tree.files)?;
        }
        if self.is_approved_native() {
            ensure!(
                tree.builtin_checks.len() == 1,
                "approved native check cannot attest to another required recipe"
            );
            self.check_native_files(&tree.files)?;
        }
        Ok(())
    }
}

/// Independently displayed one-use check offer. No raw output or code can
/// create an offer. The native host handles the challenge, and a revision
/// change or another offer invalidates it.
pub struct BuiltinCheckOffer {
    pub(in crate::swarm) epoch: Arc<()>,
    owner: Arc<ProjectGate>,
    session: String,
    revision: u64,
    digest: String,
    recipe: BuiltinProjectCheck,
    // Digest and length of raw source shown on the exact native approval.
    fixed_source: Option<(String, usize)>,
    native_sources: Vec<FrozenNativeInput>,
    expires: Instant,
    code: String,
}

/// Exact identity and length, not source text, for each frozen input actually
/// exposed to the isolated command. Never included in the public check plan.
struct FrozenNativeInput {
    path: String,
    version: u64,
    bytes: usize,
    sha256: String,
}

impl BuiltinCheckOffer {
    pub(in crate::swarm) fn bind(
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        recipe: BuiltinProjectCheck,
        epoch: Arc<()>,
        code: String,
    ) -> Result<Self> {
        recipe.check_selected(tree)?;
        let fixed_source = if recipe.is_oms_login() {
            let source = oms_login_source(&tree.files)?;
            Some((super::digest(source.as_bytes()), source.len()))
        } else {
            None
        };
        let mut native_sources = Vec::new();
        if let Some(spec) = recipe.native_spec() {
            for path in spec.inputs() {
                let file = tree
                    .files
                    .get(path)
                    .context("approved native input was not selected")?;
                let source = file.bytes.as_ref().context(
                    "approved native input is absent in this revision; no launch approval",
                )?;
                native_sources.push(FrozenNativeInput {
                    path: path.clone(),
                    version: file.number,
                    bytes: source.len(),
                    sha256: super::digest(source.as_bytes()),
                });
            }
        }
        tree.disk.check(&tree.files)?;
        let _live = tree.owner.live()?;
        ensure!(
            tree.current_for(conversation),
            "built-in checker session changed"
        );
        Ok(Self {
            epoch,
            owner: Arc::clone(&tree.owner),
            session: conversation.session_id().to_owned(),
            revision: tree.revision(),
            digest: tree.tree_sha256(),
            recipe,
            fixed_source,
            native_sources,
            expires: Instant::now() + Duration::from_secs(120),
            code,
        })
    }
    pub fn run_id(&self) -> &str {
        self.owner.run_id()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn tree_sha256(&self) -> &str {
        &self.digest
    }
    pub fn path(&self) -> &str {
        self.recipe.path()
    }
    pub fn recipe(&self) -> &BuiltinProjectCheck {
        &self.recipe
    }
    /// Raw source SHA256 and byte length, distinct from the versioned tree
    /// identity, for a fixed login request only.
    pub fn oms_login_source(&self) -> Option<(&str, usize)> {
        self.fixed_source
            .as_ref()
            .map(|(digest, size)| (digest.as_str(), *size))
    }
    pub(in crate::swarm) fn native_sources(
        &self,
    ) -> impl Iterator<Item = (&str, u64, usize, &str)> {
        self.native_sources.iter().map(|file| {
            (
                file.path.as_str(),
                file.version,
                file.bytes,
                file.sha256.as_str(),
            )
        })
    }
    pub fn code(&self) -> &str {
        &self.code
    }
    pub fn expires_at(&self) -> Instant {
        self.expires
    }

    pub(in crate::swarm) fn confirm(
        self,
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        code: &str,
        terminal_expires: Instant,
        cancel: &CancellationToken,
    ) -> Result<BuiltinCheckPermit> {
        let expires = self.expires.min(terminal_expires);
        ensure!(
            code == self.code
                && Instant::now() < expires
                && !cancel.is_cancelled()
                && conversation.session_id() == self.session
                && tree.current_for(conversation)
                && tree.owns_gate(&self.owner)
                && tree.revision() == self.revision
                && tree.tree_sha256() == self.digest,
            "built-in checker confirmation is invalid, expired or stale"
        );
        self.recipe.check_selected(tree)?;
        tree.disk.check(&tree.files)?;
        let _live = self.owner.live()?;
        ensure!(
            Instant::now() < expires && !cancel.is_cancelled() && tree.current_for(conversation),
            "built-in checker confirmation was retired"
        );
        let confirmed = Instant::now();
        ensure!(confirmed < expires, "built-in checker confirmation expired");
        let deadline = CheckDeadline::new(self.recipe.execution_deadline(confirmed, expires));
        Ok(BuiltinCheckPermit {
            owner: Arc::clone(&self.owner),
            revision: self.revision,
            digest: self.digest,
            recipe: self.recipe,
            fixed_source: self.fixed_source,
            launch_until: expires,
            deadline,
        })
    }
}

/// Only a native confirmation creates this authority. It is not a check
/// result and cannot be copied or reconstructed from a model's response.
pub struct BuiltinCheckPermit {
    owner: Arc<ProjectGate>,
    revision: u64,
    digest: String,
    recipe: BuiltinProjectCheck,
    fixed_source: Option<(String, usize)>,
    launch_until: Instant,
    deadline: CheckDeadline,
}

impl BuiltinCheckPermit {
    pub(in crate::swarm) fn launch_expired(&self) -> bool {
        Instant::now() >= self.launch_until || self.deadline.expired()
    }
    // Only this confirmed fixed recipe can replace the *running* broker
    // deadline. A queued/confirmed job still has the original 120-second cap.
    pub(in crate::swarm) fn fixed_execution_deadline(&self) -> Option<Instant> {
        self.recipe.is_oms_login().then_some(self.deadline.expires)
    }
}

/// A local pass/fail is only data. This private conversion does not mint
/// a scheduler receipt; the existing joined admission/acceptance must do so.
fn portable_record_parts(outcome: PortableOutcome) -> (CheckStatus, String) {
    match outcome {
        PortableOutcome::Passed(output) => (CheckStatus::Passed, output),
        PortableOutcome::Failed(output) => (CheckStatus::Failed, output),
    }
}

/// Submit only one host-selected private snapshot. The worker has no path
/// capability whatsoever; enrollment validation stays in the native host.
fn validate_oms_login(
    job: &ProjectCheckJob,
    stopping: &ProjectCheckCancellation<'_>,
    approved_source: Option<&(String, usize)>,
    launch_until: Instant,
) -> Result<(CheckStatus, String)> {
    let source = oms_login_source(&job.files)?.as_bytes();
    ensure!(
        job.session.is_some()
            && approved_source.is_some_and(
                |(digest, length)| *length == source.len() && *digest == super::digest(source)
            ),
        "fixed OMS login input differs from the confirmed exact source"
    );
    // Recheck *again* on the blocking worker, not just during native consent
    // or capture. Renaming/replacing the original or retiring the enrollment
    // while the request is queued must never authorize a later transfer.
    let original = check_oms_login_origin(&job.placement)?;
    let root = job.placement.original_path();
    let should_stop = || {
        stopping.is_cancelled()
            || !job.owner.live().is_ok_and(|state| {
                state
                    .current
                    .as_ref()
                    .is_some_and(|version| version.matches_tree(job.revision, &job.digest))
            })
            // The registry alone could now legitimately name a *different*
            // directory at the same spelling. Recheck the pinned user-owned
            // handle too, including the same-connection pre-write callback.
            || check_oms_login_origin(&job.placement).is_err()
    };
    ensure!(
        Instant::now() < launch_until && !should_stop(),
        "fixed OMS login authority retired before actual worker launch"
    );
    match fixed_login::check(
        root,
        original,
        source,
        &job.digest,
        launch_until,
        should_stop,
    ) {
        fixed_login::FixedLoginResult::Passed(note) => Ok((CheckStatus::Passed, note)),
        fixed_login::FixedLoginResult::Failed(note) => Ok((CheckStatus::Failed, note)),
        fixed_login::FixedLoginResult::Blocked(reason) => anyhow::bail!(
            "fixed OMS login infrastructure blocked: {reason}; no application receipt"
        ),
        fixed_login::FixedLoginResult::Cancelled => {
            anyhow::bail!("fixed OMS login was cancelled or retired; no application receipt")
        }
    }
}

/// Called only by the trusted native supervisor; the supervisor must
/// join before offering this value to the current project owner.
pub(in crate::swarm) fn run_builtin_check(
    job: ProjectCheckJob,
    permit: BuiltinCheckPermit,
    cancel: &CancellationToken,
) -> Result<CompletedProjectCheck> {
    let started = Instant::now();
    ensure!(
        !permit.launch_expired(),
        "built-in checker launch approval expired"
    );
    let BuiltinCheckPermit {
        owner,
        revision,
        digest,
        recipe,
        fixed_source,
        launch_until,
        deadline,
    } = permit;
    ensure!(
        Arc::ptr_eq(&owner, &job.owner) && revision == job.revision && digest == job.digest,
        "built-in checker permit belongs to a different private revision"
    );
    let stopping = ProjectCheckCancellation {
        owner: &job.owner.stopped,
        external: cancel,
        session: job.session.as_ref(),
        deadline: Some(&deadline),
    };
    ensure!(
        !stopping.is_cancelled(),
        "built-in checker retired before start"
    );
    let selected = job
        .files
        .get(recipe.path())
        .context("unselected built-in checker input")?;
    let evidence = if recipe.is_oms_login() {
        ProjectCheckEvidence::FixedOmsLogin
    } else if recipe.is_approved_native() {
        ProjectCheckEvidence::ApprovedNativeCases
    } else {
        ProjectCheckEvidence::BuiltinHostChecks
    };
    let (status, output) = match &recipe.kind {
        BuiltinCheckKind::OmsLogin => {
            validate_oms_login(&job, &stopping, fixed_source.as_ref(), launch_until)?
        }
        BuiltinCheckKind::Portable(portable) => {
            portable_record_parts(portable.run(selected.bytes.as_deref(), &stopping)?)
        }
        BuiltinCheckKind::Native(spec) => {
            ensure!(
                job.session.is_some(),
                "approved native checker requires a live native session"
            );
            // Only the host outcome is suitable for a model/reviewer. The
            // child's actual output, argv, input, oracle and runtime paths
            // are private even if they are useful local diagnostics.
            let (status, _) = spec.run(&job, &stopping, launch_until)?;
            let output = match status {
                CheckStatus::Passed => format!("All {} approved offline native cases passed on the selected private revision; no other behavior was checked.", spec.case_count()),
                CheckStatus::Failed => "The selected private revision failed its approved offline native case check; process output and oracle remain private.".into(),
                CheckStatus::Blocked | CheckStatus::Skipped => anyhow::bail!("approved native checker did not return a case result"),
            };
            (status, output)
        }
    };
    let _live = job.owner.live()?;
    ensure!(
        !stopping.is_cancelled(),
        "built-in checker retired after parsing"
    );
    let planned = recipe.planned();
    Ok(CompletedProjectCheck {
        owner: Arc::clone(&job.owner),
        revision: job.revision,
        digest: job.digest,
        session: job.session,
        operation: cancel.clone(),
        deadline: Some(deadline),
        retention: job.retention,
        evidence,
        checks: vec![CheckRecord {
            name: planned.name,
            command: planned.command,
            status,
            // No inferred host exit code. The fixed worker attests to its
            // bounded application result; JSON and JS are in-process checks.
            exit_code: None,
            output,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }],
    })
}

#[cfg(test)]
mod oms_login_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_js_oracle_is_canonical_bounded_and_distinct() {
        let first = BuiltinProjectCheck::javascript(
            "logic.js".into(),
            r#"[{"input":{"n":2},"expected":4}]"#,
        )
        .unwrap();
        let same = BuiltinProjectCheck::javascript(
            "logic.js".into(),
            r#" [ { "expected": 4, "input": { "n": 2 } } ] "#,
        )
        .unwrap();
        let changed = BuiltinProjectCheck::javascript(
            "logic.js".into(),
            r#"[{"input":{"n":2},"expected":5}]"#,
        )
        .unwrap();
        assert_eq!(first, same);
        assert_ne!(first.planned(), changed.planned());
        assert!(!first.planned().command.contains("expected"));
        let (parsed, remainder) = BuiltinProjectCheck::javascript_prefix(
            "logic.js".into(),
            r#"[{ "input": "two words", "expected":"two words" }] --budget 50 fix this"#,
        )
        .unwrap();
        assert_eq!(remainder, "--budget 50 fix this");
        assert_eq!(parsed.javascript_oracle().unwrap().2, 1);
        let crate::swarm::SwarmSlashAction::ProjectRun { prompt, overrides, selection } =
            crate::swarm::parse_swarm_slash_args(
                r#"--project-file logic.js --check-js logic.js [{ "input": 2, "expected":4 }] --budget 50 fix behavior"#).unwrap()
        else { panic!("actual native project command") };
        assert_eq!(prompt, "fix behavior");
        assert_eq!(overrides.token_budget, Some(50));
        assert_eq!(selection.builtin_checks().len(), 1);
        assert!(selection.builtin_checks()[0]
            .planned()
            .command
            .starts_with("builtin:pure-js logic.js "));

        for invalid in [
            "[]",
            "{}",
            r#"[{"input":0}]"#,
            r#"[{"input":0,"expected":0,"extra":true}]"#,
            r#"[{"input":0,"input":1,"expected":0}]"#,
        ] {
            assert!(
                BuiltinProjectCheck::javascript("logic.js".into(), invalid).is_err(),
                "{invalid}"
            );
        }
        let oversized = format!(r#"[{{"input":"{}","expected":0}}]"#, "a".repeat(4096));
        assert!(BuiltinProjectCheck::javascript("logic.js".into(), &oversized).is_err());
        assert!(BuiltinProjectCheck::javascript("../outside.js".into(), "[{}]").is_err());
        assert!(BuiltinProjectCheck::javascript_prefix(
            "logic.js".into(),
            r#"[{"input":0,"expected":0}]bad"#
        )
        .is_err());
        let repeated = [r#"{"input":0,"expected":0}"#; 9].join(",");
        assert!(
            BuiltinProjectCheck::javascript("logic.js".into(), &format!("[{repeated}]")).is_err()
        );
        assert!(super::super::ProjectSelection::new(vec!["other.js".into()])
            .unwrap()
            .with_builtin_checks(vec![first.clone()])
            .is_err());
        assert!(super::super::ProjectSelection::new(vec!["logic.js".into()])
            .unwrap()
            .with_builtin_checks(vec![first, changed])
            .is_err());
    }

    #[test]
    fn json_checker_recipe_is_only_one_display_safe_json_path() {
        assert_eq!(
            BuiltinProjectCheck::json("config/model.json".into())
                .unwrap()
                .planned()
                .command,
            "builtin:json-syntax config/model.json"
        );
        for invalid in [
            "../hidden.json",
            "path; command.json",
            "not-json.txt",
            ".git/config.json",
            "/abs.json",
        ] {
            assert!(
                BuiltinProjectCheck::json(invalid.into()).is_err(),
                "{invalid}"
            );
        }
    }
}
