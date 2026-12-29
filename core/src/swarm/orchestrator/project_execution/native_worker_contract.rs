//! Connect one separately consented counted Worker to the native private
//! project's typed edit contract. This does not enroll a coordinator,
//! independent reviewer, or checker, and cannot start the complete swarm.

use super::super::provider_admission::{
    dispatch_prepared_native_invocation, NativeTransportSelection, OwnedNativeRoleResult,
    PreparedNativeInvocation,
};
use super::{
    project_worker_admission, state_error, with_usage, BackendError, BoxFuture, CallUsage,
    IndependentReviewCall, IndependentReviewReply, PlanOutput, PlannedCheck, ProjectRoles,
    ProjectWorkerReply, ProjectWorkerRequest, ReviewInput, SettledWorkerUsage, StepError,
    WorkerInput, WorkerOutput,
};
use crate::session::client::{Conversation, NativeRolePublication};
use crate::swarm::{
    project_tree::{ProjectGate, ProjectRoleLease},
    ApprovedRoleConsent, PrivateProjectWorktree, ProjectEdit, ProjectEditReceipt,
    ProviderRoleOffer, ProviderRoleRequest, SwarmHostIntake, SwarmRole,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// The native frontend explicitly selects these limits. They are shared
/// across the private run, not a new allowance for each worker.
pub struct NativeProjectWorkerSettings {
    pub provider_id: String,
    pub model_slug: String,
    pub total_token_limit: u64,
    pub total_count_requests: u32,
    pub total_generation_requests: u32,
    pub output_token_limit: u64,
}

struct WorkerContractStamp {
    owner: Arc<ProjectGate>,
    run_id: String,
    lease: ProjectRoleLease,
    file_dependencies: bool,
    request_sha256: [u8; 32],
    round: u32,
    task_id: String,
    worker_name: String,
}

impl WorkerContractStamp {
    fn matches_task(&self, run_id: &str, round: u32, task_id: &str, worker: Option<&str>) -> bool {
        self.run_id == run_id
            && self.round == round
            && self.task_id == task_id
            && worker.is_none_or(|worker| self.worker_name == worker)
    }

    fn check_tree(&self, tree: &PrivateProjectWorktree) -> Result<()> {
        ensure!(
            tree.owns_gate(&self.owner) && tree.run_id() == self.run_id,
            "native worker belongs to another project"
        );
        drop(self.lease.live()?);
        // Check the actual private projection, including contextual files,
        // before any new host acceptance. No original project read.
        drop(tree.observe(&[])?);
        Ok(())
    }

    fn check_request(&self, request: &ProjectWorkerRequest) -> Result<()> {
        ensure!(
            request.run_id == self.run_id
                && request_digest(request, self.file_dependencies)? == self.request_sha256,
            "native worker task or selected evidence changed; a new exact approval is required"
        );
        drop(self.lease.live()?);
        Ok(())
    }
}

fn request_digest(request: &ProjectWorkerRequest, file_dependencies: bool) -> Result<[u8; 32]> {
    if file_dependencies {
        // The exact task, run, round, original assignee, owned/context bytes
        // and versions, board inputs and repair feedback stay bound. Only
        // unrelated GLOBAL revision/digest changes are ignored.
        let mut value = serde_json::to_value(request)?;
        let object = value
            .as_object_mut()
            .context("invalid native role request")?;
        object.remove("revision");
        object.remove("tree_sha256");
        Ok(Sha256::digest(serde_json::to_vec(&value)?).into())
    } else {
        Ok(Sha256::digest(serde_json::to_vec(request)?).into())
    }
}

/// The exact counted provider offer plus the host's immutable task binding.
/// Only the full native approval screen's fresh code can consume this offer.
pub struct NativeProjectWorkerOffer {
    inner: ProviderRoleOffer,
    stamp: WorkerContractStamp,
}

impl NativeProjectWorkerOffer {
    pub fn approval(&self) -> &ProviderRoleOffer {
        &self.inner
    }
}

/// One-use local Worker authorization. No model output can construct it.
pub struct NativeProjectWorkerConsent {
    inner: ApprovedRoleConsent,
    stamp: WorkerContractStamp,
}

struct SealedWorkerReply {
    text: String,
    usage: CallUsage,
    acceptance: NativeWorkerAcceptance,
}

/// Exact host revision and native session publication authority. Private even
/// within the route: neither JSON nor a fixture's model reply can issue it.
pub(super) struct NativeWorkerAcceptance {
    stamp: WorkerContractStamp,
    publication: NativeRolePublication,
}

impl NativeWorkerAcceptance {
    pub(super) fn accept(
        self,
        tree: &mut PrivateProjectWorktree,
        observation: crate::swarm::project_tree::ProjectObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
    ) -> Result<ProjectEditReceipt> {
        self.stamp.check_tree(tree)?;
        tree.accept_native_worker_edits(observation, edits, cancel, &self.publication)
    }
}

/// Sealed single-worker result with a settled token receipt.
///
/// Usable once, on the same approved private task and revision. It cannot create an
/// independent planner/reviewer route or a reviewed export artifact.
pub struct NativeProjectWorkerContractor {
    reply: Mutex<Option<SealedWorkerReply>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireWorkerReply {
    summary: String,
    handoff_note: Option<String>,
    edits: Vec<ProjectEdit>,
}

fn bounded_note(note: &str) -> bool {
    note.len() <= 4096
        && note
            .chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
}

impl NativeProjectWorkerContractor {
    /// Retain the exact already-settled one-shot baseline receipt even if
    /// a later private edit/check is rejected. No runner input can mint it.
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn settled_benchmark_usage(&self) -> Option<CallUsage> {
        self.reply.lock().ok()?.as_ref().map(|reply| reply.usage)
    }

    fn take_matching_reply(
        &self,
        run_id: &str,
        round: u32,
        task_id: &str,
        worker: Option<&str>,
    ) -> Result<Option<SealedWorkerReply>> {
        let mut slot = self
            .reply
            .lock()
            .map_err(|_| anyhow::anyhow!("native worker result unavailable"))?;
        let reply = if slot.as_ref().is_some_and(|reply| {
            reply
                .acceptance
                .stamp
                .matches_task(run_id, round, task_id, worker)
        }) {
            slot.take()
        } else {
            None
        };
        drop(slot);
        Ok(reply)
    }

    fn matches_private_task(
        &self,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
    ) -> Result<bool> {
        let slot = self
            .reply
            .lock()
            .map_err(|_| anyhow::anyhow!("native worker result unavailable"))?;
        let matching = slot.as_ref().is_some_and(|reply| {
            let stamp = &reply.acceptance.stamp;
            tree.owns_gate(&stamp.owner)
                && stamp.matches_task(
                    tree.run_id(),
                    input.round,
                    &input.task.id,
                    Some(&input.task.worker_name),
                )
        });
        drop(slot);
        Ok(matching)
    }

    /// Accept the one counted proposal on the host-owned private tree. This
    /// standalone step has the same typed proposal acceptance as the bounded
    /// orchestrator. It cannot write the original project or mark review done.
    pub async fn accept_private_proposal(
        &self,
        tree: &mut PrivateProjectWorktree,
        input: &WorkerInput,
        cancel: &CancellationToken,
    ) -> Result<(ProjectEditReceipt, WorkerOutput), StepError> {
        let matching = self
            .matches_private_task(tree, input)
            .map_err(state_error)?;
        if !matching {
            return Err(BackendError::Blocked(
                "native worker result unavailable for this original task or already consumed"
                    .into(),
            )
            .into());
        }
        let discard = |kind| {
            let used = self
                .discard_unaccepted_worker_usage(
                    tree.run_id(),
                    input.round,
                    &input.task.id,
                    Some(&input.task.worker_name),
                )
                .map_or_else(CallUsage::default, |receipt| receipt.usage);
            StepError::new(kind, used)
        };
        if cancel.is_cancelled() {
            return Err(discard(BackendError::Cancelled));
        }
        let (observation, request) = project_worker_admission(tree, input)
            .map_err(|error| discard(BackendError::Blocked(error.to_string())))?;
        let reply = self.propose(request, cancel).await?;
        let usage = reply.usage;
        let acceptance = reply
            .publication
            .context("native worker acceptance unavailable")
            .map_err(|error| with_usage(error, usage))?;
        let receipt = acceptance
            .accept(tree, observation, reply.edits, cancel)
            .map_err(|error| with_usage(error, usage))?;
        Ok((
            receipt,
            WorkerOutput {
                summary: reply.summary,
                handoff_note: reply.handoff_note,
                usage,
            },
        ))
    }
}

impl ProjectRoles for NativeProjectWorkerContractor {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a [PlannedCheck],
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Err(
                BackendError::Blocked("independent coordinator authority is not enrolled".into())
                    .into(),
            )
        })
    }

    fn propose<'a>(
        &'a self,
        input: ProjectWorkerRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>> {
        Box::pin(async move {
            let reply = self
                .take_matching_reply(
                    &input.run_id,
                    input.round,
                    &input.task.id,
                    Some(&input.task.worker_name),
                )
                .and_then(|reply| {
                    reply.context(
                        "native worker result unavailable for this task or already consumed",
                    )
                })
                .map_err(state_error)?;
            if cancel.is_cancelled() {
                return Err(StepError::new(BackendError::Cancelled, reply.usage));
            }
            reply
                .acceptance
                .stamp
                .check_request(&input)
                .map_err(|e| with_usage(e, reply.usage))?;
            let proposal: WireWorkerReply = serde_json::from_str(&reply.text)
                .map_err(|_| anyhow::anyhow!("worker returned malformed typed proposal"))
                .map_err(|e| with_usage(e, reply.usage))?;
            ensure_proposal(&proposal, input.owned.len())
                .map_err(|e| with_usage(e, reply.usage))?;
            Ok(ProjectWorkerReply {
                edits: proposal.edits,
                summary: proposal.summary,
                handoff_note: proposal.handoff_note,
                usage: reply.usage,
                publication: Some(reply.acceptance),
            })
        })
    }

    fn discard_unaccepted_worker_usage(
        &self,
        run_id: &str,
        round: u32,
        task_id: &str,
        worker: Option<&str>,
    ) -> Option<SettledWorkerUsage> {
        // Only the original assignee may consume an accepted proposal or
        // preflight receipt. The trusted coordinator can retire an orphaned
        // receipt for that task, attributed to the original assignee.
        self.take_matching_reply(run_id, round, task_id, worker)
            .ok()
            .flatten()
            .map(|reply| SettledWorkerUsage {
                worker_name: reply.acceptance.stamp.worker_name,
                usage: reply.usage,
                unconfirmed_charge: None,
            })
    }

    fn review<'a>(
        &'a self,
        _: IndependentReviewCall,
        _: ReviewInput,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>> {
        Box::pin(async {
            Err(BackendError::Blocked(
                "fresh independent reviewer authority is not enrolled".into(),
            )
            .into())
        })
    }
}

fn ensure_proposal(proposal: &WireWorkerReply, max_edits: usize) -> Result<()> {
    ensure!(
        !proposal.summary.trim().is_empty()
            && bounded_note(&proposal.summary)
            && proposal.handoff_note.as_deref().is_none_or(bounded_note)
            && proposal.edits.len() <= max_edits,
        "worker proposal exceeds the approved typed response bounds"
    );
    Ok(())
}

pub(super) fn ensure_project(
    host: &SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
) -> Result<Arc<ProjectGate>> {
    ensure!(
        !super::super::is_inside_swarm()
            && tree.current_for(conversation)
            && host
                .project_owner
                .as_ref()
                .is_some_and(|owner| tree.owned_by(owner)),
        "private project owner or idle native session changed"
    );
    Ok(Arc::clone(
        &host
            .project_owner
            .as_ref()
            .context("project owner unavailable")?
            .0,
    ))
}

struct WorkerInvocationStart {
    expires: Instant,
    stamp: WorkerContractStamp,
}

fn worker_start(
    host: &SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    consent: &NativeProjectWorkerConsent,
    cancel: &CancellationToken,
) -> Result<(), StepError> {
    ensure_project(host, conversation, tree).map_err(state_error)?;
    consent.stamp.check_tree(tree).map_err(state_error)?;
    if cancel.is_cancelled() {
        return Err(BackendError::Cancelled.into());
    }
    Ok(())
}

pub(super) struct PreparedWorkerInvocation {
    started: WorkerInvocationStart,
    dispatch: PreparedNativeInvocation,
    cancel: CancellationToken,
}

impl PreparedWorkerInvocation {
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

pub(super) async fn dispatch_owned_worker(
    prepared: PreparedWorkerInvocation,
    transport: NativeTransportSelection,
) -> Result<NativeProjectWorkerContractor, StepError> {
    let result =
        dispatch_prepared_native_invocation(prepared.dispatch, &prepared.cancel, transport)
            .await
            .map_err(state_error)?;
    seal_worker_reply(prepared.started, result, &prepared.cancel)
}

fn seal_worker_reply(
    started: WorkerInvocationStart,
    result: OwnedNativeRoleResult,
    cancel: &CancellationToken,
) -> Result<NativeProjectWorkerContractor, StepError> {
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
        .context("worker response has no individually settled generation receipt")
        .map_err(|e| with_usage(e, usage).with_unconfirmed_charge(pending))?;
    drop(
        started
            .stamp
            .lease
            .live()
            .map_err(|e| with_usage(e, usage))?,
    );
    let publication = publication
        .context("native worker result became stale before proposal acceptance")
        .map_err(|e| with_usage(e, usage))?;
    Ok(NativeProjectWorkerContractor {
        reply: Mutex::new(Some(SealedWorkerReply {
            text,
            usage,
            acceptance: NativeWorkerAcceptance {
                stamp: started.stamp,
                publication,
            },
        })),
    })
}

/// This intentionally narrower recipient cannot receive raw board text.
/// Silently omitting a user correction would let the scheduler mistake a
/// successful reply for a pass that actually included that instruction.
pub(super) fn ensure_worker_correction_delivery(
    request: &ProjectWorkerRequest,
    secondary: bool,
) -> Result<()> {
    ensure!(
        !secondary || !request.board_updates.iter().any(|entry| {
            entry.kind == crate::swarm::BoardEntryKind::UserCorrection
        }),
        "London Worker cannot receive queued user corrections under its restricted disclosure; correction not delivered, no new Worker request sent"
    );
    Ok(())
}

fn worker_directive(request: &ProjectWorkerRequest, secondary: bool) -> Result<String> {
    // Also guard standalone typed approval, outside the scheduler broker.
    ensure_worker_correction_delivery(request, secondary)?;
    let mut value = serde_json::json!({
        "kind": "private-project-worker-v1",
        "run_id": request.run_id,
        "revision": request.revision,
        "tree_sha256": request.tree_sha256,
        "request": request.request,
        "task": request.task,
        "round": request.round,
        "board_updates": request.board_updates,
        "repair_feedback": request.repair_feedback,
        "output_contract": "Return one JSON object with summary (string), handoff_note (string or null), and edits (array). Each edit has name, file_id, version, before_sha256, text (complete new string or explicit null), and optional executable (boolean). Edit owned_files only. Use observed IDs, versions and SHA256 values. Null deletion and changing executable mode require their respective explicit private-file permissions. No tools or other resources."
    });
    if secondary {
        // No implicit original user prompt, project-wide board feed, raw
        // review feedback, opaque run ID or whole-project digest crosses
        // providers. Keep the assigned task and selected files which the
        // terminal displays in full; a repair is an explicit new approval.
        let fields = value
            .as_object_mut()
            .expect("named native Worker directive");
        for key in [
            "request",
            "board_updates",
            "repair_feedback",
            "run_id",
            "tree_sha256",
        ] {
            fields.remove(key);
        }
        fields.insert(
            "repair_requested".into(),
            request.repair_feedback.is_some().into(),
        );
    }
    Ok(serde_json::to_string(&value)?)
}

/// Unlike the test-only London route, a separately approved official
/// Anthropic role can explicitly include the actual addressed instructions.
/// Never copy unrelated handoffs, raw review feedback or the primary prompt.
fn anthropic_worker_directive(request: &ProjectWorkerRequest) -> Result<String> {
    let corrections: Vec<_> = request
        .board_updates
        .iter()
        .filter(|entry| entry.kind == crate::swarm::BoardEntryKind::UserCorrection)
        .collect();
    ensure!(
        corrections.iter().all(|entry| {
            entry.author == "user"
                && entry.role == SwarmRole::Coordinator
                && entry
                    .target
                    .as_deref()
                    .is_none_or(|worker| worker == request.task.worker_name)
                && entry.task_id.is_none()
                && entry.detail.as_deref() == Some(entry.summary.as_str())
        }),
        "foreign Worker correction scope unverified; correction not delivered"
    );
    request
        .foreign_notes
        .require_actionable_repair(request.repair_feedback.is_some())?;
    let mut payload: serde_json::Value = serde_json::from_str(&worker_directive(request, false)?)?;
    let fields = payload
        .as_object_mut()
        .context("invalid typed Worker payload")?;
    for key in ["request", "repair_feedback", "run_id", "tree_sha256"] {
        fields.remove(key);
    }
    fields.insert("board_updates".into(), serde_json::to_value(corrections)?);
    fields.insert(
        "file_scoped_repair_evidence".into(),
        if request.repair_feedback.is_some() {
            serde_json::to_value(&request.foreign_notes.failures)?
        } else {
            serde_json::json!([])
        },
    );
    fields.insert(
        "file_scoped_handoffs".into(),
        serde_json::to_value(&request.foreign_notes.handoffs)?,
    );
    fields.insert(
        "repair_requested".into(),
        request.repair_feedback.is_some().into(),
    );
    Ok(serde_json::to_string(&payload)?)
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "separate typed native Worker approval and result contract"
)]
impl SwarmHostIntake {
    /// Bind one exact task and current native private revision to a separately
    /// approved counted Worker offer. The legacy context string is ignored:
    /// selected files are retrieved exclusively from the approved worktree.
    pub fn prepare_native_project_worker(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        input: &WorkerInput,
        settings: NativeProjectWorkerSettings,
    ) -> Result<NativeProjectWorkerOffer> {
        self.epoch = Arc::new(());
        ensure_project(self, conversation, tree)?;
        let (_, request) = project_worker_admission(tree, input)?;
        self.prepare_worker_request(conversation, tree, &request, settings, false)
    }

    /// A broker request is constructed only from the host's actual worker
    /// admission, not raw model text. Its declared read dependencies must
    /// still be identical when the native display is prepared.
    pub(super) fn prepare_worker_request(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: &ProjectWorkerRequest,
        settings: NativeProjectWorkerSettings,
        file_dependencies: bool,
    ) -> Result<NativeProjectWorkerOffer> {
        self.epoch = Arc::new(());
        let owner = ensure_project(self, conversation, tree)?;
        ensure!(
            request.run_id == tree.run_id() && !request.owned.is_empty(),
            "native worker requires the original project and owned paths"
        );
        let selected_files: Vec<_> = request
            .owned
            .iter()
            .chain(&request.context)
            .map(|file| file.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let snapshot = tree.capture_role_snapshot(&selected_files, !file_dependencies)?;
        ensure!(
            request
                .owned
                .iter()
                .chain(&request.context)
                .all(|file| snapshot.files.contains(file)),
            "worker selected dependency evidence changed before native approval"
        );
        if !file_dependencies {
            ensure!(
                request.revision == tree.revision() && request.tree_sha256 == tree.tree_sha256(),
                "whole-project Worker revision changed before native approval"
            );
        }
        let stamp = WorkerContractStamp {
            owner,
            run_id: request.run_id.clone(),
            lease: snapshot.lease,
            file_dependencies,
            request_sha256: request_digest(request, file_dependencies)?,
            round: request.round,
            task_id: request.task.id.clone(),
            worker_name: request.task.worker_name.clone(),
        };
        let secondary =
            crate::swarm::london_role::exact(&settings.provider_id, &settings.model_slug);
        let task =
            if crate::swarm::anthropic_role::exact(&settings.provider_id, &settings.model_slug) {
                anthropic_worker_directive(request)?
            } else {
                worker_directive(request, secondary)?
            };
        let provider_request = ProviderRoleRequest {
            role: SwarmRole::Worker,
            provider_id: settings.provider_id,
            model_slug: settings.model_slug,
            selected_files,
            task,
            total_token_limit: settings.total_token_limit,
            total_count_requests: settings.total_count_requests,
            total_generation_requests: settings.total_generation_requests,
            output_token_limit: settings.output_token_limit,
        };
        let inner = self.prepare_native_typed_worker_role(
            conversation,
            tree,
            provider_request,
            file_dependencies,
        )?;
        stamp.check_tree(tree)?;
        Ok(NativeProjectWorkerOffer { inner, stamp })
    }

    /// Consume the complete native offer's one-time direct approval. This
    /// consumes the existing provider approval; it cannot reset the budget.
    pub fn confirm_native_project_worker(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeProjectWorkerOffer,
        typed_code: &str,
        expires: Instant,
    ) -> Result<NativeProjectWorkerConsent> {
        self.confirm_worker_or_redisclose(conversation, tree, offer, typed_code, expires, false)?
            .continue_value()
            .context("provider budget changed before approval")
    }

    pub(super) fn confirm_worker_or_redisclose(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeProjectWorkerOffer,
        typed_code: &str,
        expires: Instant,
        may_redisclose: bool,
    ) -> Result<ControlFlow<NativeProjectWorkerOffer, NativeProjectWorkerConsent>> {
        if let Err(error) = offer.stamp.check_tree(tree) {
            self.epoch = Arc::new(());
            return Err(error);
        }
        Ok(
            match self.confirm_role_or_redisclose(
                conversation,
                tree,
                offer.inner,
                typed_code,
                expires,
                may_redisclose,
            )? {
                ControlFlow::Continue(inner) => ControlFlow::Continue(NativeProjectWorkerConsent {
                    inner,
                    stamp: offer.stamp,
                }),
                ControlFlow::Break(inner) => ControlFlow::Break(NativeProjectWorkerOffer {
                    inner,
                    stamp: offer.stamp,
                }),
            },
        )
    }

    /// Consume one complete native approval into an owned host dispatch.
    /// This returns before HTTP and does not retain a worktree/state borrow.
    pub(super) fn prepare_owned_worker_dispatch(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectWorkerConsent,
        cancel: &CancellationToken,
    ) -> Result<PreparedWorkerInvocation, StepError> {
        worker_start(self, conversation, tree, &consent, cancel)?;
        let started = WorkerInvocationStart {
            expires: consent.inner.expires_at(),
            stamp: consent.stamp,
        };
        let dispatch = self
            .prepare_owned_dispatch(conversation, tree, consent.inner, cancel)
            .map_err(state_error)?;
        Ok(PreparedWorkerInvocation {
            started,
            dispatch,
            cancel: cancel.clone(),
        })
    }

    /// Execute the one approved counted role through the fixed official
    /// native carrier. No complete project run or checker is enrolled.
    pub async fn execute_native_project_worker(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectWorkerConsent,
        cancel: &CancellationToken,
    ) -> Result<NativeProjectWorkerContractor, StepError> {
        let invocation = self.prepare_owned_worker_dispatch(conversation, tree, consent, cancel)?;
        dispatch_owned_worker(invocation, NativeTransportSelection::Official).await
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) async fn execute_native_project_worker_fixture(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: NativeProjectWorkerConsent,
        cancel: &CancellationToken,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) -> Result<NativeProjectWorkerContractor, StepError> {
        let invocation = self.prepare_owned_worker_dispatch(conversation, tree, consent, cancel)?;
        dispatch_owned_worker(invocation, NativeTransportSelection::Fixture(fixture)).await
    }
}

#[cfg(test)]
mod correction_disclosure_tests {
    use super::*;
    use crate::swarm::{BoardEntryKind, MessageBoard, NewBoardEntry};

    #[test]
    fn restricted_london_worker_refuses_only_user_corrections_never_sends_body() {
        let board = MessageBoard::new();
        let mut request = ProjectWorkerRequest {
            run_id: "synthetic local run".into(),
            revision: 1,
            tree_sha256: "synthetic local digest".into(),
            request: "PRIMARY_ONLY_199".into(),
            task: crate::swarm::PlannedTask {
                id: "repair".into(),
                worker_name: "worker".into(),
                title: "repair".into(),
                instructions: "repair bounded fixture".into(),
                owned_files: vec!["a.txt".into()],
                context_files: vec![],
            },
            round: 2,
            owned: vec![],
            context: vec![],
            board_updates: vec![],
            repair_feedback: Some("LOCAL_FEEDBACK_199".into()),
            foreign_notes: Default::default(),
        };
        let handoff = board.post(NewBoardEntry {
            round: 1,
            author: "other_worker".into(),
            role: SwarmRole::Worker,
            target: None,
            task_id: None,
            kind: BoardEntryKind::Handoff,
            summary: "LOCAL_HANDOFF_199".into(),
            detail: None,
        });
        request.board_updates.push(handoff);
        let ordinary = worker_directive(&request, true).unwrap();
        let exact: serde_json::Value = serde_json::from_str(&ordinary).unwrap();
        assert_eq!(exact["repair_requested"], true);
        assert!(exact.get("board_updates").is_none() && exact.get("repair_feedback").is_none());
        for secret in [
            "PRIMARY_ONLY_199",
            "LOCAL_FEEDBACK_199",
            "LOCAL_HANDOFF_199",
        ] {
            assert!(!ordinary.contains(secret));
        }
        for target in [Some("worker".into()), None] {
            request.board_updates.push(board.post_user_correction(
                1,
                target,
                "LOCAL_CORRECTION_199".into(),
            ));
            let local = worker_directive(&request, false).unwrap();
            assert!(local.contains("LOCAL_CORRECTION_199"));
            let blocked = worker_directive(&request, true).unwrap_err().to_string();
            assert!(
                blocked.contains("correction not delivered")
                    && !blocked.contains("LOCAL_CORRECTION_199")
            );
            request.board_updates.pop();
        }
    }

    #[test]
    fn official_anthropic_directive_contains_only_explicit_relevant_corrections() {
        let board = MessageBoard::new();
        let task = crate::swarm::PlannedTask {
            id: "task".into(),
            worker_name: "worker".into(),
            title: "scoped task".into(),
            instructions: "edit selected fixture".into(),
            context_files: vec![],
            owned_files: vec!["a.txt".into()],
        };
        let mut request = ProjectWorkerRequest {
            run_id: "PRIVATE_RUN_199".into(),
            revision: 1,
            tree_sha256: "PRIVATE_TREE_199".into(),
            request: "PRIVATE_PROMPT_199".into(),
            task,
            round: 2,
            owned: vec![],
            context: vec![],
            board_updates: vec![],
            repair_feedback: Some("PRIVATE_REVIEW_199".into()),
            foreign_notes: Default::default(),
        };
        request.board_updates.push(board.post(NewBoardEntry {
            round: 1,
            author: "other".into(),
            role: SwarmRole::Worker,
            target: None,
            task_id: None,
            kind: BoardEntryKind::Handoff,
            summary: "PRIVATE_HANDOFF_199".into(),
            detail: None,
        }));
        let first = board.post_user_correction(1, Some("worker".into()), "explicit target".into());
        let broadcast = board.post_user_correction(1, None, "explicit broadcast".into());
        request
            .board_updates
            .extend([first.clone(), broadcast.clone()]);
        assert!(anthropic_worker_directive(&request)
            .unwrap_err()
            .to_string()
            .contains("cannot be scoped"));
        request.repair_feedback = None;
        let body = anthropic_worker_directive(&request).unwrap();
        assert!(!body.contains("PRIVATE_"));
        let wire: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            wire["board_updates"],
            serde_json::to_value([first, broadcast]).unwrap()
        );
        assert_eq!(wire["task"]["worker_name"], "worker");
        assert_eq!(wire["repair_requested"], false);
        request.board_updates.push(board.post_user_correction(
            1,
            Some("other".into()),
            "private wrong target".into(),
        ));
        let error = anthropic_worker_directive(&request)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private wrong target"));
        assert!(error.contains("correction not delivered"));
    }
}
