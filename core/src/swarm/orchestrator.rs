//! Core swarm orchestration loop.
//!
//! Coordinates planning, isolated concurrent workers with serialized
//! overlapping writes, verification checks, fresh independent review, bounded
//! repair rounds, reactive message board wakeups, budget/progress/cancellation
//! guards, and live events.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
#[cfg(test)]
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::board::{BoardEntry, BoardEntryKind, MessageBoard, NewBoardEntry};
use super::config::{
    resolve_limits, PauseReason, PresetLimits, ResolvedAssignments, RoleAssignment, RoleUsage,
    SwarmPreset, SwarmRole, SwarmRunOverrides, SwarmUserConfig, UsageSummary,
};
use super::events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, RosterEntry, SwarmEvent, SwarmOutcome, SwarmPlan, SwarmReport, TaskRecord,
    TaskStatus, WorkerState,
};
use super::sqlite_authority::{
    PrivateWorkspaceGrant, PrivateWorkspaceRun, SCRATCH_CONTENTS, SCRATCH_NAME,
};
use super::workspace::{WorkspaceDiff, WorkspaceSnapshot, WriteCoordinator};
use crate::policy::Policy;
use crate::session::client::{Conversation, IdleScratchBinding};
#[cfg(test)]
use crate::{
    agent::{AgentState, MailType},
    client::{message::Message, LlmClient},
    engine::EngineBuilder,
    project_config::{MiddlewareActivation, ToolActivation},
    protocol::EventMsg,
    session::Session,
};

mod project_admission;
mod project_check_admission;
mod provider_admission;
pub use provider_admission::{ApprovedRoleConsent, ProviderRoleOffer, ProviderRoleRequest};
pub(crate) use provider_admission::{CountedNativePermit, NativeRoleDispatch};
pub(in crate::swarm) mod project_execution;
use project_execution::ProjectExecution;
pub use project_execution::{
    native_checker_broker, native_worker_broker, AuthorizedProjectRoute, BuiltinProjectBrokerHost,
    BuiltinProjectPreflight, BuiltinProjectRequest, NativeApprovalRetirement, NativeApprovalWatch,
    NativeBuiltinCheckerDispatch, NativeBuiltinCheckerOffer, NativeCheckerBrokerHost,
    NativeCheckerBrokerOffer, NativeCheckerBrokerRegistration, NativeCheckerBrokerRequest,
    NativeDecisionBrokerDispatch, NativeDecisionBrokerOffer, NativeDecisionBrokerRequest,
    NativeProjectBrokerRequest, NativeProjectDecisionConsent, NativeProjectDecisionOffer,
    NativeProjectDecisionResult, NativeProjectDecisionSettings, NativeProjectReviewAnalysis,
    NativeProjectWorkerConsent, NativeProjectWorkerContractor, NativeProjectWorkerOffer,
    NativeProjectWorkerSettings, NativeReviewerRequest, NativeRoleCompletion,
    NativeWorkerBrokerDispatch, NativeWorkerBrokerHost, NativeWorkerBrokerOffer,
    NativeWorkerBrokerRegistration, NativeWorkerBrokerRequest,
};
mod worker_round;
use worker_round::{WorkerCompletion, WorkerRound};

#[cfg(feature = "private-committed-source")]
mod source_handoff;
#[cfg(feature = "private-committed-source")]
pub use source_handoff::{
    CommittedGitObjects, PrivateSourceImportOffer, PrivateSourceImportPermit,
    PrivateSourceImportReceipt, PrivateSourceSelection,
};

/// Environment variable propagated to child shells to prevent cross-process
/// recursive `/swarm` invocations.
pub const SWARM_ENV_GUARD: &str = "SAKANA_IN_SWARM";

tokio::task_local! {
    static IN_SWARM: bool;
}

/// True when executing inside a swarm task or a child shell spawned by one.
#[must_use]
pub fn is_inside_swarm() -> bool {
    IN_SWARM.try_with(|flag| *flag).unwrap_or(false)
        || std::env::var_os(SWARM_ENV_GUARD).is_some_and(|v| !v.is_empty() && v != "0")
}

/// Boxed future helper for [`SwarmBackend`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Token usage returned by one backend invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    /// Some actual input has no complete price attribution in the configured
    /// three-rate table. Its confirmed tokens still count toward the report.
    pub cache_pricing_incomplete: bool,
}
impl From<crate::swarm::ProviderAttemptUsage> for CallUsage {
    fn from(receipt: crate::swarm::ProviderAttemptUsage) -> Self {
        Self {
            input_tokens: receipt.input_tokens,
            output_tokens: receipt.output_tokens,
            cached_input_tokens: receipt.cached_input_tokens,
            cache_pricing_incomplete: receipt.cache_pricing_incomplete,
        }
    }
}

/// Outcome error from a swarm backend step.
#[derive(Clone, Debug)]
pub enum BackendError {
    /// Missing credentials or quota exhaustion: pause instead of falling back.
    Paused(PauseReason),
    /// Verification or execution is blocked by environment or policy.
    Blocked(String),
    /// Operation cancelled.
    Cancelled,
    /// Unrecoverable runtime failure.
    Failed(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paused(reason) => write!(f, "{reason}"),
            Self::Blocked(reason) => write!(f, "blocked: {reason}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Backend step error bundled with any tokens consumed before the failure so
/// failed, paused, or cancelled turns still account for actual token spend.
#[derive(Clone, Debug)]
pub struct StepError {
    pub kind: BackendError,
    pub usage: CallUsage,
    // Rare native evidence uses one allocation to keep the common error
    // small enough for direct return throughout the scheduler.
    native_evidence: Option<Box<NativeErrorEvidence>>,
}

#[derive(Clone, Debug, Default)]
struct NativeErrorEvidence {
    unconfirmed_charge: Option<crate::swarm::ProviderUnconfirmedUsage>,
    observed_failure: bool,
}

impl StepError {
    #[must_use]
    pub const fn new(kind: BackendError, usage: CallUsage) -> Self {
        Self {
            kind,
            usage,
            native_evidence: None,
        }
    }
    fn with_provider_evidence(mut self, observed: bool) -> Self {
        if observed {
            self.native_evidence
                .get_or_insert_with(Box::default)
                .observed_failure = true;
        }
        self
    }
    fn observed_provider_failure(&self) -> bool {
        self.native_evidence
            .as_ref()
            .is_some_and(|evidence| evidence.observed_failure)
    }
    #[must_use]
    pub fn unconfirmed_charge(&self) -> Option<crate::swarm::ProviderUnconfirmedUsage> {
        self.native_evidence
            .as_ref()
            .and_then(|evidence| evidence.unconfirmed_charge)
    }
    fn set_unconfirmed_charge(&mut self, charge: Option<crate::swarm::ProviderUnconfirmedUsage>) {
        if charge.is_some() {
            self.native_evidence
                .get_or_insert_with(Box::default)
                .unconfirmed_charge = charge;
        } else if let Some(evidence) = self.native_evidence.as_mut() {
            evidence.unconfirmed_charge = None;
            if !evidence.observed_failure {
                self.native_evidence = None;
            }
        }
    }
    #[must_use]
    pub fn with_unconfirmed_charge(
        mut self,
        charge: Option<crate::swarm::ProviderUnconfirmedUsage>,
    ) -> Self {
        self.set_unconfirmed_charge(charge);
        self
    }
}

impl From<BackendError> for StepError {
    fn from(kind: BackendError) -> Self {
        Self {
            kind,
            usage: CallUsage::default(),
            native_evidence: None,
        }
    }
}

/// Input handed to a worker for a single isolated execution or repair pass.
#[derive(Clone)]
pub struct WorkerInput {
    pub round: u32,
    pub request: String,
    pub task: PlannedTask,
    pub scoped_files_context: String,
    /// Only unread board entries relevant to this worker/task.
    pub board_updates: Vec<BoardEntry>,
    pub repair_feedback: Option<String>,
    /// Shared message board for reactive mid-turn wakeups.
    pub board: MessageBoard,
}

/// Result produced by a worker execution.
#[derive(Clone, Debug, Default)]
pub struct WorkerOutput {
    pub summary: String,
    pub handoff_note: Option<String>,
    pub usage: CallUsage,
}

/// Input handed to a fresh independent reviewer.
/// Deliberately excludes worker self-conclusions and transcripts.
#[derive(Clone, Debug)]
pub struct ReviewInput {
    pub round: u32,
    pub request: String,
    pub diff: WorkspaceDiff,
    /// Current-round verification check results (commands, exit codes, outputs).
    pub checks: Vec<CheckRecord>,
    pub user_corrections: Vec<BoardEntry>,
}

/// Output produced by an independent reviewer.
#[derive(Clone, Debug)]
pub struct ReviewOutput {
    pub verdict: ReviewVerdict,
    pub usage: CallUsage,
}

/// Result of a plan step.
#[derive(Clone, Debug)]
pub struct PlanOutput {
    pub plan: SwarmPlan,
    pub usage: CallUsage,
}

/// Result of running one verification check.
#[derive(Clone, Debug)]
pub struct VerifyOutput {
    pub check: CheckRecord,
    pub usage: CallUsage,
}

/// Pluggable execution backend for coordinator, workers, reviewer, and verifier.
///
/// Supplying a backend to [`start_swarm_with_backend`] trusts its code and
/// reported outcomes. The native product route constructs its own backend
/// after host admission; it does not accept a caller's implementation.
pub trait SwarmBackend: Send + Sync + 'static {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>>;

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>>;

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>>;

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>>;
}

/// Inputs required to launch a swarm run.
#[derive(Clone, Debug)]
pub struct SwarmRequest {
    pub prompt: String,
    pub cwd: PathBuf,
    pub policy: Policy,
    pub session_model: String,
    pub session_effort: Option<String>,
    pub web_search: bool,
    pub user_config: SwarmUserConfig,
    pub overrides: SwarmRunOverrides,
    pub frontend_name: String,
    pub frontend_version: String,
}

/// Live snapshot of a running or finished swarm for `/swarm status` and `/swarm board`.
#[derive(Clone, Debug, Default)]
pub struct SwarmSnapshot {
    pub run_id: String,
    pub prompt: String,
    pub active: bool,
    pub preset: SwarmPreset,
    pub round: u32,
    pub max_rounds: u32,
    pub token_budget: u64,
    pub assignments: Option<ResolvedAssignments>,
    pub roster: Vec<RosterEntry>,
    pub tasks: Vec<TaskRecord>,
    /// Checks for `round`, never a previous round.
    pub checks: Vec<CheckRecord>,
    /// The most recent accepted independent review. Its findings can be
    /// unresolved even if a subsequent round aborted without a new review.
    pub last_reviewed_round: Option<u32>,
    pub findings: Vec<ReviewFinding>,
    pub usage: UsageSummary,
    pub outcome: Option<SwarmOutcome>,
    pub report: Option<SwarmReport>,
}

/// Handle to a running background swarm. Frontends drain `events` and can stop
/// or inject targeted user corrections at any time.
pub struct SwarmHandle {
    pub run_id: String,
    pub events: mpsc::UnboundedReceiver<SwarmEvent>,
    cancel: CancellationToken,
    board: MessageBoard,
    snapshot: Arc<Mutex<SwarmSnapshot>>,
    /// The correction intake lock also orders admission against finalization.
    live_event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>>,
    task: Option<OwnedRun>,
    reap_failed: bool,
    private_run: Option<PrivateWorkspaceRun>,
    project_tree: Option<super::PrivateProjectWorktree>,
    project_execution: Option<Arc<ProjectExecution>>,
}

struct OwnedRun {
    join: tokio::task::JoinHandle<()>,
    // If the frontend unexpectedly drops its owner, ask the run to stop.
    // Explicit authorization transitions must still wait for it to finish.
    cancel_on_drop: DropGuard,
}

struct CloseLiveEvents(Arc<Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>>);

impl Drop for CloseLiveEvents {
    fn drop(&mut self) {
        // Close the correction sender on coordinator panic as well as success.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

impl SwarmHandle {
    /// Request immediate cooperative cancellation (`/swarm stop`).
    pub fn stop(&self) {
        self.cancel.cancel();
        if let Some(tree) = &self.project_tree {
            tree.revoke();
        }
        if let Some(execution) = &self.project_execution {
            execution.stop();
        }
    }

    /// Wait for the owned coordinator and its joined work. This is safe to
    /// retry after cancelling a wait: the handle is retained until completion.
    pub async fn reap(&mut self) -> anyhow::Result<()> {
        if let Some(private_run) = self.private_run.as_mut() {
            // Rebinding or ownership release must wait for the same
            // authority that orders edit acceptance to commit revocation.
            private_run.retire().await?;
        }
        anyhow::ensure!(!self.reap_failed, "swarm coordinator failed to shut down");
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        // Keep a failed handle's cancellation guard armed, but never poll a
        // completed JoinHandle again. Callers must fail closed on JoinError.
        let result = (&mut task.join).await;
        let task = self.task.take().expect("the joined task is still owned");
        if result.is_ok() {
            task.cancel_on_drop.disarm();
        } else {
            self.reap_failed = true;
        }
        result.context("swarm coordinator did not shut down cleanly")
    }

    /// Revoke this run and wait for its owned work before another operation.
    /// On timeout the revoked run is still owned: callers must not change
    /// bindings, start a turn, or accept old artifacts as if it had stopped.
    pub async fn revoke(&mut self, wait: Duration) -> anyhow::Result<()> {
        self.stop();
        tokio::time::timeout(wait, self.reap())
            .await
            .context("swarm is still stopping")?
    }

    /// Stop and join this owner before projecting its terminal accounting.
    /// No live estimate, result, board entry or project artifact crosses this
    /// boundary. An absent or mismatched final report is not evidence of zero usage.
    pub async fn revoke_with_accounting(
        &mut self,
        wait: Duration,
    ) -> anyhow::Result<Option<UsageSummary>> {
        self.revoke(wait).await?;
        let usage = self.snapshot.lock().ok().and_then(|snapshot| {
            snapshot
                .report
                .as_ref()
                .filter(|report| {
                    !snapshot.active
                        && snapshot.run_id == self.run_id
                        && report.run_id == self.run_id
                })
                .map(|report| report.usage.clone())
        });
        Ok(usage)
    }

    /// Read the first terminal freeze of this handle's own counted provider
    /// ledger. A UI event, task label or pending approval is not that evidence.
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn first_freeze_is_provider_failure(&self) -> bool {
        self.project_execution
            .as_ref()
            .and_then(|execution| execution.first_provider_freeze())
            .is_some_and(
                crate::client::restricted_budget::ProviderFreeze::observed_provider_failure,
            )
    }

    pub fn has_private_project_execution(&self) -> bool {
        self.project_execution.is_some()
    }

    /// Retrieve the accepted private artifact only after the owner has
    /// joined every role and the full verification/review gate is Verified.
    /// Its original-project export still requires a new native confirmation.
    pub fn take_verified_project(
        &mut self,
    ) -> anyhow::Result<(super::PrivateProjectWorktree, super::ReviewedProjectPatch)> {
        anyhow::ensure!(
            self.task.is_none()
                && !self.reap_failed
                && !self.cancel.is_cancelled()
                && self.snapshot().outcome == Some(SwarmOutcome::Verified),
            "private project execution is not verified and reaped"
        );
        self.project_execution
            .as_ref()
            .context("no reviewed private project")?
            .take_verified()
    }

    /// Clone the cooperative cancellation token so callers (e.g. signal
    /// handlers) can stop the swarm even while an output stream is blocked.
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// A receipt confirms this correction entered the held run's board.
    /// It does not imply a worker has seen or applied it.
    pub fn try_queue_correction(
        &self,
        expected_run: &str,
        target_worker: Option<String>,
        message: String,
    ) -> Option<BoardEntry> {
        if self.run_id != expected_run || message.trim().is_empty() {
            return None;
        }
        let round = {
            let snapshot = self.snapshot.lock().ok()?;
            if !snapshot.active
                || target_worker.as_deref().is_some_and(|name| {
                    !snapshot
                        .roster
                        .iter()
                        .any(|worker| worker.role == SwarmRole::Worker && worker.name == name)
                })
            {
                return None;
            }
            snapshot.round.max(1)
        };
        let intake = self.live_event_tx.lock().ok()?;
        let tx = intake.as_ref()?;
        let entry = self
            .board
            .post_user_correction_if(round, target_worker, message, |entry| {
                !self.cancel.is_cancelled()
                    && tx
                        .send(SwarmEvent::BoardPosted {
                            entry: entry.clone(),
                        })
                        .is_ok()
            });
        // The owner must stay live through the conditional board append, not
        // merely through enqueueing the event inside the callback.
        drop(intake);
        entry
    }

    /// Read the current live snapshot without blocking the swarm loop.
    #[must_use]
    pub fn snapshot(&self) -> SwarmSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    /// Read chronological message board entries.
    #[must_use]
    pub fn board_entries(&self) -> Vec<BoardEntry> {
        self.board.snapshot()
    }
}

/// Seal the correction intake and the current correction watermark together.
fn seal_correction_intake_if_caught_up(
    intake: &Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>,
    board: &MessageBoard,
    reviewed_through: u64,
) -> bool {
    let mut sender = intake.lock().unwrap();
    if board.latest_user_correction_seq() > reviewed_through {
        return false;
    }
    sender.take();
    true
}

/// An unconfirmed view of a single disconnected destination. Neither the
/// host epoch nor the actual backing grant is supplied by the frontend.
pub struct PrivateScratchOffer {
    epoch: Arc<()>,
    binding: IdleScratchBinding,
    session_id: String,
    destination: [u8; 16],
    code: String,
}

impl PrivateScratchOffer {
    #[must_use]
    pub fn destination(&self) -> String {
        format!("memory-{:032x}", u128::from_be_bytes(self.destination))
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub const fn virtual_file(&self) -> &'static str {
        SCRATCH_NAME
    }

    #[must_use]
    pub const fn initial_contents(&self) -> &'static str {
        SCRATCH_CONTENTS
    }

    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }
}

/// Host authorization and one-use interactive offers.
///
/// Planner JSON, tool arguments and provider preferences do not authorize a run.
/// A binding or permission transition invalidates even a same-session offer.
#[derive(Default)]
pub struct SwarmHostIntake {
    #[cfg(feature = "private-committed-source")]
    instance: Arc<()>,
    epoch: Arc<()>,
    scratch_serial: u64,
    pending: Option<PrivateWorkspaceGrant>,
    project_owner: Option<super::project_tree::ProjectOwner>,
    pub(in crate::swarm) london_worker: Option<Arc<super::london_role::LondonWorkerGrant>>,
    pub(in crate::swarm) anthropic_worker: Option<Arc<super::anthropic_role::AnthropicWorkerGrant>>,
    project_retention: Option<super::project_tree::retention::RetentionLedger>,
}

/// Stable reason for the external startup denial. Local workspace consent
/// and trusted provider billing/disclosure authority are distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLaunchDenied {
    workspace_grant_present: bool,
}

impl ModelLaunchDenied {
    pub const fn code(self) -> &'static str {
        "swarm_billing_disclosure_unenrolled"
    }
}

impl std::fmt::Display for ModelLaunchDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = if self.workspace_grant_present {
            "private workspace approval does not authorize provider billing or disclosure"
        } else {
            "/swarm requires an explicit host-approved private workspace and separate verified provider billing/disclosure authorization"
        };
        write!(f, "{}: {detail}; no workers started", self.code())
    }
}

impl std::error::Error for ModelLaunchDenied {}

#[expect(
    clippy::multiple_inherent_impl,
    reason = "native workspace and feature-specific source admission methods are isolated in their own modules"
)]
impl SwarmHostIntake {
    /// There is no trusted account/credential enrollment issuer yet. The
    /// model startup API cannot obtain permission here or read credentials,
    /// even if a separate local workspace grant is present.
    pub fn model_launch_denial(&self) -> ModelLaunchDenied {
        ModelLaunchDenied {
            workspace_grant_present: self.pending.is_some() || self.project_owner.is_some(),
        }
    }

    /// Model-bound launch accepts a lazy request builder so the closed
    /// authorization boundary never reads settings, data or credentials.
    /// Local scratch admission remains an independent method.
    pub fn start_model<F: FnOnce() -> anyhow::Result<SwarmRequest>>(
        &self,
        _build_request: F,
    ) -> anyhow::Result<SwarmHandle> {
        Err(self.model_launch_denial().into())
    }

    pub fn require_approval(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.pending.is_some(),
            "/swarm requires an explicit host-approved private workspace; no workers started"
        );
        Ok(())
    }

    /// Ordinary session/model/provider/permission transitions do not inherit
    /// unconsumed approvals. A held run separately requires confirmed revoke.
    pub fn discard_pending(&mut self) {
        self.epoch = Arc::new(());
        self.pending = None;
        self.project_owner = None;
        self.london_worker = None;
        self.anthropic_worker = None;
    }

    /// Prepare metadata only: no SQLite connection, scope read, or worker.
    pub fn prepare_scratch(
        &mut self,
        conversation: &Conversation,
    ) -> anyhow::Result<PrivateScratchOffer> {
        self.discard_pending();
        anyhow::ensure!(
            !is_inside_swarm(),
            "recursive /swarm invocations are not permitted"
        );
        let binding = conversation.idle_scratch_binding().context(
            "private scratch consent requires an idle, confined workspace-write session",
        )?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("private scratch confirmations exhausted; reopen OMS")?;
        Ok(PrivateScratchOffer {
            epoch: Arc::clone(&self.epoch),
            binding,
            session_id: conversation.session_id().to_owned(),
            destination: rand::random(),
            // Never reuse the visible challenge within one host, including
            // when two randomly generated prefixes happen to match.
            code: format!("{code:06}{}", self.scratch_serial),
        })
    }

    /// At the trusted UI boundary only: consume the exact painted offer,
    /// recheck the current binding, then mint and spend one private grant.
    /// The task text is only a local report label; no user configuration,
    /// role, tool, credential, or model is resolved for this scratch route.
    pub fn confirm_scratch(
        &mut self,
        offer: PrivateScratchOffer,
        typed_code: &str,
        conversation: &Conversation,
        prompt: String,
        overrides: SwarmRunOverrides,
    ) -> anyhow::Result<SwarmHandle> {
        let (private, request, preset, limits) =
            self.admit_confirmed_scratch(offer, typed_code, conversation, prompt, overrides)?;
        Ok(Self::blocked_private(private, request, preset, limits))
    }

    // Shared admission for the release (which still returns Blocked) and the
    // test-only fixed native probe. The latter gets the exact privately
    // authorized run, not a second test approval or any workspace access.
    pub(super) fn admit_confirmed_scratch(
        &mut self,
        offer: PrivateScratchOffer,
        typed_code: &str,
        conversation: &Conversation,
        prompt: String,
        overrides: SwarmRunOverrides,
    ) -> anyhow::Result<(PrivateWorkspaceRun, SwarmRequest, SwarmPreset, PresetLimits)> {
        anyhow::ensure!(
            !is_inside_swarm()
                && Arc::ptr_eq(&offer.epoch, &self.epoch)
                && conversation.session_id() == offer.session_id
                && conversation
                    .idle_scratch_binding()
                    .is_some_and(|now| offer.binding.same_as(&now)),
            "private scratch selection no longer matches the current session"
        );
        anyhow::ensure!(
            offer.code == typed_code,
            "private scratch confirmation did not match"
        );
        // Other offers prepared in the same binding may not reuse this decision.
        self.discard_pending();
        let request = SwarmRequest {
            prompt,
            cwd: offer.binding.cwd.clone(),
            policy: offer.binding.policy.clone(),
            session_model: "not used (private scratch)".to_owned(),
            session_effort: None,
            web_search: false,
            user_config: SwarmUserConfig::default(),
            overrides,
            frontend_name: "oms-cli-swarm-scratch".to_owned(),
            frontend_version: String::new(),
        };
        let (preset, limits) = resolve_limits(&request.user_config, &request.overrides)?;
        let grant = PrivateWorkspaceGrant::for_confirmed_scratch(
            offer.destination,
            request.cwd.clone(),
            request.policy.clone(),
        )?;
        let private = grant.admit(&request)?;
        #[cfg(feature = "private-committed-source")]
        let private = {
            let mut private = private;
            private.bind_import_origin(Arc::clone(&self.instance), offer.binding);
            private
        };
        Ok((private, request, preset, limits))
    }

    /// Admit an inert private workspace only, never a model-bound run.
    /// A local grant is consumed once, including on a mismatched request.
    pub fn start<F: FnOnce() -> anyhow::Result<SwarmRequest>>(
        &mut self,
        build_request: F,
    ) -> anyhow::Result<SwarmHandle> {
        anyhow::ensure!(
            !is_inside_swarm(),
            "recursive /swarm invocations are not permitted"
        );
        self.require_approval()?;
        let grant = self
            .pending
            .take()
            .context("private workspace approval unavailable")?;
        let request = build_request()?;
        let (preset, limits) = resolve_limits(&request.user_config, &request.overrides)?;
        Self::admit(grant, request, preset, limits)
    }

    fn admit(
        grant: PrivateWorkspaceGrant,
        request: SwarmRequest,
        preset: SwarmPreset,
        limits: PresetLimits,
    ) -> anyhow::Result<SwarmHandle> {
        let private_run = grant.admit(&request)?;
        Ok(Self::blocked_private(private_run, request, preset, limits))
    }

    fn blocked_private(
        private_run: PrivateWorkspaceRun,
        request: SwarmRequest,
        preset: SwarmPreset,
        limits: PresetLimits,
    ) -> SwarmHandle {
        // This slice has no restricted role/verification executor. Reusing
        // AgentSwarmBackend would admit workspace tools outside this grant.
        // Return a truthful terminal status without running any worker.
        let reason =
            "private workspace admitted, but no restricted executor is installed; no files applied";
        spawn_terminal_handle(
            private_run.run_id(),
            request,
            preset,
            limits,
            None,
            SwarmOutcome::Blocked {
                reason: reason.to_owned(),
            },
            reason.to_owned(),
            Some(private_run),
        )
    }
}

/// Model-backed startup remains denied before provider/model resolution.
pub fn start_swarm(request: SwarmRequest) -> anyhow::Result<SwarmHandle> {
    SwarmHostIntake::default().start_model(|| Ok(request))
}

/// Start a swarm with a trusted caller-provided [`SwarmBackend`].
///
/// The host must authorize the working directory and policy: this path snapshots
/// workspace files and passes file context and diffs to the backend. It does
/// not sandbox the callback or authorize model requests. A verified outcome
/// reflects the backend's checks and review, not proof that a provider ran.
/// Usage is reported after steps; the budget is not a hard provider spending cap.
/// For the admitted native project route, use [`SwarmHostIntake::start_builtin_project`].
pub fn start_swarm_with_backend(
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    backend: Arc<dyn SwarmBackend>,
) -> anyhow::Result<SwarmHandle> {
    start_swarm_scoped(request, preset, limits, assignments, backend, None)
}

fn start_swarm_scoped(
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    backend: Arc<dyn SwarmBackend>,
    project_execution: Option<Arc<ProjectExecution>>,
) -> anyhow::Result<SwarmHandle> {
    anyhow::ensure!(
        !is_inside_swarm(),
        "recursive /swarm invocations are not permitted"
    );
    limits.validate()?;
    let run_id = project_execution.as_ref().map_or_else(
        || format!("swarm-{:08x}", rand::random::<u32>()),
        |project| project.project_run_id().to_owned(),
    );
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let board = MessageBoard::new();
    let snapshot = Arc::new(Mutex::new(SwarmSnapshot {
        run_id: run_id.clone(),
        prompt: request.prompt.clone(),
        active: true,
        preset,
        round: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: Some(assignments.clone()),
        ..SwarmSnapshot::default()
    }));

    let live_event_tx = Arc::new(Mutex::new(Some(event_tx.clone())));
    let ctx = RunnerContext {
        run_id: run_id.clone(),
        request,
        preset,
        limits,
        assignments,
        backend,
        project_scope: project_execution.as_ref().map(Arc::clone),
        board: board.clone(),
        cancel: cancel.clone(),
        event_tx,
        live_event_tx: Arc::clone(&live_event_tx),
        snapshot: Arc::clone(&snapshot),
    };

    let close_events = CloseLiveEvents(Arc::clone(&live_event_tx));
    let join = tokio::spawn(IN_SWARM.scope(true, async move {
        let _close_events = close_events;
        ctx.run().await;
    }));

    Ok(SwarmHandle {
        run_id,
        events: event_rx,
        cancel: cancel.clone(),
        board,
        snapshot,
        live_event_tx,
        task: Some(OwnedRun {
            join,
            cancel_on_drop: cancel.drop_guard(),
        }),
        reap_failed: false,
        private_run: None,
        project_tree: None,
        project_execution,
    })
}

/// Run a swarm to completion and return its final [`SwarmReport`] plus all
/// emitted [`SwarmEvent`]s.
pub async fn run_swarm_to_completion(
    mut handle: SwarmHandle,
) -> anyhow::Result<(SwarmReport, Vec<SwarmEvent>)> {
    let mut events = Vec::new();
    let mut report = None;
    while let Some(event) = handle.events.recv().await {
        let finished = matches!(event, SwarmEvent::Finished { .. });
        if let SwarmEvent::Finished { report: ref done } = event {
            report = Some((**done).clone());
        }
        events.push(event);
        if finished {
            break;
        }
    }
    handle.reap().await?;
    let report = report.context("swarm ended without a final report")?;
    Ok((report, events))
}

#[cfg(test)]
fn spawn_paused_handle(
    run_id: String,
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: Option<ResolvedAssignments>,
    reason: PauseReason,
) -> SwarmHandle {
    let summary = reason.to_string();
    spawn_terminal_handle(
        run_id,
        request,
        preset,
        limits,
        assignments,
        SwarmOutcome::Paused { reason },
        summary,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_terminal_handle(
    run_id: String,
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: Option<ResolvedAssignments>,
    outcome: SwarmOutcome,
    summary: String,
    private_run: Option<PrivateWorkspaceRun>,
) -> SwarmHandle {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let board = MessageBoard::new();
    let resolved = assignments.unwrap_or_else(|| fallback_placeholder_assignments(&request));
    let paused = if let SwarmOutcome::Paused { reason } = &outcome {
        Some(reason.clone())
    } else {
        None
    };
    let report = SwarmReport {
        run_id: run_id.clone(),
        prompt: request.prompt.clone(),
        outcome: outcome.clone(),
        preset,
        rounds_completed: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: resolved.clone(),
        tasks: Vec::new(),
        last_reviewed_round: None,
        unresolved_findings: Vec::new(),
        checks: Vec::new(),
        usage: UsageSummary::default(),
        board_entries: Vec::new(),
        summary,
        elapsed_ms: 0,
    };
    let snapshot = Arc::new(Mutex::new(SwarmSnapshot {
        run_id: run_id.clone(),
        prompt: request.prompt,
        active: false,
        preset,
        round: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: Some(resolved.clone()),
        outcome: Some(outcome),
        report: Some(report.clone()),
        ..SwarmSnapshot::default()
    }));
    if let Some(reason) = paused {
        let _ = event_tx.send(SwarmEvent::Started {
            run_id: run_id.clone(),
            prompt: report.prompt.clone(),
            preset,
            max_agents: limits.max_agents,
            max_rounds: limits.max_rounds,
            token_budget: limits.token_budget,
            assignments: resolved,
        });
        let _ = event_tx.send(SwarmEvent::Paused { reason });
    }
    let _ = event_tx.send(SwarmEvent::Finished {
        report: Box::new(report),
    });
    SwarmHandle {
        run_id,
        events: event_rx,
        cancel,
        board,
        snapshot,
        live_event_tx: Arc::new(Mutex::new(None)),
        task: None,
        reap_failed: false,
        private_run,
        project_tree: None,
        project_execution: None,
    }
}

fn fallback_placeholder_assignments(request: &SwarmRequest) -> ResolvedAssignments {
    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        roles.insert(
            role,
            if role == SwarmRole::Verifier {
                RoleAssignment::local_checks()
            } else {
                RoleAssignment::unresolved(role)
            },
        );
    }
    ResolvedAssignments {
        session_provider_id: "unconfigured".to_owned(),
        session_model: request.session_model.clone(),
        roles,
    }
}

struct RunnerContext {
    run_id: String,
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    backend: Arc<dyn SwarmBackend>,
    project_scope: Option<Arc<ProjectExecution>>,
    board: MessageBoard,
    cancel: CancellationToken,
    event_tx: mpsc::UnboundedSender<SwarmEvent>,
    live_event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>>,
    snapshot: Arc<Mutex<SwarmSnapshot>>,
}

struct RunState {
    started_at: Instant,
    roster: BTreeMap<String, RosterEntry>,
    tasks: Vec<TaskRecord>,
    planned_tasks: Vec<PlannedTask>,
    planned_checks: Vec<PlannedCheck>,
    foreign_repair_tasks: Option<HashSet<String>>,
    latest_checks: Vec<CheckRecord>,
    last_reviewed_round: Option<u32>,
    latest_findings: Vec<ReviewFinding>,
    usage: UsageSummary,
    rounds_completed: u32,
    last_failure_sig: Option<String>,
    consecutive_same_failures: u32,
}

impl RunnerContext {
    async fn run(self) {
        let mut state = RunState {
            started_at: Instant::now(),
            roster: BTreeMap::new(),
            tasks: Vec::new(),
            planned_tasks: Vec::new(),
            planned_checks: self
                .project_scope
                .as_ref()
                .map_or_else(Vec::new, |project| project.required_checks().to_vec()),
            foreign_repair_tasks: None,
            latest_checks: Vec::new(),
            last_reviewed_round: None,
            latest_findings: Vec::new(),
            usage: UsageSummary::default(),
            rounds_completed: 0,
            last_failure_sig: None,
            consecutive_same_failures: 0,
        };

        self.emit(SwarmEvent::Started {
            run_id: self.run_id.clone(),
            prompt: self.request.prompt.clone(),
            preset: self.preset,
            max_agents: self.limits.max_agents,
            max_rounds: self.limits.max_rounds,
            token_budget: self.limits.token_budget,
            assignments: self.assignments.clone(),
        });
        self.register_role_roster(&mut state, "coordinator", SwarmRole::Coordinator);
        self.register_role_roster(&mut state, "reviewer", SwarmRole::Reviewer);
        self.register_role_roster(&mut state, "verifier", SwarmRole::Verifier);

        if self.cancel.is_cancelled() {
            self.finish(state, SwarmOutcome::Cancelled);
            return;
        }
        // An admitted private worktree never discovers or reads ambient
        // project paths. Only its typed host observations are available.
        let baseline = if self.project_scope.is_some() {
            WorkspaceSnapshot::default()
        } else {
            let cwd = self.request.cwd.clone();
            let policy = self.request.policy.clone();
            let cancel = self.cancel.clone();
            match tokio::task::spawn_blocking(move || {
                WorkspaceSnapshot::capture_while(&cwd, &policy, || !cancel.is_cancelled())
            })
            .await
            {
                Ok(Some(snapshot)) => {
                    if let Err(limit) = snapshot.check_baseline_file_limit() {
                        self.finish(
                            state,
                            SwarmOutcome::Blocked {
                                reason: limit.to_string(),
                            },
                        );
                        return;
                    }
                    snapshot
                }
                Ok(None) => {
                    self.finish(state, SwarmOutcome::Cancelled);
                    return;
                }
                Err(_) => {
                    self.finish(
                        state,
                        SwarmOutcome::Blocked {
                            reason: "workspace snapshot did not complete".into(),
                        },
                    );
                    return;
                }
            }
        };
        let baseline = Arc::new(baseline);
        let write_coord = WriteCoordinator::new(self.request.cwd.clone());

        if let Some(outcome) = self.run_planning_phase(&mut state).await {
            self.finish(state, outcome);
            return;
        }

        let outcome = self
            .run_repair_loop(&mut state, &baseline, &write_coord)
            .await;
        self.finish(state, outcome);
    }

    async fn run_planning_phase(&self, state: &mut RunState) -> Option<SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Some(SwarmOutcome::Cancelled);
        }
        self.begin_coordination_phase(state, "coordinator", "planning");
        let plan_res = self
            .backend
            .plan(&self.request.prompt, &self.request.cwd, &self.cancel)
            .await;
        let plan_out = match self.accept_coordination_result(
            state,
            "coordinator",
            SwarmRole::Coordinator,
            plan_res,
            |out| out.usage,
        ) {
            Ok(out) => out,
            Err(outcome) => return Some(outcome),
        };
        self.set_worker_state(state, "coordinator", WorkerState::Done, None);

        if let Some(exhausted) = self.check_budget(state) {
            return Some(exhausted);
        }

        let plan = normalize_plan(plan_out.plan, &self.request.prompt);
        for task in &plan.tasks {
            self.register_role_roster(state, &task.worker_name, SwarmRole::Worker);
            let record = TaskRecord {
                id: task.id.clone(),
                title: task.title.clone(),
                assigned_to: task.worker_name.clone(),
                status: TaskStatus::Pending,
                owned_files: task.owned_files.clone(),
                reason: None,
            };
            state.tasks.push(record.clone());
            self.emit(SwarmEvent::TaskUpdated { task: record });
        }
        state.planned_tasks = plan.tasks.clone();
        state.planned_checks = plan.checks.clone();

        self.post_board(NewBoardEntry {
            round: 0,
            author: "coordinator".to_owned(),
            role: SwarmRole::Coordinator,
            target: None,
            task_id: None,
            kind: BoardEntryKind::Plan,
            summary: format!(
                "Planned {} task(s) and {} check(s): {}",
                plan.tasks.len(),
                plan.checks.len(),
                plan.summary
            ),
            detail: Some(plan.summary.clone()),
        });
        self.emit(SwarmEvent::Planned {
            summary: plan.summary,
            tasks: plan.tasks,
            checks: plan.checks,
        });
        self.sync_snapshot(state);

        // Fail fast before mutating disk or burning worker tokens if no concrete
        // verification checks were defined (an agent vote alone cannot verify).
        if state.planned_checks.is_empty() {
            return Some(SwarmOutcome::Blocked {
                reason: "verification blocked: coordinator defined no concrete checks".to_owned(),
            });
        }
        None
    }

    async fn run_repair_loop(
        &self,
        state: &mut RunState,
        baseline: &Arc<WorkspaceSnapshot>,
        write_coord: &WriteCoordinator,
    ) -> SwarmOutcome {
        let mut repair_feedback: Option<String> = None;

        for round in 1..=self.limits.max_rounds {
            if self.cancel.is_cancelled() {
                return SwarmOutcome::Cancelled;
            }
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            if let Some(project) = &self.project_scope {
                if let Err(error) = project.begin_round() {
                    return SwarmOutcome::Blocked {
                        reason: error.to_string(),
                    };
                }
            }
            // Neither an ordinary backend nor a private project may reuse
            // a previous round's evidence if this repair aborts before checks.
            // Preserve the prior findings as unresolved, with their original review round.
            state.latest_checks.clear();
            state.rounds_completed = round;
            let reason = if round == 1 {
                "initial implementation".to_owned()
            } else {
                "repair round after review/verification feedback".to_owned()
            };
            self.sync_snapshot(state);
            self.emit(SwarmEvent::RoundStarted {
                round,
                max_rounds: self.limits.max_rounds,
                reason,
            });
            if let Some(early) = self
                .execute_workers_round(
                    state,
                    round,
                    baseline,
                    write_coord,
                    repair_feedback.as_deref(),
                )
                .await
            {
                return early;
            }
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            // Run concrete verification checks BEFORE capturing the review diff
            // and invoking the fresh independent reviewer so the reviewer sees
            // both current-round check evidence and any files mutated by checks.
            let checks = match self.execute_verification_checks(state, round).await {
                Ok(c) => c,
                Err(early) => return early,
            };
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            if self.cancel.is_cancelled() {
                return SwarmOutcome::Cancelled;
            }
            // Compute current diff off the async executor thread after checks.
            let diff = match self.review_round_diff(baseline).await {
                Ok(diff) => diff,
                Err(outcome) => return outcome,
            };

            let verdict = match self
                .execute_fresh_review(state, round, &diff, &checks)
                .await
            {
                Ok(v) => v,
                Err(early) => return early,
            };
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            match self.evaluate_round_gate(state, round, &diff, &verdict, &checks) {
                GateDecision::Terminate(outcome) => return outcome,
                GateDecision::ContinueRepair(feedback) => {
                    repair_feedback = (!feedback.is_empty()).then_some(feedback);
                }
            }
        }

        SwarmOutcome::MaxRoundsReached {
            rounds: self.limits.max_rounds,
        }
    }

    async fn review_round_diff(
        &self,
        baseline: &Arc<WorkspaceSnapshot>,
    ) -> Result<WorkspaceDiff, SwarmOutcome> {
        if let Some(project) = &self.project_scope {
            return project
                .current_diff()
                .map_err(|error| SwarmOutcome::Blocked {
                    reason: error.to_string(),
                });
        }
        let snap = Arc::clone(baseline);
        let policy = self.request.policy.clone();
        let cancel = self.cancel.clone();
        match tokio::task::spawn_blocking(move || {
            snap.checked_diff_while(&policy, || !cancel.is_cancelled())
        })
        .await
        {
            Ok(Ok(Some(diff))) => Ok(diff),
            Ok(Ok(None)) => Err(SwarmOutcome::Cancelled),
            Ok(Err(limit)) => Err(SwarmOutcome::Blocked {
                reason: limit.to_string(),
            }),
            Err(_) => Err(SwarmOutcome::Blocked {
                reason: "review diff did not complete".into(),
            }),
        }
    }

    async fn execute_workers_round(
        &self,
        state: &mut RunState,
        round: u32,
        baseline: &Arc<WorkspaceSnapshot>,
        write_coord: &WriteCoordinator,
        repair_feedback: Option<&str>,
    ) -> Option<SwarmOutcome> {
        let active_indices: Vec<usize> = state
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                round == 1
                    || matches!(
                        t.status,
                        TaskStatus::Pending | TaskStatus::Reopened | TaskStatus::Failed
                    )
            })
            .map(|(idx, _)| idx)
            .collect();

        if active_indices.is_empty() {
            return None;
        }

        let round_cancel = self.cancel.child_token();
        let mut join_set = tokio::task::JoinSet::new();
        // An unwinding worker cannot return its task index. Keep the host-issued
        // Tokio id beside the coordinator's planned index until this exact join.
        let mut owners = HashMap::with_capacity(active_indices.len());
        let (starts, mut start_rx) = mpsc::unbounded_channel();
        let workers = Arc::new(WorkerRound {
            semaphore: Arc::new(Semaphore::new(self.limits.max_agents)),
            writes: write_coord.clone(),
            cancel: round_cancel.clone(),
            backend: Arc::clone(&self.backend),
            cwd: self.request.cwd.clone(),
            policy: self.request.policy.clone(),
            baseline: self.project_scope.is_none().then(|| Arc::clone(baseline)),
            board: self.board.clone(),
            request: self.request.prompt.clone(),
            feedback: repair_feedback.map(str::to_owned),
            repair_recipients: state.foreign_repair_tasks.clone(),
            round,
            events: self.event_tx.clone(),
            starts,
        });
        for idx in active_indices {
            let planned = state.planned_tasks[idx].clone();
            self.set_worker_state(
                state,
                &planned.worker_name,
                WorkerState::Waiting,
                Some(&planned.title),
            );
            let workers = Arc::clone(&workers);
            let worker = join_set
                .spawn(IN_SWARM.scope(true, async move { workers.execute(idx, planned).await }));
            owners.insert(worker.id(), idx);
        }
        drop(workers);
        self.sync_snapshot(state);
        let mut first_terminal: Option<SwarmOutcome> = None;
        while !join_set.is_empty() {
            tokio::select! {
                // Settle a ready completion before permitting another start.
                biased;
                Some(joined) = join_set.join_next_with_id() => {
                    let (completion, _held_admission) = match joined {
                        Ok((id, (result, held))) => {
                            let owner = owners.remove(&id);
                            debug_assert_eq!(owner, Some(result.0));
                            (result, held)
                        }
                        Err(err) => {
                            let idx = owners.remove(&err.id()).expect("owned join id belongs to this fixed round");
                            let kind = if err.is_cancelled() && round_cancel.is_cancelled() {
                                BackendError::Cancelled
                            } else if err.is_panic() {
                                BackendError::Blocked("worker task panicked".into())
                            } else {
                                BackendError::Blocked("worker task ended before returning an outcome".into())
                            };
                            ((idx, state.planned_tasks[idx].clone(), Err(kind.into())), None)
                        }
                    };
                    if let Some(outcome) = self.fold_worker_result(state, round, completion, &round_cancel) {
                        first_terminal.get_or_insert_with(|| self.provider_freeze_outcome(outcome));
                    }
                    self.sync_snapshot(state);
                }
                Some((idx, ack)) = start_rx.recv() => {
                    if !round_cancel.is_cancelled() {
                        let task = state.planned_tasks[idx].clone();
                        self.update_task(state, idx, TaskStatus::Running, Some(format!("round {round}")));
                        self.set_worker_state(state, &task.worker_name, WorkerState::Working, Some(&task.title));
                        self.sync_snapshot(state);
                        let _ = ack.send(());
                    }
                }
            }
        }
        self.sync_snapshot(state);
        first_terminal
    }

    fn provider_freeze_outcome(&self, outcome: SwarmOutcome) -> SwarmOutcome {
        // The native ledger is shared across typed decisions and Workers.
        // Preserve its first actual closure independently of scheduler join
        // order, never by relabelling an individual attempt's HTTP status.
        if self.cancel.is_cancelled() {
            return SwarmOutcome::Cancelled;
        }
        match self
            .project_scope
            .as_ref()
            .and_then(|project| project.first_provider_freeze())
        {
            Some(freeze) => freeze.terminal_outcome(outcome),
            None => outcome,
        }
    }

    fn record_worker_completion_usage(
        &self,
        state: &mut RunState,
        round: u32,
        planned: &PlannedTask,
        result: &Result<WorkerOutput, StepError>,
    ) {
        let reported = result
            .as_ref()
            .map_or_else(|err| err.usage, |out| out.usage);
        let reported_unknown = result
            .as_ref()
            .err()
            .and_then(StepError::unconfirmed_charge);
        if let Some(settled) = self
            .project_scope
            .as_ref()
            .and_then(|project| project.reconcile_worker_usage(round, planned))
        {
            // Native broker retains the actual settled receipt until fold.
            // It is authoritative for that one invocation, not additional
            // to the same usage already returned by the role.
            self.record_usage(
                state,
                &settled.worker_name,
                SwarmRole::Worker,
                settled.usage,
            );
            self.record_unconfirmed_usage(
                state,
                &settled.worker_name,
                SwarmRole::Worker,
                settled.unconfirmed_charge,
            );
        } else {
            self.record_usage(state, &planned.worker_name, SwarmRole::Worker, reported);
            self.record_unconfirmed_usage(
                state,
                &planned.worker_name,
                SwarmRole::Worker,
                reported_unknown,
            );
        }
    }

    fn fold_worker_result(
        &self,
        state: &mut RunState,
        round: u32,
        completed: WorkerCompletion,
        round_cancel: &CancellationToken,
    ) -> Option<SwarmOutcome> {
        let (idx, planned, result) = completed;
        self.record_worker_completion_usage(state, round, &planned, &result);
        // A private edit receipt is already linearized by the host owner
        // at commit (even if a stop arrived before the scheduler folded it).
        // Preserve only that actually accepted evidence; a generic backend's
        // late result still cannot turn into a completion.
        let project_receipt = if let (Some(project), Ok(_)) = (&self.project_scope, &result) {
            match project.take_receipt(round, &planned.id) {
                Ok(receipt) => Some(receipt),
                Err(error) => {
                    self.set_worker_state(state, &planned.worker_name, WorkerState::Blocked, None);
                    self.update_task(state, idx, TaskStatus::Blocked, Some(error.to_string()));
                    round_cancel.cancel();
                    return Some(SwarmOutcome::Blocked {
                        reason: error.to_string(),
                    });
                }
            }
        } else {
            None
        };
        // Own actual wire/receipt evidence survives sibling round stop.
        // Neither a cancelled/gate-closed invocation nor a true user stop
        // is reclassified as an observed provider failure.
        let own_provider_failure = self.project_scope.is_some()
            && !self.cancel.is_cancelled()
            && matches!(
                &result, Err(error) if error.observed_provider_failure()
                    || matches!(error.kind, BackendError::Paused(PauseReason::ProviderRefused { .. }))
            );
        if round_cancel.is_cancelled() && project_receipt.is_none() && !own_provider_failure {
            self.set_worker_state(state, &planned.worker_name, WorkerState::Cancelled, None);
            self.update_task(state, idx, TaskStatus::Cancelled, None);
            return Some(SwarmOutcome::Cancelled);
        }
        match result {
            Ok(output) => {
                if let Some(receipt) = project_receipt {
                    if !receipt.changed_files.is_empty() {
                        self.post_board(NewBoardEntry {
                            round, author: planned.worker_name.clone(), role: SwarmRole::Worker,
                            target: None, task_id: Some(planned.id.clone()), kind: BoardEntryKind::PatchApplied,
                            summary: format!("Accepted into private revision {} ({} file(s)); original untouched",receipt.revision,receipt.changed_files.len()),
                            detail: Some(format!("{}; tree {}",receipt.changed_files.join(", "),receipt.tree_sha256)),
                        });
                    }
                }
                self.set_worker_state(state, &planned.worker_name, WorkerState::Done, None);
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Completed,
                    Some(output.summary.clone()),
                );
                self.post_board(NewBoardEntry {
                    round,
                    author: planned.worker_name.clone(),
                    role: SwarmRole::Worker,
                    target: None,
                    task_id: Some(planned.id.clone()),
                    // Worker success is not evidence a host accepted a write.
                    kind: BoardEntryKind::TaskCompleted,
                    summary: output.summary,
                    detail: output.handoff_note.clone(),
                });
                if let Some(handoff) = output.handoff_note {
                    let entry = self.board.post_worker_handoff(
                        NewBoardEntry {
                            round,
                            author: planned.worker_name,
                            role: SwarmRole::Worker,
                            target: None,
                            task_id: Some(planned.id),
                            kind: BoardEntryKind::Handoff,
                            summary: handoff,
                            detail: None,
                        },
                        &planned.owned_files,
                    );
                    self.emit(SwarmEvent::BoardPosted { entry });
                }
                if let Some(exhausted) = self.check_budget(state) {
                    round_cancel.cancel();
                    return Some(exhausted);
                }
                None
            }
            Err(err) => {
                let worker_state = state_for_error(&err.kind);
                let task_status = match &err.kind {
                    BackendError::Cancelled => TaskStatus::Cancelled,
                    BackendError::Blocked(_) | BackendError::Paused(_) => TaskStatus::Blocked,
                    BackendError::Failed(_) => TaskStatus::Failed,
                };
                self.set_worker_state(state, &planned.worker_name, worker_state, None);
                self.update_task(state, idx, task_status, Some(err.kind.to_string()));
                // Stop sibling workers immediately on any terminal round error.
                round_cancel.cancel();
                Some(self.outcome_from_backend_error(err.kind))
            }
        }
    }

    async fn execute_fresh_review(
        &self,
        state: &mut RunState,
        round: u32,
        diff: &WorkspaceDiff,
        checks: &[CheckRecord],
    ) -> Result<ReviewVerdict, SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Err(SwarmOutcome::Cancelled);
        }
        self.begin_coordination_phase(state, "reviewer", &format!("fresh review round {round}"));
        let user_corrections: Vec<BoardEntry> = self
            .board
            .snapshot()
            .into_iter()
            .filter(|e| e.kind == BoardEntryKind::UserCorrection)
            .collect();
        let review_input = ReviewInput {
            round,
            request: self.request.prompt.clone(),
            diff: diff.clone(),
            checks: checks.to_vec(),
            user_corrections,
        };
        let result = self
            .backend
            .review(review_input, &self.request.cwd, &self.cancel)
            .await;
        let review_out = self.accept_coordination_result(
            state,
            "reviewer",
            SwarmRole::Reviewer,
            result,
            |out| out.usage,
        )?;
        self.set_worker_state(state, "reviewer", WorkerState::Done, None);

        state.last_reviewed_round = Some(round);
        state.latest_findings = review_out.verdict.findings.clone();
        if review_out.verdict.has_blocking_findings() {
            for finding in &review_out.verdict.findings {
                self.post_board(NewBoardEntry {
                    round,
                    author: "reviewer".to_owned(),
                    role: SwarmRole::Reviewer,
                    target: None,
                    task_id: None,
                    kind: BoardEntryKind::ReviewFinding,
                    summary: finding.summary.clone(),
                    detail: finding.suggestion.clone(),
                });
            }
            if review_out.verdict.findings.is_empty() {
                self.post_board(NewBoardEntry {
                    round,
                    author: "reviewer".to_owned(),
                    role: SwarmRole::Reviewer,
                    target: None,
                    task_id: None,
                    kind: BoardEntryKind::ReviewFinding,
                    summary: review_out.verdict.summary.clone(),
                    detail: None,
                });
            }
        } else {
            self.post_board(NewBoardEntry {
                round,
                author: "reviewer".to_owned(),
                role: SwarmRole::Reviewer,
                target: None,
                task_id: None,
                kind: BoardEntryKind::ReviewApproved,
                summary: review_out.verdict.summary.clone(),
                detail: None,
            });
        }
        self.sync_snapshot(state);
        self.emit(SwarmEvent::ReviewCompleted {
            round,
            verdict: review_out.verdict.clone(),
        });
        Ok(review_out.verdict)
    }

    async fn execute_verification_checks(
        &self,
        state: &mut RunState,
        round: u32,
    ) -> Result<Vec<CheckRecord>, SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Err(SwarmOutcome::Cancelled);
        }
        self.begin_coordination_phase(state, "verifier", &format!("verifying round {round}"));
        let planned = state.planned_checks.clone();
        let mut records = Vec::with_capacity(planned.len());
        let mut abort_outcome: Option<SwarmOutcome> = None;

        for (idx, check) in planned.iter().enumerate() {
            if self.cancel.is_cancelled() {
                abort_outcome = Some(SwarmOutcome::Cancelled);
                self.record_skipped_checks(
                    round,
                    &planned[idx..],
                    "cancelled before execution",
                    &mut records,
                );
                break;
            }
            let result = self
                .backend
                .verify_check(check, &self.request.cwd, &self.cancel)
                .await;
            if self.cancel.is_cancelled() {
                let usage = match &result {
                    Ok(out) => out.usage,
                    Err(err) => err.usage,
                };
                self.record_usage(state, "verifier", SwarmRole::Verifier, usage);
                abort_outcome = Some(SwarmOutcome::Cancelled);
                self.record_skipped_checks(
                    round,
                    &planned[idx..],
                    "cancelled before the result was accepted",
                    &mut records,
                );
                break;
            }
            match result {
                Ok(out) => {
                    self.record_usage(state, "verifier", SwarmRole::Verifier, out.usage);
                    self.publish_check(round, &out.check);
                    records.push(out.check);
                    if let Some(exhausted) = self.check_budget(state) {
                        abort_outcome = Some(exhausted);
                        self.record_skipped_checks(
                            round,
                            &planned[idx + 1..],
                            "skipped after token budget exhaustion",
                            &mut records,
                        );
                        break;
                    }
                }
                Err(err) => {
                    self.record_usage(state, "verifier", SwarmRole::Verifier, err.usage);
                    self.set_worker_state(state, "verifier", state_for_error(&err.kind), None);
                    abort_outcome = Some(self.outcome_from_backend_error(err.kind));
                    self.record_skipped_checks(
                        round,
                        &planned[idx..],
                        "skipped after verifier abort",
                        &mut records,
                    );
                    break;
                }
            }
        }

        state.latest_checks = records.clone();
        self.sync_snapshot(state);
        // A reviewer cannot establish a missing required check. Keep the
        // actual blocker visible both in the outcome and in the final roster.
        let outcome = abort_outcome.or_else(|| missing_required_check(&records));
        if let Some(outcome) = outcome {
            self.set_worker_state(state, "verifier", worker_state_for_outcome(&outcome), None);
            self.sync_snapshot(state);
            return Err(outcome);
        }
        self.set_worker_state(state, "verifier", WorkerState::Done, None);
        Ok(records)
    }

    fn publish_check(&self, round: u32, check: &CheckRecord) {
        let kind = match check.status {
            CheckStatus::Passed => BoardEntryKind::VerificationPassed,
            CheckStatus::Failed => BoardEntryKind::VerificationFailed,
            CheckStatus::Skipped | CheckStatus::Blocked => BoardEntryKind::VerificationBlocked,
        };
        self.post_board(NewBoardEntry {
            round,
            author: "verifier".to_owned(),
            role: SwarmRole::Verifier,
            target: None,
            task_id: None,
            kind,
            summary: format!(
                "{} ({}): {}",
                check.name,
                check.status.as_str(),
                check.command
            ),
            detail: (!check.output.is_empty()).then(|| check.output.clone()),
        });
        self.emit(SwarmEvent::CheckCompleted {
            round,
            check: check.clone(),
        });
    }

    fn record_skipped_checks(
        &self,
        round: u32,
        remaining: &[PlannedCheck],
        reason: &str,
        records: &mut Vec<CheckRecord>,
    ) {
        for check in remaining {
            let skipped = CheckRecord {
                name: check.name.clone(),
                command: check.command.clone(),
                status: CheckStatus::Skipped,
                exit_code: None,
                output: reason.to_owned(),
                duration_ms: 0,
            };
            self.emit(SwarmEvent::CheckCompleted {
                round,
                check: skipped.clone(),
            });
            records.push(skipped);
        }
    }

    fn evaluate_round_gate(
        &self,
        state: &mut RunState,
        round: u32,
        diff: &WorkspaceDiff,
        verdict: &ReviewVerdict,
        checks: &[CheckRecord],
    ) -> GateDecision {
        let any_passed = checks.iter().any(|c| c.status == CheckStatus::Passed);
        let failed_checks: Vec<&CheckRecord> = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Failed)
            .collect();
        let skipped_checks: Vec<&CheckRecord> = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Skipped)
            .collect();

        let independent_failure = !failed_checks.is_empty() || verdict.has_blocking_findings();
        let correction_gate = || {
            self.board
                .correction_gate(state.tasks.iter().map(|task| task.assigned_to.as_str()))
        };
        let mut corrections = correction_gate();

        if !independent_failure && corrections.workers.is_empty() {
            if !any_passed || !skipped_checks.is_empty() {
                let names: Vec<&str> = skipped_checks.iter().map(|c| c.name.as_str()).collect();
                return GateDecision::Terminate(SwarmOutcome::Blocked {
                    reason: format!(
                        "verification incomplete: skipped check(s) [{}]",
                        names.join(", ")
                    ),
                });
            }
            if let Some(project) = &self.project_scope {
                if let Err(error) = project.ready() {
                    return GateDecision::Terminate(SwarmOutcome::Blocked {
                        reason: error.to_string(),
                    });
                }
            }
            if seal_correction_intake_if_caught_up(
                &self.live_event_tx,
                &self.board,
                corrections.through,
            ) {
                for idx in 0..state.tasks.len() {
                    self.update_task(
                        state,
                        idx,
                        TaskStatus::Verified,
                        Some(format!("verified in round {round}")),
                    );
                }
                return GateDecision::Terminate(SwarmOutcome::Verified);
            }
            // Correction intake advanced between sampling the recipients and
            // sealing. Re-read *who* is outstanding too, not just the sequence.
            corrections = correction_gate();
        }

        let has_unaddressed_correction = !corrections.workers.is_empty();
        // Only independent check/review failures are shared repair feedback.
        // An addressed instruction is already in that worker's board input.
        self.board
            .record_round_scope(round, verdict, &failed_checks);
        state.foreign_repair_tasks = match self
            .project_scope
            .as_ref()
            .map(|project| {
                project.foreign_repair_tasks(&state.planned_tasks, verdict, &failed_checks)
            })
            .transpose()
        {
            Ok(recipients) => recipients.flatten(),
            Err(error) => {
                return GateDecision::Terminate(SwarmOutcome::Blocked {
                    reason: error.to_string(),
                })
            }
        };
        let failure_reason = build_repair_feedback(verdict, &failed_checks);
        self.reopen_completed_tasks(
            state,
            round,
            independent_failure,
            &corrections.workers,
            &failure_reason,
        );

        // Stop early on repeated identical failures without progress (unless a
        // fresh user correction just arrived).
        if !has_unaddressed_correction {
            let sig = failure_signature(diff, verdict, &failed_checks);
            if state.last_failure_sig.as_deref() == Some(sig.as_str()) {
                state.consecutive_same_failures = state.consecutive_same_failures.saturating_add(1);
            } else {
                state.last_failure_sig = Some(sig.clone());
                state.consecutive_same_failures = 1;
            }
            if state.consecutive_same_failures >= 2 {
                return GateDecision::Terminate(SwarmOutcome::NoProgress {
                    consecutive_failures: state.consecutive_same_failures,
                    signature: sig,
                });
            }
        } else {
            state.consecutive_same_failures = 0;
        }

        if round >= self.limits.max_rounds {
            return GateDecision::Terminate(SwarmOutcome::MaxRoundsReached {
                rounds: self.limits.max_rounds,
            });
        }

        GateDecision::ContinueRepair(failure_reason)
    }

    fn reopen_completed_tasks(
        &self,
        state: &mut RunState,
        round: u32,
        independent_failure: bool,
        outstanding: &HashSet<String>,
        failure_reason: &str,
    ) {
        for idx in 0..state.tasks.len() {
            let task = &state.tasks[idx];
            let addressed = outstanding.contains(&task.assigned_to);
            let relevant_failure = independent_failure
                && state
                    .foreign_repair_tasks
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&task.id));
            if task.status == TaskStatus::Completed && (addressed || relevant_failure) {
                let reason_label = match (addressed, relevant_failure) {
                    (true, true) => "user correction posted and verification or review failed",
                    (true, false) => "user correction posted",
                    _ => "verification or review failed",
                };
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Reopened,
                    Some(reason_label.to_owned()),
                );
                let task = state.tasks[idx].clone();
                self.post_board(NewBoardEntry {
                    round,
                    author: "coordinator".to_owned(),
                    role: SwarmRole::Coordinator,
                    target: Some(task.assigned_to),
                    task_id: Some(task.id),
                    kind: BoardEntryKind::TaskReopened,
                    summary: format!("Reopened '{}' for repair", task.title),
                    detail: (!failure_reason.is_empty()).then(|| failure_reason.to_owned()),
                });
            }
        }
    }

    fn begin_coordination_phase(&self, state: &mut RunState, name: &str, activity: &str) {
        self.set_worker_state(state, name, WorkerState::Working, Some(activity));
        self.sync_snapshot(state);
    }

    /// Returned usage still counts, but neither a success nor a failure from a
    /// revoked call is evidence the coordinator may use to advance the run.
    fn accept_coordination_result<T>(
        &self,
        state: &mut RunState,
        name: &str,
        role: SwarmRole,
        result: Result<T, StepError>,
        usage_of: impl FnOnce(&T) -> CallUsage,
    ) -> Result<T, SwarmOutcome> {
        let usage = result.as_ref().map_or_else(|err| err.usage, usage_of);
        self.record_usage(state, name, role, usage);
        self.record_unconfirmed_usage(
            state,
            name,
            role,
            result
                .as_ref()
                .err()
                .and_then(StepError::unconfirmed_charge),
        );
        if self.cancel.is_cancelled() {
            return Err(SwarmOutcome::Cancelled);
        }
        result.map_err(|err| {
            self.set_worker_state(state, name, state_for_error(&err.kind), None);
            self.provider_freeze_outcome(self.outcome_from_backend_error(err.kind))
        })
    }

    /// Settle only in-flight or queued work; a run cancellation cannot undo an
    /// already accepted task result, check, or failure and its recorded reason.
    fn settle_cancelled_run(&self, state: &mut RunState) {
        for entry in state.roster.values_mut() {
            if matches!(entry.state, WorkerState::Working | WorkerState::Waiting) {
                entry.state = WorkerState::Cancelled;
                entry.current_task = None;
                self.emit(SwarmEvent::WorkerUpdated {
                    worker: entry.clone(),
                });
            }
        }
        for idx in 0..state.tasks.len() {
            if matches!(
                state.tasks[idx].status,
                TaskStatus::Pending | TaskStatus::Running | TaskStatus::Reopened
            ) {
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Cancelled,
                    Some("run cancelled".into()),
                );
            }
        }
    }

    fn finish(self, mut state: RunState, mut outcome: SwarmOutcome) {
        // Freeze intake before taking a report snapshot on every terminal
        // path. The Verified path already closed it with its final check.
        self.live_event_tx.lock().unwrap().take();
        if self.cancel.is_cancelled() {
            outcome = SwarmOutcome::Cancelled;
        }
        if let SwarmOutcome::BudgetExhausted {
            ref mut used_tokens,
            ..
        } = outcome
        {
            // Keep BudgetExhausted.used_tokens consistent with final total_tokens.
            *used_tokens = state.usage.total_tokens;
        }
        if let SwarmOutcome::Paused { ref reason } = outcome {
            self.emit(SwarmEvent::Paused {
                reason: reason.clone(),
            });
        }
        if matches!(outcome, SwarmOutcome::Cancelled) {
            self.settle_cancelled_run(&mut state);
        }
        if let Some(project) = &self.project_scope {
            if !outcome.is_verified() {
                for required in project.required_checks() {
                    if !state.latest_checks.iter().any(|record| {
                        record.name == required.name && record.command == required.command
                    }) {
                        state.latest_checks.push(CheckRecord {
                            name: required.name.clone(),
                            command: required.command.clone(),
                            status: CheckStatus::Skipped,
                            exit_code: None,
                            output: "required check not executed on the final private round".into(),
                            duration_ms: 0,
                        });
                    }
                }
            }
        }
        let summary = build_final_summary(&outcome, &state);
        let unresolved_findings = if outcome.is_verified() {
            Vec::new()
        } else {
            state.latest_findings.clone()
        };
        let report = SwarmReport {
            run_id: self.run_id.clone(),
            prompt: self.request.prompt.clone(),
            outcome: outcome.clone(),
            preset: self.preset,
            rounds_completed: state.rounds_completed,
            max_rounds: self.limits.max_rounds,
            token_budget: self.limits.token_budget,
            assignments: self.assignments.clone(),
            tasks: state.tasks.clone(),
            last_reviewed_round: state.last_reviewed_round,
            unresolved_findings,
            checks: state.latest_checks.clone(),
            usage: state.usage.clone(),
            board_entries: self.board.snapshot(),
            summary,
            elapsed_ms: u64::try_from(state.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
        };
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.active = false;
            snap.round = state.rounds_completed;
            snap.roster = state.roster.values().cloned().collect();
            snap.tasks = state.tasks;
            snap.checks = state.latest_checks;
            snap.last_reviewed_round = report.last_reviewed_round;
            snap.findings = report.unresolved_findings.clone();
            snap.usage = state.usage;
            snap.outcome = Some(outcome);
            snap.report = Some(report.clone());
        }
        self.emit(SwarmEvent::Finished {
            report: Box::new(report),
        });
    }

    fn register_role_roster(&self, state: &mut RunState, name: &str, role: SwarmRole) {
        let assignment = self.assignments.get(role);
        let entry = state
            .roster
            .entry(name.to_owned())
            .or_insert_with(|| RosterEntry {
                name: name.to_owned(),
                role,
                execution_kind: assignment.execution_kind,
                provider_id: assignment.provider_id.clone(),
                model: assignment.model_slug.clone(),
                state: WorkerState::Idle,
                current_task: None,
                usage: RoleUsage::default(),
            })
            .clone();
        self.emit(SwarmEvent::WorkerUpdated { worker: entry });
    }

    fn set_worker_state(
        &self,
        state: &mut RunState,
        name: &str,
        worker_state: WorkerState,
        current_task: Option<&str>,
    ) {
        if let Some(entry) = state.roster.get_mut(name) {
            entry.state = worker_state;
            entry.current_task = current_task.map(str::to_owned);
            let cloned = entry.clone();
            self.emit(SwarmEvent::WorkerUpdated { worker: cloned });
        }
    }

    fn record_usage(&self, state: &mut RunState, name: &str, role: SwarmRole, usage: CallUsage) {
        if usage.input_tokens == 0 && usage.output_tokens == 0 && usage.cached_input_tokens == 0 {
            return;
        }
        let assignment = self.assignments.get(role);
        if !assignment.execution_kind.is_model() {
            return;
        }
        let pricing = self
            .request
            .user_config
            .pricing_for(&assignment.provider_id, &assignment.model_slug);
        state.usage.record_call(role, usage, pricing);
        if let Some(entry) = state.roster.get_mut(name) {
            entry.usage.add_call(usage, pricing);
            let cloned = entry.clone();
            self.emit(SwarmEvent::WorkerUpdated { worker: cloned });
        }
        self.emit(SwarmEvent::UsageUpdated {
            usage: state.usage.clone(),
            budget_tokens: self.limits.token_budget,
        });
    }

    fn record_unconfirmed_usage(
        &self,
        state: &mut RunState,
        name: &str,
        role: SwarmRole,
        charge: Option<crate::swarm::ProviderUnconfirmedUsage>,
    ) {
        let Some(charge) = charge else { return };
        state.usage.record_unconfirmed(role, charge);
        if let Some(entry) = state.roster.get_mut(name) {
            entry.usage.add_unconfirmed(charge);
            self.emit(SwarmEvent::WorkerUpdated {
                worker: entry.clone(),
            });
        }
        self.emit(SwarmEvent::UsageUpdated {
            usage: state.usage.clone(),
            budget_tokens: self.limits.token_budget,
        });
    }

    fn check_budget(&self, state: &RunState) -> Option<SwarmOutcome> {
        (state.usage.total_tokens >= self.limits.token_budget).then_some(
            SwarmOutcome::BudgetExhausted {
                used_tokens: state.usage.total_tokens,
                budget_tokens: self.limits.token_budget,
            },
        )
    }

    fn update_task(
        &self,
        state: &mut RunState,
        idx: usize,
        status: TaskStatus,
        reason: Option<String>,
    ) {
        if let Some(task) = state.tasks.get_mut(idx) {
            task.status = status;
            task.reason = reason;
            let cloned = task.clone();
            self.emit(SwarmEvent::TaskUpdated { task: cloned });
        }
    }

    fn post_board(&self, draft: NewBoardEntry) -> BoardEntry {
        let entry = self.board.post(draft);
        self.emit(SwarmEvent::BoardPosted {
            entry: entry.clone(),
        });
        entry
    }

    fn outcome_from_backend_error(&self, err: BackendError) -> SwarmOutcome {
        match err {
            BackendError::Paused(reason) => SwarmOutcome::Paused { reason },
            BackendError::Blocked(reason) | BackendError::Failed(reason) => {
                SwarmOutcome::Blocked { reason }
            }
            BackendError::Cancelled => SwarmOutcome::Cancelled,
        }
    }

    fn sync_snapshot(&self, state: &RunState) {
        let mut snap = self.snapshot.lock().unwrap();
        snap.round = state.rounds_completed;
        snap.roster = state.roster.values().cloned().collect();
        snap.tasks = state.tasks.clone();
        snap.checks = state.latest_checks.clone();
        snap.last_reviewed_round = state.last_reviewed_round;
        snap.findings = state.latest_findings.clone();
        snap.usage = state.usage.clone();
    }

    fn emit(&self, event: SwarmEvent) {
        let _ = self.event_tx.send(event);
    }
}

enum GateDecision {
    Terminate(SwarmOutcome),
    ContinueRepair(String),
}

const fn state_for_error(err: &BackendError) -> WorkerState {
    match err {
        BackendError::Paused(_) => WorkerState::Paused,
        BackendError::Cancelled => WorkerState::Cancelled,
        BackendError::Blocked(_) => WorkerState::Blocked,
        BackendError::Failed(_) => WorkerState::Failed,
    }
}

fn normalize_plan(mut plan: SwarmPlan, prompt: &str) -> SwarmPlan {
    if plan.summary.trim().is_empty() {
        plan.summary = format!("Execute request: {prompt}");
    }
    if plan.tasks.is_empty() {
        plan.tasks.push(PlannedTask {
            id: "task-1".to_owned(),
            worker_name: "worker_1".to_owned(),
            title: "Implement requested change".to_owned(),
            instructions: prompt.to_owned(),
            context_files: Vec::new(),
            owned_files: Vec::new(),
        });
    }
    let mut seen_ids = HashSet::new();
    let mut seen_workers = HashSet::new();
    for (idx, task) in plan.tasks.iter_mut().enumerate() {
        let base_id = if task.id.trim().is_empty() {
            format!("task-{}", idx + 1)
        } else {
            task.id.trim().to_owned()
        };
        task.id = make_unique(base_id, &mut seen_ids, '-');

        let base_worker = sanitize_worker_name(&task.worker_name, idx + 1);
        task.worker_name = make_unique(base_worker, &mut seen_workers, '_');
    }
    plan
}

fn make_unique(base: String, seen: &mut HashSet<String>, sep: char) -> String {
    if seen.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}{sep}{suffix}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn missing_required_check(records: &[CheckRecord]) -> Option<SwarmOutcome> {
    if records.is_empty() {
        return Some(SwarmOutcome::Blocked {
            reason: "verification blocked: no concrete checks were defined or executed".into(),
        });
    }
    let missing = records
        .iter()
        .find(|check| matches!(check.status, CheckStatus::Blocked | CheckStatus::Skipped))?;
    Some(SwarmOutcome::Blocked {
        reason: format!(
            "verification check '{}' {}: {}",
            missing.name,
            missing.status.as_str(),
            missing.output
        ),
    })
}

fn worker_state_for_outcome(outcome: &SwarmOutcome) -> WorkerState {
    match outcome {
        SwarmOutcome::Cancelled => WorkerState::Cancelled,
        SwarmOutcome::Paused { .. } => WorkerState::Paused,
        SwarmOutcome::Verified => WorkerState::Done,
        SwarmOutcome::Blocked { .. } => WorkerState::Blocked,
        SwarmOutcome::BudgetExhausted { .. }
        | SwarmOutcome::MaxRoundsReached { .. }
        | SwarmOutcome::NoProgress { .. } => WorkerState::Failed,
    }
}

fn sanitize_worker_name(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty()
        || matches!(
            cleaned.as_str(),
            "coordinator" | "reviewer" | "verifier" | "user"
        )
    {
        format!("worker_{fallback_idx}")
    } else {
        cleaned
    }
}

fn build_repair_feedback(verdict: &ReviewVerdict, failed_checks: &[&CheckRecord]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if verdict.has_blocking_findings() {
        let _ = writeln!(out, "Independent review findings: {}", verdict.summary);
        for f in &verdict.findings {
            let loc = f
                .file
                .as_deref()
                .map_or_else(String::new, |file| format!(" ({file})"));
            let _ = writeln!(out, "- [{}]{loc} {}", f.severity.as_str(), f.summary);
            if let Some(suggestion) = f.suggestion.as_deref() {
                let _ = writeln!(out, "  Suggestion: {suggestion}");
            }
        }
    }
    if !failed_checks.is_empty() {
        let _ = writeln!(out, "Failed verification checks:");
        for check in failed_checks {
            let code = check
                .exit_code
                .map_or_else(String::new, |c| format!(" (exit {c})"));
            let snippet: String = check.output.chars().take(1_200).collect();
            let _ = writeln!(
                out,
                "- {}{code}: {}\n{}",
                check.name, check.command, snippet
            );
        }
    }
    out
}

fn failure_signature(
    diff: &WorkspaceDiff,
    verdict: &ReviewVerdict,
    failed_checks: &[&CheckRecord],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(diff.diff_hash.as_bytes());
    hasher.update(b"\0");
    for f in &verdict.findings {
        if f.severity == FindingSeverity::Blocking {
            hasher.update(f.summary.trim().as_bytes());
            hasher.update(b"\n");
        }
    }
    hasher.update(b"\0");
    for c in failed_checks {
        hasher.update(c.name.as_bytes());
        hasher.update(b":");
        hasher.update(c.exit_code.unwrap_or(-1).to_le_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())[..16].to_owned()
}

fn build_final_summary(outcome: &SwarmOutcome, state: &RunState) -> String {
    match outcome {
        SwarmOutcome::Verified => format!(
            "Verified across {} check(s) in {} round(s)",
            state.latest_checks.len(),
            state.rounds_completed
        ),
        SwarmOutcome::Blocked { reason } => reason.clone(),
        SwarmOutcome::Paused { reason } => reason.to_string(),
        SwarmOutcome::Cancelled => "Cancelled by user".to_owned(),
        SwarmOutcome::BudgetExhausted {
            used_tokens,
            budget_tokens,
        } => format!("Shared token budget exhausted ({used_tokens} / {budget_tokens})"),
        SwarmOutcome::MaxRoundsReached { rounds } => {
            format!("Reached maximum repair rounds ({rounds}) with unresolved issues")
        }
        SwarmOutcome::NoProgress {
            consecutive_failures,
            signature,
        } => format!(
            "Stopped after {consecutive_failures} consecutive rounds without progress (sig {signature})"
        ),
    }
}

/// Ordinary-session adapter for in-crate fixtures only; it lacks native
/// project admission and pre-request accounting.
#[cfg(test)]
pub(super) struct AgentSwarmBackend {
    clients: BTreeMap<SwarmRole, LlmClient>,
    policy: Policy,
    assignments: ResolvedAssignments,
}

#[cfg(test)]
impl AgentSwarmBackend {
    #[must_use]
    pub(super) fn new(
        clients: BTreeMap<SwarmRole, LlmClient>,
        policy: Policy,
        assignments: ResolvedAssignments,
    ) -> Self {
        Self {
            clients,
            policy,
            assignments,
        }
    }

    fn client_for(&self, role: SwarmRole) -> Result<LlmClient, StepError> {
        self.clients.get(&role).cloned().ok_or_else(|| {
            let assignment = self.assignments.get(role);
            StepError::from(BackendError::Paused(PauseReason::MissingCredentials {
                role,
                provider_id: assignment.provider_id.clone(),
                detail: "no isolated client configured for role".to_owned(),
            }))
        })
    }

    fn build_role_agent(
        &self,
        role: SwarmRole,
        cwd: &Path,
        system_prompt: &str,
        read_only: bool,
    ) -> Result<Arc<AgentState>, StepError> {
        let client = self.client_for(role)?;
        let agent = if read_only {
            // Use OMS's isolated read-only planning registry (excludes write tools,
            // code_edit, shell, and Wasm modules) without ever widening `self.policy`.
            AgentState::planner_with_policy(client, cwd, self.policy.clone().into_read_only())
                .with_system_prompts([Message::system(system_prompt)])
        } else {
            AgentState::new(client, cwd)
                .with_policy(self.policy.clone())
                .with_tool_activation(&ToolActivation::load_global())
                .with_engine_builder(EngineBuilder::builtin())
                .with_middleware_activation_config(MiddlewareActivation {
                    enabled: false,
                    ..Default::default()
                })
                .with_system_prompts([Message::system(system_prompt)])
                // Prevent recursive swarms and nested sub-agent fanout.
                .without_tool("spawn_sub_agent")
                .without_tool("run_sub_agent")
                .without_tool("wait_sub_tasks")
        };
        Ok(Arc::new(agent))
    }

    async fn run_isolated_turn(
        &self,
        spec: TurnSpec<'_>,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> Result<(String, CallUsage), StepError> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let base = self.build_role_agent(spec.role, cwd, spec.system_prompt, spec.read_only)?;
        let agent = Arc::new(
            base.fork_for_subagent(spec.name)
                .map_err(|e| StepError::from(BackendError::Failed(e.to_string())))?
                .with_event_sender(tx),
        );
        let engine = agent
            .engine_builder()
            .build()
            .map_err(|e| StepError::from(BackendError::Failed(e.to_string())))?;
        let session_id = format!("swarm_{}_{:08x}", spec.name, rand::random::<u32>());
        let session = Arc::new(Session::new(&session_id, Arc::clone(&agent)).into_subagent());

        let listener_cancel = cancel.child_token();
        let listener = spec.board_hook.map(|(board, task_id)| {
            spawn_board_listener(
                Arc::clone(&agent),
                board,
                spec.name.to_owned(),
                task_id,
                listener_cancel.clone(),
            )
        });

        let run_result = crate::local_trace::without_foreground_trace(engine.run_single_turn(
            Arc::clone(&session),
            String::new(),
            spec.user_prompt.to_owned(),
            cancel,
        ))
        .await;

        listener_cancel.cancel();
        if let Some(handle) = listener {
            let _ = handle.await;
        }

        let summary = session.token_usage_summary();
        let usage = CallUsage {
            input_tokens: summary.input_tokens,
            output_tokens: summary.output_tokens,
            cached_input_tokens: summary.cached_input_tokens,
            ..Default::default()
        };

        if cancel.is_cancelled() {
            return Err(StepError::new(BackendError::Cancelled, usage));
        }

        while let Ok(event) = rx.try_recv() {
            if let EventMsg::Error {
                message,
                error_code,
                params,
            } = event.msg
            {
                return Err(StepError::new(
                    classify_error_event(
                        spec.role,
                        &self.assignments.get(spec.role).provider_id,
                        &error_code,
                        &message,
                        &params,
                    ),
                    usage,
                ));
            }
        }

        if let Err(err) = run_result {
            return Err(StepError::new(
                BackendError::Failed(format!("{err:#}")),
                usage,
            ));
        }

        let text = session.last_agent_message().unwrap_or_default();
        Ok((text, usage))
    }
}

#[cfg(test)]
struct TurnSpec<'a> {
    role: SwarmRole,
    name: &'a str,
    system_prompt: &'a str,
    user_prompt: &'a str,
    read_only: bool,
    board_hook: Option<(MessageBoard, String)>,
}

/// Wire reactive board wakeups into a live worker turn via [`AgentState`]'s
/// mailbox without polling the model or replaying the full feed. Opens the
/// mailbox before spawning and advances the board watermark only after
/// `try_push_mail` succeeds so entries arriving as a turn closes are never lost.
#[cfg(test)]
fn spawn_board_listener(
    agent: Arc<AgentState>,
    board: MessageBoard,
    worker_name: String,
    task_id: String,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    agent.open_mailbox();
    tokio::spawn(async move {
        loop {
            let (entries, seq) = board
                .wait_relevant_unacked(&worker_name, Some(&task_id), &cancel)
                .await;
            if entries.is_empty() || cancel.is_cancelled() {
                break;
            }
            let mut text = String::from("Live swarm board update:\n");
            for entry in entries {
                use std::fmt::Write as _;
                let _ = writeln!(
                    text,
                    "- [#{} {} ({})] {}",
                    entry.seq,
                    entry.author,
                    entry.kind.label(),
                    entry.summary
                );
            }
            if agent
                .try_push_mail(
                    MailType::SubAgent {
                        sender_agent_id: "swarm-board".to_owned(),
                    },
                    Message::sub_agent(text, "swarm-board"),
                )
                .is_ok()
            {
                board.ack_watermark(&worker_name, seq);
            } else {
                // Mailbox already closed as the turn finishes; leave
                // watermark unacknowledged for the next repair round.
                break;
            }
        }
    })
}

#[cfg(test)]
impl SwarmBackend for AgentSwarmBackend {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            let shell_hint = if cfg!(windows) {
                "PowerShell (Windows)"
            } else {
                "bash (POSIX)"
            };
            let system = format!(
                "You are the swarm coordinator. Split the user request into concrete independent worker tasks and define concrete {shell_hint} verification checks. Respond ONLY with valid JSON matching: {{\"summary\": string, \"tasks\": [{{\"id\": string, \"worker_name\": string, \"title\": string, \"instructions\": string, \"context_files\": [string], \"owned_files\": [string]}}], \"checks\": [{{\"name\": string, \"command\": string}}]}}."
            );
            let (raw, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Coordinator,
                        name: "coordinator",
                        system_prompt: &system,
                        user_prompt: request,
                        read_only: true,
                        board_hook: None,
                    },
                    cwd,
                    cancel,
                )
                .await?;
            let plan = parse_json_payload::<SwarmPlan>(&raw).unwrap_or_else(|| SwarmPlan {
                summary: raw.trim().to_owned(),
                tasks: Vec::new(),
                checks: Vec::new(),
            });
            Ok(PlanOutput { plan, usage })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            let system = "You are an isolated swarm worker. Implement ONLY your assigned task using the available workspace tools. Preserve existing user edits in unrelated code. Do not attempt to spawn sub-agents or nested swarms. End with a concise summary of what you changed.";
            let user = format_worker_prompt(&input);
            let (text, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Worker,
                        name: &input.task.worker_name,
                        system_prompt: system,
                        user_prompt: &user,
                        read_only: false,
                        board_hook: Some((input.board, input.task.id)),
                    },
                    cwd,
                    cancel,
                )
                .await?;
            Ok(WorkerOutput {
                summary: first_line_or(&text, "completed worker pass"),
                handoff_note: (!text.trim().is_empty()).then_some(text),
                usage,
            })
        })
    }

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            let system = "You are a fresh, independent code reviewer. You have NOT seen the implementer's reasoning. Inspect ONLY the original user request, the unified diff, and the verification check evidence. Respond ONLY with valid JSON: {\"approved\": bool, \"summary\": string, \"findings\": [{\"id\": string, \"severity\": \"blocking\"|\"warning\"|\"info\", \"file\": string|null, \"summary\": string, \"suggestion\": string|null}]}.";
            let user = format_reviewer_prompt(&input);
            let (raw, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Reviewer,
                        name: "reviewer",
                        system_prompt: system,
                        user_prompt: &user,
                        read_only: true,
                        board_hook: None,
                    },
                    cwd,
                    cancel,
                )
                .await?;
            let verdict = parse_review_verdict(&raw);
            Ok(ReviewOutput { verdict, usage })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            let started = Instant::now();
            let agent =
                self.build_role_agent(SwarmRole::Verifier, cwd, "Verifier command runner", false)?;
            let tool_name = if cfg!(windows) { "powershell" } else { "bash" };
            let args = serde_json::json!({ "command": check.command }).to_string();
            let result = agent
                .dispatch_tool(tool_name, &args, cancel, "swarm-verify")
                .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cancel.is_cancelled() {
                return Err(StepError::from(BackendError::Cancelled));
            }
            let record = match result {
                Ok(out) => {
                    let status = match out.exit_code {
                        Some(0) => CheckStatus::Passed,
                        Some(_) => CheckStatus::Failed,
                        None => CheckStatus::Blocked,
                    };
                    CheckRecord {
                        name: check.name.clone(),
                        command: check.command.clone(),
                        status,
                        exit_code: out.exit_code,
                        output: out.output,
                        duration_ms,
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    // A command timeout is a repairable check failure (e.g. infinite loop),
                    // whereas sandbox/policy refusal is a verification blocker.
                    let status = if msg.to_ascii_lowercase().contains("timed out") {
                        CheckStatus::Failed
                    } else {
                        CheckStatus::Blocked
                    };
                    CheckRecord {
                        name: check.name.clone(),
                        command: check.command.clone(),
                        status,
                        exit_code: None,
                        output: msg,
                        duration_ms,
                    }
                }
            };
            Ok(VerifyOutput {
                check: record,
                usage: CallUsage::default(),
            })
        })
    }
}

#[cfg(test)]
fn classify_error_event(
    role: SwarmRole,
    provider_id: &str,
    error_code: &str,
    message: &str,
    params: &serde_json::Value,
) -> BackendError {
    let api_code = (error_code == "llm.api")
        .then(|| {
            params
                .get("original_code")
                .and_then(serde_json::Value::as_str)
        })
        .flatten();
    // The engine supplies typed error codes. Raw HTTP responses have
    // status/body, not original_code. Accept the provider's structured code
    // when it appears in a HTTP 429 JSON error body; prose mentioning quota
    // could instead mean a short-term RPM/TPM throttle.
    let http_quota = error_code == "llm.http.429"
        && params
            .get("body")
            .and_then(serde_json::Value::as_str)
            .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
            .is_some_and(|body| {
                body.pointer("/error/code")
                    .and_then(serde_json::Value::as_str)
                    == Some("insufficient_quota")
            });
    if error_code == "llm.usage_limit_reached"
        || error_code == "llm.http.402"
        || api_code == Some("insufficient_quota")
        || http_quota
    {
        let resets_at = params
            .get("resets_at")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        return BackendError::Paused(PauseReason::QuotaExhausted {
            role,
            provider_id: provider_id.to_owned(),
            detail: message.to_owned(),
            resets_at,
        });
    }
    if error_code == "llm.http.401"
        || error_code == "llm.http.403"
        || api_code == Some("invalid_api_key")
    {
        return BackendError::Paused(PauseReason::MissingCredentials {
            role,
            provider_id: provider_id.to_owned(),
            detail: message.to_owned(),
        });
    }
    BackendError::Failed(message.to_owned())
}

#[cfg(test)]
fn format_worker_prompt(input: &WorkerInput) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Original request: {}", input.request);
    let _ = writeln!(
        out,
        "Assigned task [{}] (round {}): {}",
        input.task.id, input.round, input.task.title
    );
    let _ = writeln!(out, "Instructions:\n{}", input.task.instructions);
    if !input.task.owned_files.is_empty() {
        let _ = writeln!(out, "Owned files: {}", input.task.owned_files.join(", "));
    }
    if !input.scoped_files_context.is_empty() {
        let _ = writeln!(
            out,
            "\nRelevant file contents:\n{}",
            input.scoped_files_context
        );
    }
    if let Some(feedback) = input.repair_feedback.as_deref() {
        let _ = writeln!(out, "\nActionable failures to repair:\n{feedback}");
    }
    if !input.board_updates.is_empty() {
        let _ = writeln!(out, "\nUnread board updates:");
        for entry in &input.board_updates {
            let _ = writeln!(
                out,
                "- [#{} {} ({})] {}",
                entry.seq,
                entry.author,
                entry.kind.label(),
                entry.summary
            );
        }
    }
    out
}

#[cfg(test)]
fn format_reviewer_prompt(input: &ReviewInput) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Original user request:\n{}", input.request);
    let _ = writeln!(out, "\nReview round: {}", input.round);
    let _ = writeln!(
        out,
        "Changed files: {}",
        if input.diff.changed_files.is_empty() {
            "(none)".to_owned()
        } else {
            input.diff.changed_files.join(", ")
        }
    );
    let _ = writeln!(
        out,
        "\nUnified diff:\n```diff\n{}\n```",
        input.diff.unified_diff
    );
    if !input.checks.is_empty() {
        let _ = writeln!(out, "\nVerification check results:");
        for check in &input.checks {
            let code = check
                .exit_code
                .map_or_else(String::new, |c| format!(" exit={c}"));
            let _ = writeln!(
                out,
                "- [{}]{code} {}: {}",
                check.status.as_str(),
                check.name,
                check.command
            );
            if !check.output.trim().is_empty() {
                let snippet: String = check.output.chars().take(1_200).collect();
                let _ = writeln!(out, "  output:\n  {snippet}");
            }
        }
    }
    if !input.user_corrections.is_empty() {
        let _ = writeln!(out, "\nUser corrections:");
        for entry in &input.user_corrections {
            let _ = writeln!(out, "- {}", entry.summary);
        }
    }
    out
}

#[cfg(test)]
fn parse_review_verdict(raw: &str) -> ReviewVerdict {
    if let Some(verdict) = parse_json_payload::<ReviewVerdict>(raw) {
        return verdict;
    }
    // Fail closed on unparseable reviewer output: never treat garbled output as approved.
    ReviewVerdict {
        approved: false,
        summary: "Reviewer returned non-structured response; requiring explicit JSON verdict"
            .to_owned(),
        findings: vec![ReviewFinding {
            id: "review-parse".to_owned(),
            severity: FindingSeverity::Blocking,
            file: None,
            summary: first_line_or(raw, "unparseable reviewer verdict"),
            suggestion: Some("Inspect diff and rerun review".to_owned()),
        }],
    }
}

#[cfg(test)]
fn parse_json_payload<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Some(parsed);
    }
    // Strip optional ```json ... ``` fence safely (guard start <= end).
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start <= end {
            if let Ok(parsed) = serde_json::from_str::<T>(&trimmed[start..=end]) {
                return Some(parsed);
            }
        }
    }
    None
}

#[cfg(test)]
fn first_line_or(text: &str, fallback: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(fallback)
        .chars()
        .take(200)
        .collect()
}

#[cfg(test)]
mod provider_error_tests {
    use super::*;

    use crate::client::error::LlmError;
    use crate::error::CodedError;
    use crate::retry::MaybeRetryable;

    fn classify(error: &LlmError) -> BackendError {
        classify_error_event(
            SwarmRole::Reviewer,
            "fixture-reviewer",
            &error.code(),
            &error.to_string(),
            &serde_json::Value::Object(error.params().into_owned()),
        )
    }

    #[test]
    fn provider_errors_keep_failure_or_pause_on_the_assigned_route() {
        for status in [401, 403] {
            let error = LlmError::from_http_status(status, "fixture".to_owned(), None);
            assert!(!error.is_retryable());
            assert!(matches!(
                classify(&error),
                BackendError::Paused(PauseReason::MissingCredentials {
                    role: SwarmRole::Reviewer, provider_id, ..
                }) if provider_id == "fixture-reviewer"
            ));
        }
        let raw_http_quota = LlmError::from_http_status(
            429,
            r#"{"error":{"code":"insufficient_quota"}}"#.to_owned(),
            None,
        );
        // The inner transport still treats raw HTTP 429 as retryable on
        // the same provider. This test checks the outer result only.
        assert!(raw_http_quota.is_retryable());
        for error in [
            LlmError::from_http_status(402, "fixture".to_owned(), None),
            LlmError::from_api_error(Some("insufficient_quota".to_owned()), "fixture".to_owned()),
            LlmError::from_http_status(
                429,
                r#"{"error":{"type":"usage_limit_reached","message":"fixture","resets_at":1700000000}}"#.to_owned(),
                None,
            ),
            raw_http_quota,
        ] {
            assert!(matches!(
                classify(&error),
                BackendError::Paused(PauseReason::QuotaExhausted {
                    role: SwarmRole::Reviewer, provider_id, ..
                }) if provider_id == "fixture-reviewer"
            ));
        }
        let transient = LlmError::from_http_status(
            429,
            r#"{"error":{"code":"rate_limit_exceeded","message":"per-minute quota exceeded"}}"#
                .to_owned(),
            None,
        );
        assert!(transient.is_retryable());
        assert!(matches!(classify(&transient), BackendError::Failed(_)));
    }

    #[tokio::test]
    async fn verifier_override_pause_serializes_local_checks_and_unresolved_models() {
        let path = tempfile::tempdir().unwrap();
        let fixture: crate::providers::Provider = serde_json::from_value(serde_json::json!({
            "id": "fixture", "base_url": "http://127.0.0.1:1", "reasoning_efforts": [],
        }))
        .unwrap();
        let mut config = SwarmUserConfig::default();
        config
            .roles
            .set(SwarmRole::Verifier, Some("other/provider".to_owned()));
        let request = SwarmRequest {
            prompt: "synthetic pause fixture".to_owned(),
            cwd: path.path().to_owned(),
            policy: Policy::workspace_write([path.path().to_owned()]),
            session_model: "main".to_owned(),
            session_effort: Some("medium".to_owned()),
            web_search: false,
            user_config: config,
            overrides: SwarmRunOverrides::default(),
            frontend_name: "fixture".to_owned(),
            frontend_version: "0".to_owned(),
        };
        let reason = super::super::resolve_role_assignments_with_providers(
            std::slice::from_ref(&fixture),
            &fixture,
            &request.session_model,
            request.session_effort.as_deref(),
            &request.user_config,
            &request.overrides,
        )
        .expect_err("configured upper-level verifier must not start");
        assert_eq!(reason, PauseReason::VerifierModelUnavailable);
        let preset = SwarmPreset::Eco;
        let handle = spawn_paused_handle(
            "synthetic".to_owned(),
            request,
            preset,
            preset.default_limits(),
            None,
            reason,
        );
        let (report, events) = run_swarm_to_completion(handle).await.unwrap();
        assert!(report.usage.by_role.is_empty());
        assert_eq!(events.len(), 3);
        for event in events {
            let json = serde_json::to_value(&event).unwrap();
            let assignments = match event {
                SwarmEvent::Started { .. } => &json["assignments"],
                SwarmEvent::Finished { .. } => &json["report"]["assignments"],
                SwarmEvent::Paused { reason } => {
                    assert_eq!(reason, PauseReason::VerifierModelUnavailable);
                    continue;
                }
                SwarmEvent::Planned { .. }
                | SwarmEvent::RoundStarted { .. }
                | SwarmEvent::WorkerUpdated { .. }
                | SwarmEvent::TaskUpdated { .. }
                | SwarmEvent::WriteConflictSerialized { .. }
                | SwarmEvent::BoardPosted { .. }
                | SwarmEvent::ReviewCompleted { .. }
                | SwarmEvent::CheckCompleted { .. }
                | SwarmEvent::UsageUpdated { .. } => {
                    panic!("paused before roster or any work: {event:?}")
                }
            };
            assert_eq!(assignments["session_model"], "main");
            for (name, kind) in [
                ("verifier", "local_checks"),
                ("worker", "unresolved"),
                ("reviewer", "unresolved"),
                ("coordinator", "unresolved"),
            ] {
                let role = &assignments["roles"][name];
                assert_eq!(role["execution_kind"], kind);
                for field in ["provider_id", "model_slug", "effort", "reference"] {
                    assert!(role.get(field).is_none(), "unexpected {field} for {name}");
                }
            }
        }
    }
}

#[cfg(test)]
mod correction_intake_tests {
    use super::*;
    use crate::swarm::RoleExecutionKind;

    fn inert_handle() -> SwarmHandle {
        let (tx, events) = mpsc::unbounded_channel();
        SwarmHandle {
            run_id: "inert-run".into(),
            events,
            cancel: CancellationToken::new(),
            board: MessageBoard::new(),
            snapshot: Arc::new(Mutex::new(SwarmSnapshot {
                active: true,
                round: 1,
                roster: vec![RosterEntry {
                    name: "fixture-worker".into(),
                    role: SwarmRole::Worker,
                    execution_kind: RoleExecutionKind::Model,
                    provider_id: "fixture".into(),
                    model: "inert".into(),
                    state: WorkerState::Idle,
                    current_task: None,
                    usage: RoleUsage::default(),
                }],
                ..SwarmSnapshot::default()
            })),
            live_event_tx: Arc::new(Mutex::new(Some(tx))),
            task: None,
            reap_failed: false,
            private_run: None,
            project_tree: None,
            project_execution: None,
        }
    }

    #[test]
    fn accepted_late_correction_invalidates_gate_then_seal_rejects_future_input() {
        let mut handle = inert_handle();
        let reviewed = handle.board.latest_user_correction_seq();
        let receipt = handle
            .try_queue_correction(
                "inert-run",
                Some("fixture-worker".into()),
                "inert correction".into(),
            )
            .unwrap();
        assert_eq!(
            handle.events.try_recv().unwrap(),
            SwarmEvent::BoardPosted {
                entry: receipt.clone()
            }
        );
        assert!(!seal_correction_intake_if_caught_up(
            &handle.live_event_tx,
            &handle.board,
            reviewed
        ));
        assert!(seal_correction_intake_if_caught_up(
            &handle.live_event_tx,
            &handle.board,
            receipt.seq
        ));
        assert!(handle
            .try_queue_correction("inert-run", None, "late".into())
            .is_none());
        assert_eq!(handle.board_entries(), vec![receipt]);
        assert!(handle.events.try_recv().is_err());
    }

    #[test]
    fn closed_or_revoked_intake_preserves_empty_board_and_no_false_receipt() {
        for case in [
            "sealed",
            "no receiver",
            "revoked",
            "wrong run",
            "wrong target",
        ] {
            let mut handle = inert_handle();
            if case == "sealed" {
                assert!(seal_correction_intake_if_caught_up(
                    &handle.live_event_tx,
                    &handle.board,
                    0
                ));
            } else if case == "no receiver" {
                handle.events.close();
            } else if case == "revoked" {
                handle.stop();
            }
            let run = if case == "wrong run" {
                "new-run"
            } else {
                "inert-run"
            };
            let target = (case == "wrong target").then(|| "nobody".into());
            assert!(
                handle
                    .try_queue_correction(run, target, "inert".into())
                    .is_none(),
                "{case}"
            );
            assert!(handle.board_entries().is_empty(), "{case}");
            assert_eq!(handle.board.latest_user_correction_seq(), 0, "{case}");
            assert!(handle.events.try_recv().is_err(), "{case}");
        }
    }
}

#[cfg(test)]
mod host_intake_tests {
    use super::super::sqlite_authority::FixtureApproval;
    use super::*;

    fn request(workspace: PathBuf, policy: Policy) -> SwarmRequest {
        SwarmRequest {
            prompt: "ordinary synthetic source edit".into(),
            cwd: workspace,
            policy,
            session_model: "unset-fixture".into(),
            session_effort: None,
            web_search: false,
            user_config: SwarmUserConfig::default(),
            overrides: SwarmRunOverrides::default(),
            frontend_name: "synthetic-test".into(),
            frontend_version: "0".into(),
        }
    }

    fn scratch_agent(path: &Path, policy: Policy) -> AgentState {
        AgentState::new(LlmClient::new_null(), path)
            .with_policy(policy)
            .with_ui_kind(&crate::agent::UiKind::Cli)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_session_store(Arc::new(crate::session::store::SessionStore::in_memory()))
    }

    fn confirm(
        host: &mut SwarmHostIntake,
        offer: PrivateScratchOffer,
        code: &str,
        conversation: &Conversation,
    ) -> anyhow::Result<SwarmHandle> {
        host.confirm_scratch(
            offer,
            code,
            conversation,
            "synthetic task label".into(),
            SwarmRunOverrides::default(),
        )
    }

    #[tokio::test]
    async fn scratch_consent_uses_exact_displayed_destination_and_source() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_owned();
        let actual_source = workspace.join(SCRATCH_NAME);
        std::fs::write(&actual_source, b"fn untouched() {}").unwrap();
        let mut conversation = Conversation::spawn_unchecked(scratch_agent(
            &workspace,
            Policy::workspace_write([workspace.clone()]),
        ));
        let mut host = SwarmHostIntake::default();
        let offer = host.prepare_scratch(&conversation).unwrap();
        let id = offer.destination();
        let code = offer.code().to_owned();
        assert_eq!(offer.virtual_file(), SCRATCH_NAME);
        assert_eq!(offer.initial_contents(), SCRATCH_CONTENTS);
        let mut run = confirm(&mut host, offer, &code, &conversation).unwrap();
        assert_eq!(
            run.run_id,
            format!("private-{}-1", id.trim_start_matches("memory-"))
        );
        assert_eq!(
            run.private_run.as_ref().unwrap().initial_fixture().unwrap(),
            (0, 1, SCRATCH_CONTENTS.as_bytes().to_vec())
        );
        assert!(matches!(
            run.snapshot().outcome,
            Some(SwarmOutcome::Blocked { .. })
        ));
        assert!(matches!(
            run.events.recv().await,
            Some(SwarmEvent::Finished { .. })
        ));
        assert!(run.events.recv().await.is_none());
        assert_eq!(std::fs::read(&actual_source).unwrap(), b"fn untouched() {}");
        assert!(
            host.require_approval().is_err(),
            "no reusable pending grant"
        );
        run.reap().await.unwrap();
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn scratch_consent_does_not_follow_old_offer_code_or_retired_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_owned();
        let mut conversation = Conversation::spawn_unchecked(scratch_agent(
            &workspace,
            Policy::workspace_write([workspace.clone()]),
        ));
        let mut host = SwarmHostIntake::default();
        let old = host.prepare_scratch(&conversation).unwrap();
        let old_code = old.code().to_owned();
        let current = host.prepare_scratch(&conversation).unwrap();
        assert_ne!(old_code, current.code());
        assert_ne!(old.destination(), current.destination());
        assert!(confirm(&mut host, old, &old_code, &conversation).is_err());
        assert!(confirm(&mut host, current, &old_code, &conversation).is_err());
        let next = host.prepare_scratch(&conversation).unwrap();
        let next_code = next.code().to_owned();
        host.discard_pending();
        assert!(confirm(&mut host, next, &next_code, &conversation).is_err());
        assert!(host.require_approval().is_err());
        conversation.shutdown().await;
    }

    #[tokio::test]
    async fn scratch_consent_rejects_changed_submission_revision_and_live_binding() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_owned();
        let writable = Policy::workspace_write([workspace.clone()]);
        let mut conversation =
            Conversation::spawn_unchecked(scratch_agent(&workspace, writable.clone()));
        let mut host = SwarmHostIntake::default();
        let offer = host.prepare_scratch(&conversation).unwrap();
        let code = offer.code().to_owned();
        conversation.submitter().interrupt(); // local event submission only, no provider
        assert!(confirm(&mut host, offer, &code, &conversation).is_err());
        // Tokio has not yielded. A new snapshot must also refuse the
        // already-minted FIFO item although its identifier no longer changes.
        assert!(host.prepare_scratch(&conversation).is_err());
        conversation.shutdown().await;

        let mut conversation =
            Conversation::spawn_unchecked(scratch_agent(&workspace, writable.clone()));
        let offer = host.prepare_scratch(&conversation).unwrap();
        let code = offer.code().to_owned();
        let original_session = conversation.session_id().to_owned();
        conversation
            .rebind_agent(scratch_agent(&workspace, writable))
            .await
            .unwrap();
        assert_eq!(conversation.session_id(), original_session);
        assert!(confirm(&mut host, offer, &code, &conversation).is_err());

        let offer = host.prepare_scratch(&conversation).unwrap();
        let code = offer.code().to_owned();
        conversation
            .rebind_agent(scratch_agent(
                &workspace,
                Policy::read_only([workspace.clone()]),
            ))
            .await
            .unwrap();
        assert!(confirm(&mut host, offer, &code, &conversation).is_err());
        assert!(host.prepare_scratch(&conversation).is_err());
        conversation.shutdown().await;
    }

    #[test]
    fn host_intake_no_grant_never_loads_settings_or_launches() {
        let err = SwarmHostIntake::default()
            .start(|| panic!("unapproved entry reached request builder"))
            .err()
            .expect("missing private grant must block");
        assert!(err.to_string().contains("host-approved private workspace"));

        let synthetic_path = tempfile::tempdir().unwrap();
        let denied = start_swarm(request(synthetic_path.path().to_owned(), Policy::strict()));
        assert!(denied
            .err()
            .unwrap()
            .to_string()
            .contains("no workers started"));
    }

    #[test]
    fn model_startup_denial_does_not_turn_local_approval_into_billing_authority() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().to_owned();
        let policy = Policy::workspace_write([path.clone()]);
        let without_workspace = SwarmHostIntake::default().model_launch_denial();
        assert_eq!(
            without_workspace.code(),
            "swarm_billing_disclosure_unenrolled"
        );
        assert!(without_workspace
            .to_string()
            .contains("host-approved private workspace"));

        let (draft, decision) = FixtureApproval::inspect(path, policy).unwrap();
        let granted_locally = SwarmHostIntake {
            pending: Some(draft.confirm(decision).unwrap()),
            ..SwarmHostIntake::default()
        };
        assert!(granted_locally.require_approval().is_ok());
        let still_denied = granted_locally.model_launch_denial();
        assert_eq!(still_denied.code(), without_workspace.code());
        assert!(still_denied
            .to_string()
            .contains("does not authorize provider billing or disclosure"));
        let error = granted_locally
            .start_model(|| panic!("billing denial must not call the request builder"))
            .err()
            .expect("model launch must deny");
        assert_eq!(
            error.downcast_ref::<ModelLaunchDenied>(),
            Some(&still_denied)
        );
        assert!(granted_locally.require_approval().is_ok());
        assert_eq!(workspace.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn host_intake_needs_exact_explicit_consent_and_current_binding() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_owned();
        let policy = Policy::workspace_write([workspace.clone()]);
        assert!(FixtureApproval::inspect(
            workspace.clone(),
            Policy::read_only([workspace.clone()])
        )
        .is_err());
        let (draft, mut decision) =
            FixtureApproval::inspect(workspace.clone(), policy.clone()).unwrap();
        decision[0] ^= 1;
        assert!(draft.confirm(decision).is_err());

        let (draft, decision) =
            FixtureApproval::inspect(workspace.clone(), policy.clone()).unwrap();
        let mut intake = SwarmHostIntake {
            pending: Some(draft.confirm(decision).unwrap()),
            ..SwarmHostIntake::default()
        };
        let changed = intake.start(|| {
            Ok(request(
                workspace.clone(),
                Policy::read_only([workspace.clone()]),
            ))
        });
        assert!(changed
            .err()
            .unwrap()
            .to_string()
            .contains("current binding"));
        assert!(intake.require_approval().is_err());

        let (draft, decision) =
            FixtureApproval::inspect(workspace.clone(), policy.clone()).unwrap();
        let mut intake = SwarmHostIntake {
            pending: Some(draft.confirm(decision).unwrap()),
            ..SwarmHostIntake::default()
        };
        let other = tempfile::tempdir().unwrap();
        let wrong_root = intake.start(|| Ok(request(other.path().to_owned(), policy.clone())));
        assert!(wrong_root
            .err()
            .unwrap()
            .to_string()
            .contains("current binding"));

        let (draft, decision) = FixtureApproval::inspect(workspace, policy).unwrap();
        let mut intake = SwarmHostIntake {
            pending: Some(draft.confirm(decision).unwrap()),
            ..SwarmHostIntake::default()
        };
        intake.discard_pending();
        assert!(intake
            .start(|| panic!("a previous binding's pending consent leaked"))
            .is_err());
    }

    #[tokio::test]
    async fn host_intake_private_edits_revoke_before_runtime_rebind() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_owned();
        let policy = Policy::workspace_write([workspace.clone()]);
        let (draft, decision) =
            FixtureApproval::inspect(workspace.clone(), policy.clone()).unwrap();
        let mut intake = SwarmHostIntake {
            pending: Some(draft.confirm(decision).unwrap()),
            ..SwarmHostIntake::default()
        };
        let mut handle = intake.start(|| Ok(request(workspace, policy))).unwrap();
        assert!(intake.require_approval().is_err(), "grant is single-use");
        assert!(!handle.snapshot().active);
        assert!(matches!(
            handle.snapshot().outcome,
            Some(SwarmOutcome::Blocked { .. })
        ));

        let private = handle.private_run.as_ref().unwrap();
        assert!(private.stage_fixture(1, b"fn unrelated() {}").is_err());
        assert_eq!(
            private
                .stage_fixture(0, b"fn approved_update() {}")
                .unwrap(),
            1
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            0,
            "no working tree edits"
        );

        let event = handle.events.recv().await.expect("terminal outcome");
        assert!(
            matches!(event, SwarmEvent::Finished { .. }),
            "inert admission did not start workers"
        );
        assert!(handle.events.recv().await.is_none());
        // This is the same confirmed barrier the TUI runtime waits on before
        // installing another model, permission, provider or session binding.
        handle.revoke(Duration::from_secs(2)).await.unwrap();
        assert!(handle.cancel_token().is_cancelled());
        let private = handle.private_run.as_ref().unwrap();
        assert!(private.stage_fixture(0, b"fn late_update() {}").is_err());
        handle.reap().await.unwrap();
    }
}
