//! Trusted outer host decision-channel actor. Only exact scheduler-issued
//! Coordinator/Reviewer requests can be offered. No worker may impersonate
//! a reviewer or turn a plan/check description into authority.

use super::super::provider_admission::NativeTransportSelection;
use super::{
    native_broker_lifecycle::{observe_role_join, BrokerLifecycle, NativeRoleCompletion},
    native_decision_contract::{
        dispatch_owned_decision, NativeReviewDisclosureRequest, PreparedDecisionInvocation,
    },
    review_fingerprint, state_error, with_usage, workspace_diff, BackendError, ExecutionState,
    IndependentReviewCall, IndependentReviewReply, PlanOutput, PlannedCheck, ReviewInput,
    ReviewOutput, RoleAdmissionHost, StepError,
};
use crate::session::client::Conversation;
use crate::swarm::{
    NativeProjectDecisionOffer, NativeProjectDecisionResult, NativeProjectDecisionSettings,
    SwarmHostIntake, SwarmRole,
};
use anyhow::{ensure, Context, Result};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(super) enum DecisionBrokerKind {
    Coordinator {
        request: String,
        scope: Vec<String>,
        checks: Vec<PlannedCheck>,
    },
    Reviewer {
        call: IndependentReviewCall,
        input: ReviewInput,
    },
}

impl DecisionBrokerKind {
    fn role(&self) -> SwarmRole {
        match self {
            Self::Coordinator { .. } => SwarmRole::Coordinator,
            Self::Reviewer { .. } => SwarmRole::Reviewer,
        }
    }
}

pub(super) enum DecisionBrokerReply {
    Plan(PlanOutput),
    Review(IndependentReviewReply),
}

pub(super) async fn submit_decision(
    sender: &mpsc::Sender<NativeDecisionBrokerRequest>,
    kind: DecisionBrokerKind,
    host: RoleAdmissionHost,
    cancel: &CancellationToken,
) -> Result<DecisionBrokerReply, StepError> {
    let lifecycle = Arc::new(BrokerLifecycle::new());
    let operation = cancel.child_token();
    let on_drop = operation.clone().drop_guard();
    let owner = host.owner.revocation().clone();
    let session = host.session_revocation().map_err(state_error)?;
    let (reply, received) = oneshot::channel();
    let pending = NativeDecisionBrokerRequest {
        host,
        kind: Some(kind),
        cancel: operation.clone(),
        lifecycle: Arc::clone(&lifecycle),
        reply,
    };
    lifecycle
        .send(sender, pending, cancel, &owner, &session)
        .await?;
    let result = lifecycle
        .receive(received, cancel, &owner, &session, &operation)
        .await;
    if result.is_ok() {
        let _ = on_drop.disarm();
    }
    result
}

/// One host-issued decision request, never raw role authority.
pub struct NativeDecisionBrokerRequest {
    host: RoleAdmissionHost,
    kind: Option<DecisionBrokerKind>,
    cancel: CancellationToken,
    lifecycle: Arc<BrokerLifecycle>,
    reply: oneshot::Sender<Result<DecisionBrokerReply, StepError>>,
}

impl NativeDecisionBrokerRequest {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.lifecycle.approval_watch(&self.cancel, None)
    }

    pub(super) fn current_pending(&self) -> bool {
        self.lifecycle.queued() && !self.cancel.is_cancelled() && !self.reply.is_closed()
    }

    #[must_use]
    pub fn role(&self) -> SwarmRole {
        self.kind
            .as_ref()
            .expect("one owned native decision")
            .role()
    }

    fn finish(self, result: Result<DecisionBrokerReply, StepError>) {
        let _ = self.reply.send(result);
    }

    pub fn reject(self) {
        self.cancel.cancel();
        self.finish(Err(BackendError::Cancelled.into()));
    }

    /// Build the immutable native role offer under a short synchronous
    /// state borrow. Coordinator context is explicitly selected by the
    /// outer host; Reviewer uses only its exact diff and check disclosure.
    pub fn prepare(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        selected_coordinator_context: Vec<String>,
        settings: NativeProjectDecisionSettings,
    ) -> Result<NativeDecisionBrokerOffer, StepError> {
        if !self.current_pending() {
            self.reject();
            return Err(BackendError::Cancelled.into());
        }
        let settings = match self.host.clamp_settings(settings) {
            Ok(settings) => settings,
            Err(error) => {
                let step = state_error(error);
                self.finish(Err(step.clone()));
                return Err(step);
            }
        };
        let assignment = &self.host.assignment;
        if assignment.role != self.role()
            || assignment.provider_id != settings.provider_id
            || assignment.model_slug != settings.model_slug
            || assignment.effort.is_some()
            || assignment.cross_provider
        {
            let step=StepError::from(BackendError::Blocked("counted decision must match the original role model and profile; unverified effort or cross-provider fallback refused".into()));
            self.finish(Err(step.clone()));
            return Err(step);
        }
        let offer=self.host.with_state(|state|{
            let tree=state.tree()?;
            match self.kind.as_ref().context("native decision request unavailable")? {
                DecisionBrokerKind::Coordinator{request,scope,checks}=>{
                    ensure!(tree.selected_files().eq(scope.iter().map(String::as_str)),
                        "native Coordinator selection changed");
                    host.prepare_native_project_coordinator(conversation,tree,request,checks,selected_coordinator_context,settings)
                }
                DecisionBrokerKind::Reviewer{call,input}=>{
                    ensure!(selected_coordinator_context.is_empty(),"independent Reviewer cannot add unsolicited file context");
                    let disclosure=state_reviewer_evidence(state,call,input)?;
                    let offer=host.prepare_native_reviewer_disclosure(conversation,tree,NativeReviewDisclosureRequest{
                        round:input.round,request:&input.request,checked:&disclosure,user_corrections:&input.user_corrections,
                    },settings)?;
                    ensure!(offer.reviewer_evidence_sha256()==Some(call.evidence_sha256.as_str()),
                        "native reviewer approval evidence does not match the scheduler's fresh ticket");
                    Ok(offer)
                }
            }
        });
        match offer {
            Ok(offer) => {
                let approval = offer.approval();
                let balance = approval.run_balance();
                if balance.remaining_tokens < approval.output_cap()
                    || balance.remaining_counts == 0
                    || balance.remaining_generations == 0
                {
                    let step=StepError::from(BackendError::Blocked("remaining counted run allowance cannot reserve this decision; no provider request sent".into()));
                    self.finish(Err(step.clone()));
                    return Err(step);
                }
                Ok(NativeDecisionBrokerOffer {
                    pending: self,
                    offer,
                })
            }
            Err(error) => {
                let error = state_error(error);
                self.finish(Err(error.clone()));
                Err(error)
            }
        }
    }
}

// A reviewer receives actual host-derived current check records, never a
// fabricated verifier result, previous worker transcript or older revision.
fn state_reviewer_evidence(
    state: &ExecutionState,
    call: &IndependentReviewCall,
    input: &ReviewInput,
) -> Result<crate::swarm::project_tree::ProjectCheckDisclosure> {
    let tree = state.tree()?;
    let fresh = tree.review_input()?;
    let exact = workspace_diff(&fresh);
    ensure!(
        call.round == input.round
            && exact.diff_hash == input.diff.diff_hash
            && exact.changed_files == input.diff.changed_files
            && exact.unified_diff == input.diff.unified_diff,
        "reviewer private diff changed before exact disclosure"
    );
    let evidence = tree.reviewer_disclosure(&state.checked.iter().collect::<Vec<_>>())?;
    ensure!(
        evidence.checks() == input.checks
            && review_fingerprint(&fresh, input, &call.reviewer)? == call.evidence_sha256,
        "reviewer verification evidence crossed the scheduler's fresh ticket"
    );
    Ok(evidence)
}

/// Exact native decision offer. Display all fields and use direct current
/// confirmation; no approval may be inferred from model output.
pub struct NativeDecisionBrokerOffer {
    pending: NativeDecisionBrokerRequest,
    offer: NativeProjectDecisionOffer,
}

impl NativeDecisionBrokerOffer {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.pending.lifecycle.approval_watch(
            &self.pending.cancel,
            Some(self.offer.approval().expires_at()),
        )
    }

    #[must_use]
    pub fn approval(&self) -> &NativeProjectDecisionOffer {
        &self.offer
    }

    pub fn reject(self) {
        self.pending.reject();
    }

    pub fn confirm(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        typed_code: &str,
        expires: Instant,
    ) -> Result<NativeDecisionBrokerDispatch, StepError> {
        let expires = expires.min(self.approval_watch().expires_at());
        let Self { pending, offer } = self;
        if !pending.current_pending() {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        let prepared = pending.host.with_tree(|tree| {
            let consent = host.confirm_native_project_decision(
                conversation,
                tree,
                offer,
                typed_code,
                expires,
            )?;
            host.prepare_owned_decision_dispatch(conversation, tree, consent, &pending.cancel)
                .map_err(|error| anyhow::anyhow!("{}", error.kind))
        });
        let invocation = match prepared {
            Ok(invocation) => invocation,
            Err(error) => {
                let error = state_error(error);
                pending.finish(Err(error.clone()));
                return Err(error);
            }
        };
        if !pending.lifecycle.confirm(invocation.expires_at()) {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        Ok(NativeDecisionBrokerDispatch {
            pending,
            invocation,
        })
    }
}

/// One indivisibly confirmed host decision dispatch; dropping or expiry
/// before execution cannot leave an authorized orphan request.
pub struct NativeDecisionBrokerDispatch {
    pending: NativeDecisionBrokerRequest,
    invocation: PreparedDecisionInvocation,
}

impl NativeDecisionBrokerDispatch {
    async fn execute_with(self, transport: NativeTransportSelection) {
        let Self {
            mut pending,
            invocation,
        } = self;
        if !pending
            .lifecycle
            .begin_dispatch(&pending.cancel, pending.reply.is_closed())
        {
            pending.reject();
            return;
        }
        let accounting = invocation.accounting();
        let Some(kind) = pending.kind.take() else {
            pending.finish(Err(BackendError::Blocked(
                "native decision missing original scheduler scope".into(),
            )
            .into()));
            return;
        };
        let host = pending.host.clone();
        let cancel = pending.cancel.clone();
        let joined = tokio::spawn(async move {
            match dispatch_owned_decision(invocation, transport).await {
                Ok(result) => accept_decision(&host, kind, result, &cancel),
                Err(error) => Err(error),
            }
        })
        .await;
        pending.finish(observe_role_join(joined, &accounting));
    }

    pub fn start(self) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(
            cancel,
            self.execute_with(NativeTransportSelection::Official),
        )
    }

    pub async fn execute(self, _: &Conversation) {
        let _ = self.start().wait().await;
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn start_fixture(
        self,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(
            cancel,
            self.execute_with(NativeTransportSelection::Fixture(fixture)),
        )
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) async fn execute_fixture(
        self,
        _: &Conversation,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) {
        let _ = self.start_fixture(fixture).wait().await;
    }
}

fn accept_decision(
    host: &RoleAdmissionHost,
    kind: DecisionBrokerKind,
    result: NativeProjectDecisionResult,
    cancel: &CancellationToken,
) -> Result<DecisionBrokerReply, StepError> {
    let usage = result.settled_usage();
    host.with_state(|state| {
        let tree = state.tree()?;
        match kind {
            DecisionBrokerKind::Coordinator { .. } => Ok(result
                .accept_plan(tree, cancel)
                .map(DecisionBrokerReply::Plan)),
            DecisionBrokerKind::Reviewer { call, input } => {
                let evidence = state_reviewer_evidence(state, &call, &input)?;
                let analysis = result.accept_review_disclosure(tree, &evidence, cancel);
                Ok(analysis
                    .map(|analysis| IndependentReviewReply {
                        call,
                        output: ReviewOutput {
                            verdict: analysis.verdict,
                            usage: analysis.usage,
                        },
                    })
                    .map(DecisionBrokerReply::Review))
            }
        }
    })
    .map_err(|error| with_usage(error, usage))?
}
