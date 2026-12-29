//! One independently confirmed native Coordinator or Reviewer decision.
//! It shares the project's existing counted ledger, not its Worker consent.
//! A decision is an inert proposal/analysis, never a checker or write permit.

use super::super::provider_admission::{
    dispatch_prepared_native_invocation, NativeTransportSelection, OwnedNativeRoleResult,
    PreparedNativeInvocation,
};
use super::{
    native_worker_contract::ensure_project, review_fingerprint, same_checks, state_error,
    with_usage, workspace_diff, BackendError, CallUsage, PlanOutput, PlannedCheck, PlannedTask,
    ReviewInput, StepError,
};
use crate::session::client::{Conversation, NativeRolePublication};
use crate::swarm::{
    project_tree::{ProjectCheckDisclosure, ProjectGate, ProjectRoleLease},
    ApprovedRoleConsent, BoardEntry, BoardEntryKind, CheckStatus, FindingSeverity,
    NativeProjectWorkerSettings, PrivateProjectWorktree, ProjectCheckEvidence, ProjectCheckReceipt,
    ProviderRoleOffer, ProviderRoleRequest, ReviewFinding, ReviewVerdict, SwarmHostIntake,
    SwarmPlan, SwarmRole,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Each decision role explicitly selects its own profile/model and caps.
/// The common run limits must exactly match the owner's existing ledger.
pub type NativeProjectDecisionSettings = NativeProjectWorkerSettings;

enum DecisionKind {
    Coordinator {
        selected: Vec<String>,
        required_checks: Vec<PlannedCheck>,
    },
    Reviewer {
        selected: Vec<String>,
        evidence_sha256: String,
        checks_sha256: [u8; 32],
        evidence: ProjectCheckEvidence,
        all_checks_passed: bool,
    },
}

impl DecisionKind {
    fn role(&self) -> SwarmRole {
        match self {
            Self::Coordinator { .. } => SwarmRole::Coordinator,
            Self::Reviewer { .. } => SwarmRole::Reviewer,
        }
    }
}

struct DecisionStamp {
    owner: Arc<ProjectGate>,
    run_id: String,
    revision: u64,
    tree_sha256: String,
    kind: DecisionKind,
    lease: ProjectRoleLease,
}

impl DecisionStamp {
    fn current(&self, tree: &PrivateProjectWorktree) -> Result<()> {
        ensure!(
            tree.owns_gate(&self.owner)
                && tree.run_id() == self.run_id
                && tree.revision() == self.revision
                && tree.tree_sha256() == self.tree_sha256,
            "native decision belongs to another private revision"
        );
        // Private disk identity and contents must still be valid. No original
        // project read and no filesystem operation under a publication lock.
        drop(self.lease.live()?);
        drop(tree.observe(&[])?);
        Ok(())
    }
}

/// The exact counted approval document, separate from all other role offers.
pub struct NativeProjectDecisionOffer {
    inner: ProviderRoleOffer,
    stamp: DecisionStamp,
}

impl NativeProjectDecisionOffer {
    #[must_use]
    pub fn approval(&self) -> &ProviderRoleOffer {
        &self.inner
    }
    pub(super) fn reviewer_evidence_sha256(&self) -> Option<&str> {
        match &self.stamp.kind {
            DecisionKind::Coordinator { .. } => None,
            DecisionKind::Reviewer {
                evidence_sha256, ..
            } => Some(evidence_sha256),
        }
    }
}

/// One directly confirmed native decision invocation.
pub struct NativeProjectDecisionConsent {
    inner: ApprovedRoleConsent,
    stamp: DecisionStamp,
}

/// One independently settled role result. It cannot create a native checker
/// permit, accepted independent review, worktree edit, or reviewed artifact.
pub struct NativeProjectDecisionResult {
    stamp: DecisionStamp,
    publication: NativeRolePublication,
    usage: CallUsage,
    text: String,
}

/// Reviewer analysis includes exact evidence provenance, not verification.
/// A model's positive assessment never certifies checks or permits export.
pub struct NativeProjectReviewAnalysis {
    pub revision: u64,
    pub evidence_sha256: String,
    pub check_evidence: ProjectCheckEvidence,
    pub all_checks_passed: bool,
    pub verdict: ReviewVerdict,
    pub usage: CallUsage,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTask {
    id: String,
    worker_name: String,
    title: String,
    instructions: String,
    context_files: Vec<String>,
    owned_files: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCheck {
    name: String,
    command: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePlan {
    summary: String,
    tasks: Vec<WireTask>,
    checks: Vec<WireCheck>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireFinding {
    id: String,
    severity: FindingSeverity,
    file: Option<String>,
    summary: String,
    suggestion: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReview {
    approved: bool,
    summary: String,
    findings: Vec<WireFinding>,
}

fn bounded(text: &str, limit: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= limit
        && text
            .chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\t' | '\n'))
}

fn scoped(paths: &[String], selected: &[String]) -> bool {
    paths.len() <= selected.len()
        && paths.iter().all(|path| selected.contains(path))
        && paths.iter().collect::<BTreeSet<_>>().len() == paths.len()
}

fn valid_check_descriptions(checks: &[PlannedCheck]) -> bool {
    !checks.is_empty()
        && checks.len() <= 32
        && checks
            .iter()
            .map(|c| &c.name)
            .collect::<BTreeSet<_>>()
            .len()
            == checks.len()
        && checks
            .iter()
            .all(|check| bounded(&check.name, 128) && bounded(&check.command, 1024))
}

fn explicit_corrections(corrections: &[BoardEntry]) -> bool {
    corrections.len() <= 32
        && corrections.iter().all(|entry| {
            entry.kind == BoardEntryKind::UserCorrection
                && entry.author == "user"
                && entry.role == SwarmRole::Coordinator
                && entry.task_id.is_none()
                && entry.detail.as_deref() == Some(entry.summary.as_str())
                && bounded(&entry.summary, 4096)
        })
}

fn decode_plan(text: &str, selected: &[String], required: &[PlannedCheck]) -> Result<SwarmPlan> {
    let wire: WirePlan = serde_json::from_str(text)
        .map_err(|_| anyhow::anyhow!("coordinator returned malformed typed plan"))?;
    ensure!(
        bounded(&wire.summary, 4096)
            && !wire.tasks.is_empty()
            && wire.tasks.len() <= 128
            && wire
                .tasks
                .iter()
                .map(|task| &task.id)
                .collect::<BTreeSet<_>>()
                .len()
                == wire.tasks.len(),
        "coordinator plan exceeds admitted bounds or contains duplicate tasks"
    );
    for task in &wire.tasks {
        ensure!(
            bounded(&task.id, 128)
                && bounded(&task.worker_name, 128)
                && bounded(&task.title, 1024)
                && bounded(&task.instructions, 4096)
                && !task.owned_files.is_empty()
                && scoped(&task.owned_files, selected)
                && scoped(&task.context_files, selected),
            "coordinator task exceeds the explicitly selected project scope"
        );
    }
    let checks: Vec<_> = wire
        .checks
        .into_iter()
        .map(|check| PlannedCheck {
            name: check.name,
            command: check.command,
        })
        .collect();
    ensure!(
        same_checks(&checks, required),
        "coordinator changed the requested verification descriptions"
    );
    Ok(SwarmPlan {
        summary: wire.summary,
        tasks: wire
            .tasks
            .into_iter()
            .map(|task| PlannedTask {
                id: task.id,
                worker_name: task.worker_name,
                title: task.title,
                instructions: task.instructions,
                context_files: task.context_files,
                owned_files: task.owned_files,
            })
            .collect(),
        checks,
    })
}

fn decode_review(text: &str, selected: &[String]) -> Result<ReviewVerdict> {
    let wire: WireReview = serde_json::from_str(text)
        .map_err(|_| anyhow::anyhow!("reviewer returned malformed typed analysis"))?;
    ensure!(
        bounded(&wire.summary, 4096)
            && wire.findings.len() <= 128
            && wire
                .findings
                .iter()
                .map(|finding| &finding.id)
                .collect::<BTreeSet<_>>()
                .len()
                == wire.findings.len(),
        "reviewer analysis exceeds admitted bounds or duplicates findings"
    );
    for finding in &wire.findings {
        ensure!(
            bounded(&finding.id, 128)
                && bounded(&finding.summary, 4096)
                && finding
                    .suggestion
                    .as_deref()
                    .is_none_or(|text| bounded(text, 4096))
                && finding
                    .file
                    .as_ref()
                    .is_none_or(|file| selected.contains(file)),
            "reviewer finding exceeds the explicitly selected project scope"
        );
    }
    Ok(ReviewVerdict {
        approved: wire.approved,
        summary: wire.summary,
        findings: wire
            .findings
            .into_iter()
            .map(|finding| ReviewFinding {
                id: finding.id,
                severity: finding.severity,
                file: finding.file,
                summary: finding.summary,
                suggestion: finding.suggestion,
            })
            .collect(),
    })
}

fn checks_digest(checked: &ProjectCheckDisclosure) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(checked.checks())?).into())
}

impl NativeProjectDecisionResult {
    pub(super) fn settled_usage(&self) -> CallUsage {
        self.usage
    }

    fn accept_current(
        &self,
        tree: &PrivateProjectWorktree,
        cancel: &CancellationToken,
    ) -> Result<(), StepError> {
        self.stamp
            .current(tree)
            .map_err(|error| with_usage(error, self.usage))?;
        let owner = self
            .stamp
            .owner
            .live()
            .map_err(|error| with_usage(error, self.usage))?;
        let current = self.publication.commit(cancel, || ());
        drop(owner);
        current
            .map_err(|(_, reason)| StepError::new(BackendError::Blocked(reason.into()), self.usage))
    }

    /// A plan describes proposed tasks and required check descriptions.
    /// It grants neither model/tool execution nor any new path authority.
    pub fn accept_plan(
        self,
        tree: &PrivateProjectWorktree,
        cancel: &CancellationToken,
    ) -> Result<PlanOutput, StepError> {
        let DecisionKind::Coordinator {
            selected,
            required_checks,
        } = &self.stamp.kind
        else {
            return Err(StepError::new(
                BackendError::Blocked("a Reviewer result cannot become a Coordinator plan".into()),
                self.usage,
            ));
        };
        let plan = decode_plan(&self.text, selected, required_checks)
            .map_err(|error| with_usage(error, self.usage))?;
        self.accept_current(tree, cancel)?;
        Ok(PlanOutput {
            plan,
            usage: self.usage,
        })
    }

    /// Independent analysis of exact private evidence. Even an approved
    /// verdict is only model output; this function cannot mint a reviewed patch.
    pub fn accept_review_analysis(
        self,
        tree: &PrivateProjectWorktree,
        checked: &ProjectCheckReceipt,
        cancel: &CancellationToken,
    ) -> Result<NativeProjectReviewAnalysis, StepError> {
        let disclosure = tree
            .reviewer_disclosure(&[checked])
            .map_err(|error| with_usage(error, self.usage))?;
        self.accept_review_disclosure(tree, &disclosure, cancel)
    }

    pub(super) fn accept_review_disclosure(
        self,
        tree: &PrivateProjectWorktree,
        checked: &ProjectCheckDisclosure,
        cancel: &CancellationToken,
    ) -> Result<NativeProjectReviewAnalysis, StepError> {
        let DecisionKind::Reviewer {
            selected,
            evidence_sha256,
            checks_sha256,
            evidence,
            all_checks_passed,
        } = &self.stamp.kind
        else {
            return Err(StepError::new(
                BackendError::Blocked(
                    "a Coordinator result cannot become a fresh Reviewer analysis".into(),
                ),
                self.usage,
            ));
        };
        tree.validate_check_disclosure(checked)
            .map_err(|error| with_usage(error, self.usage))?;
        ensure_same_checks(checked, *checks_sha256, *evidence)
            .map_err(|error| with_usage(error, self.usage))?;
        let verdict =
            decode_review(&self.text, selected).map_err(|error| with_usage(error, self.usage))?;
        self.accept_current(tree, cancel)?;
        Ok(NativeProjectReviewAnalysis {
            revision: self.stamp.revision,
            evidence_sha256: evidence_sha256.clone(),
            check_evidence: *evidence,
            all_checks_passed: *all_checks_passed,
            verdict,
            usage: self.usage,
        })
    }
}

fn ensure_same_checks(
    checked: &ProjectCheckDisclosure,
    digest: [u8; 32],
    evidence: ProjectCheckEvidence,
) -> Result<()> {
    ensure!(
        checked.evidence() == evidence && checks_digest(checked)? == digest,
        "current host check evidence differs from the separately approved reviewer request"
    );
    Ok(())
}

struct DecisionPayload {
    stamp: DecisionStamp,
    task_json: String,
    selected_context: Vec<String>,
}

fn decision_payload(
    owner: Arc<ProjectGate>,
    tree: &PrivateProjectWorktree,
    kind: DecisionKind,
    task: serde_json::Value,
    selected_context: Vec<String>,
) -> Result<DecisionPayload> {
    let stamp = DecisionStamp {
        owner,
        run_id: tree.run_id().to_owned(),
        revision: tree.revision(),
        tree_sha256: tree.tree_sha256(),
        kind,
        lease: tree.capture_role_snapshot(&[], true)?.lease,
    };
    let task_json = serde_json::to_string(&serde_json::json!({
        "run_id":stamp.run_id,
        "private_revision":stamp.revision,
        "tree_sha256":stamp.tree_sha256,
        "decision":task,
    }))?;
    Ok(DecisionPayload {
        stamp,
        task_json,
        selected_context,
    })
}

struct StartedDecision {
    stamp: DecisionStamp,
    expires: Instant,
}

fn start_decision(
    host: &SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    consent: NativeProjectDecisionConsent,
    cancel: &CancellationToken,
) -> Result<(StartedDecision, ApprovedRoleConsent), StepError> {
    ensure_project(host, conversation, tree).map_err(state_error)?;
    consent.stamp.current(tree).map_err(state_error)?;
    if cancel.is_cancelled() {
        return Err(BackendError::Cancelled.into());
    }
    let started = StartedDecision {
        stamp: consent.stamp,
        expires: consent.inner.expires_at(),
    };
    Ok((started, consent.inner))
}

pub(super) struct PreparedDecisionInvocation {
    started: StartedDecision,
    dispatch: PreparedNativeInvocation,
    cancel: CancellationToken,
}

impl PreparedDecisionInvocation {
    pub(super) fn accounting(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<crate::client::restricted_budget::NativeAttemptAccounting>>
    {
        self.dispatch.accounting()
    }
    pub(super) fn expires_at(&self) -> Instant {
        self.started.expires
    }
}

pub(super) async fn dispatch_owned_decision(
    invocation: PreparedDecisionInvocation,
    transport: NativeTransportSelection,
) -> Result<NativeProjectDecisionResult, StepError> {
    let output =
        dispatch_prepared_native_invocation(invocation.dispatch, &invocation.cancel, transport)
            .await
            .map_err(state_error)?;
    seal_decision(invocation.started, output, &invocation.cancel)
}

fn seal_decision(
    started: StartedDecision,
    result: OwnedNativeRoleResult,
    cancel: &CancellationToken,
) -> Result<NativeProjectDecisionResult, StepError> {
    let OwnedNativeRoleResult {
        output: result,
        publication,
    } = result;
    let usage = result
        .confirmed_attempt_usage
        .map_or_else(CallUsage::default, CallUsage::from);
    let pending = result.unconfirmed_attempt;
    // Preserve an already-observed refusal/receipt failure for this exact
    // invocation. A later sibling stop cannot turn it into an unobserved
    // cancellation. The actual user's run cancellation still wins at fold.
    if let Some(reason) = result.pause_reason {
        return Err(StepError::new(BackendError::Paused(reason), usage)
            .with_unconfirmed_charge(pending)
            .with_provider_evidence(true));
    }
    if cancel.is_cancelled() && !result.observed_failure {
        return Err(StepError::new(BackendError::Cancelled, usage).with_unconfirmed_charge(pending));
    }
    if let Some(reason) = result.blocked_reason {
        return Err(StepError::new(BackendError::Blocked(reason), usage)
            .with_unconfirmed_charge(pending)
            .with_provider_evidence(result.observed_failure));
    }
    let text = result
        .text
        .filter(|_| result.confirmed_attempt_usage.is_some())
        .context("native decision has no individually settled generation receipt")
        .map_err(|error| with_usage(error, usage).with_unconfirmed_charge(pending))?;
    drop(
        started
            .stamp
            .lease
            .live()
            .map_err(|error| with_usage(error, usage))?,
    );
    let publication = publication
        .context("native decision result became stale")
        .map_err(|error| with_usage(error, usage))?;
    Ok(NativeProjectDecisionResult {
        stamp: started.stamp,
        publication,
        usage,
        text,
    })
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "separate typed native Coordinator and Reviewer consent"
)]
impl SwarmHostIntake {
    fn prepare_decision(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        payload: DecisionPayload,
        settings: NativeProjectDecisionSettings,
    ) -> Result<NativeProjectDecisionOffer> {
        let role = payload.stamp.kind.role();
        let inner = self.prepare_native_decision_role(
            conversation,
            tree,
            ProviderRoleRequest {
                role,
                provider_id: settings.provider_id,
                model_slug: settings.model_slug,
                selected_files: payload.selected_context,
                task: payload.task_json,
                total_token_limit: settings.total_token_limit,
                total_count_requests: settings.total_count_requests,
                total_generation_requests: settings.total_generation_requests,
                output_token_limit: settings.output_token_limit,
            },
            role,
        )?;
        payload.stamp.current(tree)?;
        Ok(NativeProjectDecisionOffer {
            inner,
            stamp: payload.stamp,
        })
    }

    /// Explicit coordinator proposal over the selected project path names
    /// and optionally selected private file contents. Check descriptions
    /// are proposed requirements, not permission to execute a command.
    pub fn prepare_native_project_coordinator(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: &str,
        required_checks: &[PlannedCheck],
        selected_context: Vec<String>,
        settings: NativeProjectDecisionSettings,
    ) -> Result<NativeProjectDecisionOffer> {
        self.epoch = Arc::new(());
        let owner = ensure_project(self, conversation, tree)?;
        let selected: Vec<_> = tree.selected_files().map(str::to_owned).collect();
        ensure!(bounded(request,4096) && valid_check_descriptions(required_checks) && scoped(&selected_context,&selected),
            "a bounded explicit coordinator scope and unique verification descriptions are required");
        ensure!(!tree.fixed_login_role_scope() || selected_context.is_empty(),
            "fixed OMS login Coordinator uses only selected path names and checks, never source contents");
        let task = serde_json::json!({
            "kind":"private-project-coordinator-v1",
            "request":request,
            "selected_paths":selected,
            "required_check_descriptions":required_checks,
            "output_contract":"Return one JSON object with summary, tasks (each id, worker_name, title, instructions, owned_files, context_files), checks (each name, command exactly the requested descriptions). All paths must be selected. If the actual task needs another relevant check, report that requirement in checks even if it is not enrolled, so the host blocks rather than substituting an unrelated check. Never claim JSON syntax or narrow registered pure JS vectors suffice for untested application behavior. Pure JS is a synchronous standalone function expression taking and returning JSON strings; no Node, modules, or tools. Propose only; the checks are descriptions, not execution authorization."
        });
        let payload = decision_payload(
            owner,
            tree,
            DecisionKind::Coordinator {
                selected,
                required_checks: required_checks.to_vec(),
            },
            task,
            selected_context,
        )?;
        self.prepare_decision(conversation, tree, payload, settings)
    }

    /// A fresh independent Reviewer offer discloses the untruncated current
    /// private diff and exact host-issued current check records. Missing
    /// native checker authority refuses instead of inventing evidence.
    pub fn prepare_native_project_reviewer(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: NativeReviewerRequest<'_>,
        settings: NativeProjectDecisionSettings,
    ) -> Result<NativeProjectDecisionOffer> {
        self.epoch = Arc::new(());
        let disclosure = tree.reviewer_disclosure(&[input.checked])?;
        self.prepare_native_reviewer_disclosure(
            conversation,
            tree,
            NativeReviewDisclosureRequest {
                round: input.round,
                request: input.request,
                checked: &disclosure,
                user_corrections: input.user_corrections,
            },
            settings,
        )
    }

    pub(super) fn prepare_native_reviewer_disclosure(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: NativeReviewDisclosureRequest<'_>,
        settings: NativeProjectDecisionSettings,
    ) -> Result<NativeProjectDecisionOffer> {
        self.epoch = Arc::new(());
        let owner = ensure_project(self, conversation, tree)?;
        tree.validate_check_disclosure(input.checked)?;
        ensure!(
            input.round > 0 && bounded(input.request, 4096) && explicit_corrections(input.user_corrections),
            "bounded independent reviewer request with explicitly selected user corrections required"
        );
        let review = tree.review_input()?;
        let selected: Vec<_> = tree.selected_files().map(str::to_owned).collect();
        let exact = ReviewInput {
            round: input.round,
            request: input.request.to_owned(),
            diff: workspace_diff(&review),
            checks: input.checked.checks().to_vec(),
            user_corrections: input.user_corrections.to_vec(),
        };
        let reviewer = format!("{}:{}", settings.provider_id, settings.model_slug);
        let evidence_sha256 = review_fingerprint(&review, &exact, &reviewer)?;
        let task = serde_json::json!({
            "kind":"private-project-reviewer-v1",
            "round":input.round,
            "request":input.request,
            "reviewer":reviewer,
            "evidence_sha256":evidence_sha256,
            "selected_paths":selected,
            "exact_diff":exact.diff.unified_diff,
            "changed_files":exact.diff.changed_files,
            "check_evidence": match input.checked.evidence() {
                ProjectCheckEvidence::SyntheticTypedFixture => "synthetic typed fixture only; never native OS proof",
                ProjectCheckEvidence::BuiltinHostChecks => "actual host built-in checks of exact selected private revision; each recorded command identifies JSON syntax or pure JS registered vectors only; not native application tests or OS process receipts",
                ProjectCheckEvidence::FixedOmsLogin => "joined application check: the exact selected cli/src/prefs.rs private revision over the fixed public OMS base; the check record says whether compilation failed or two-terminal login actually ran; no other checkout files, commands, projects, or platforms were checked",
                ProjectCheckEvidence::ApprovedNativeCases => "joined isolated native check on the exact selected private revision. The check record reports only whether the cases in the user-selected manifest passed. The program, argv, runtime and oracle remain private. Do not infer coverage of other behavior, tests, projects or platforms.",
            },
            "check_records":exact.checks,
            "user_corrections":exact.user_corrections,
            "output_contract":"Return one JSON object with approved (boolean), summary, findings (each id, severity blocking/warning/info, file or null, summary, suggestion or null). Block approval for missing task-relevant check evidence; JSON syntax does not establish application behavior; pure JS vector success demonstrates only those registered case results; a fixed OMS login result covers only the named overlay and login behavior. This is independent analysis, not verification or permission to apply anything."
        });
        let kind = DecisionKind::Reviewer {
            selected,
            evidence_sha256,
            checks_sha256: checks_digest(input.checked)?,
            evidence: input.checked.evidence(),
            all_checks_passed: input
                .checked
                .checks()
                .iter()
                .all(|check| check.status == CheckStatus::Passed),
        };
        let payload = decision_payload(owner, tree, kind, task, vec![])?;
        self.prepare_decision(conversation, tree, payload, settings)
    }

    /// Consume only the particular native decision's complete display and
    /// fresh direct challenge. No previous role consent can substitute.
    pub fn confirm_native_project_decision(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeProjectDecisionOffer,
        typed_code: &str,
        expires: Instant,
    ) -> Result<NativeProjectDecisionConsent> {
        if let Err(error) = offer.stamp.current(tree) {
            self.epoch = Arc::new(());
            return Err(error);
        }
        let inner =
            self.confirm_provider_role(conversation, tree, offer.inner, typed_code, expires)?;
        Ok(NativeProjectDecisionConsent {
            inner,
            stamp: offer.stamp,
        })
    }

    pub(super) fn prepare_owned_decision_dispatch(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectDecisionConsent,
        cancel: &CancellationToken,
    ) -> Result<PreparedDecisionInvocation, StepError> {
        let (started, inner) = start_decision(self, conversation, tree, consent, cancel)?;
        let dispatch = self
            .prepare_owned_dispatch(conversation, tree, inner, cancel)
            .map_err(state_error)?;
        Ok(PreparedDecisionInvocation {
            started,
            dispatch,
            cancel: cancel.clone(),
        })
    }

    /// One explicitly approved decision. No full project route is enrolled.
    pub async fn execute_native_project_decision(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectDecisionConsent,
        cancel: &CancellationToken,
    ) -> Result<NativeProjectDecisionResult, StepError> {
        let invocation =
            self.prepare_owned_decision_dispatch(conversation, tree, consent, cancel)?;
        dispatch_owned_decision(invocation, NativeTransportSelection::Official).await
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) async fn execute_native_project_decision_fixture(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectDecisionConsent,
        cancel: &CancellationToken,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) -> Result<NativeProjectDecisionResult, StepError> {
        let invocation =
            self.prepare_owned_decision_dispatch(conversation, tree, consent, cancel)?;
        dispatch_owned_decision(invocation, NativeTransportSelection::Fixture(fixture)).await
    }
}

pub(super) struct NativeReviewDisclosureRequest<'a> {
    pub(super) round: u32,
    pub(super) request: &'a str,
    pub(super) checked: &'a ProjectCheckDisclosure,
    pub(super) user_corrections: &'a [BoardEntry],
}

/// Explicit native request for a fresh independent review.
///
/// Corrections are user-selected context subject to the same exact native
/// disclosure approval. Their shape is checked to exclude Worker/Reviewer
/// records; this library input alone does not establish board provenance.
pub struct NativeReviewerRequest<'a> {
    pub round: u32,
    pub request: &'a str,
    pub checked: &'a ProjectCheckReceipt,
    pub user_corrections: &'a [BoardEntry],
}
