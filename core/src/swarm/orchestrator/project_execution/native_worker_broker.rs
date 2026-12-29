//! Bounded host-side role channels for a scheduler's already admitted requests.
//! No model or worker can create native consent. The outer frontend owns
//! request intake, exact display, direct challenge and the one-use reply.
//! Complete native route registration is still blocked by real checking
//! and role lifecycle enrollment.

use super::super::provider_admission::NativeTransportSelection;
use super::native_broker_lifecycle::{observe_role_join, BrokerLifecycle, NativeRoleCompletion};
use super::native_decision_broker::{
    submit_decision, DecisionBrokerKind, DecisionBrokerReply, NativeDecisionBrokerRequest,
};
use super::{
    native_worker_contract::{
        dispatch_owned_worker, ensure_worker_correction_delivery, PreparedWorkerInvocation,
    },
    state_error, BackendError, BoxFuture, CallUsage, IndependentReviewCall, IndependentReviewReply,
    PlanOutput, PlannedCheck, ProjectRoles, ProjectWorkerReply, ProjectWorkerRequest, ReviewInput,
    RoleAdmissionHost, SettledWorkerUsage, StepError,
};
use crate::session::client::Conversation;
use crate::swarm::{NativeProjectWorkerOffer, NativeProjectWorkerSettings, SwarmHostIntake};
use anyhow::{ensure, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_BROKER_TASKS: usize = 4096;
// Only an unspent, exact Worker disclosure may be replaced, never a dispatch.
const MAX_BALANCE_REDISCLOSURES: u8 = 4;
type TaskKey = (String, u32, String);
type WorkerKey = (String, u32, String, String);

#[derive(Default)]
struct BrokerLedger {
    tasks: BTreeSet<TaskKey>,
    settled: BTreeMap<WorkerKey, SettledWorkerUsage>,
}

struct NativeWorkerBroker {
    requests: mpsc::Sender<NativeWorkerBrokerRequest>,
    decisions: mpsc::Sender<NativeDecisionBrokerRequest>,
    ledger: Arc<Mutex<BrokerLedger>>,
}

/// Opaque route registration.
///
/// Creating an empty local channel grants no project or provider authority. There is deliberately no full production
/// AuthorizedProjectRoute issuer until the native checker is enrolled.
pub struct NativeWorkerBrokerRegistration {
    roles: Arc<NativeWorkerBroker>,
}

impl NativeWorkerBrokerRegistration {
    pub(super) fn builtin_project_route(self) -> Arc<dyn ProjectRoles> {
        self.roles
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_route(self) -> Arc<dyn ProjectRoles> {
        self.roles
    }

    /// Number of task identities reserved by this local broker, not proof
    /// of a provider attempt or verified patch.
    #[must_use]
    pub fn reserved_tasks(&self) -> usize {
        self.roles
            .ledger
            .lock()
            .map_or(0, |ledger| ledger.tasks.len())
    }
}

/// Outer trusted frontend endpoint. It cannot manufacture scheduler tasks.
pub struct NativeWorkerBrokerHost {
    requests: mpsc::Receiver<NativeWorkerBrokerRequest>,
    decisions: mpsc::Receiver<NativeDecisionBrokerRequest>,
}

/// A host request for one exact native role; the trusted frontend must
/// render its one-use confirmation. This enum grants no automatic approval.
pub enum NativeProjectBrokerRequest {
    Worker(NativeWorkerBrokerRequest),
    Decision(NativeDecisionBrokerRequest),
}

/// Create a bounded local broker pair. The registration alone cannot start
/// a project and has no authority to show approval or make a network call.
pub fn native_worker_broker(
    capacity: usize,
) -> Result<(NativeWorkerBrokerRegistration, NativeWorkerBrokerHost)> {
    ensure!(
        (1..=32).contains(&capacity),
        "invalid native Worker broker capacity"
    );
    let (sender, receiver) = mpsc::channel(capacity);
    let (decision_sender, decision_receiver) = mpsc::channel(capacity);
    let ledger = Arc::new(Mutex::new(BrokerLedger::default()));
    Ok((
        NativeWorkerBrokerRegistration {
            roles: Arc::new(NativeWorkerBroker {
                requests: sender,
                decisions: decision_sender,
                ledger,
            }),
        },
        NativeWorkerBrokerHost {
            requests: receiver,
            decisions: decision_receiver,
        },
    ))
}

impl NativeWorkerBrokerHost {
    /// Receive actual scheduler role requests. The caller is the outer
    /// trusted host, not a model or recursive swarm execution.
    pub async fn next_role(&mut self) -> Option<NativeProjectBrokerRequest> {
        loop {
            tokio::select! {
                req=self.requests.recv(),if !self.requests.is_closed() || !self.requests.is_empty()=>{
                    if let Some(req)=req {if req.current_pending(){return Some(NativeProjectBrokerRequest::Worker(req));}}
                }
                req=self.decisions.recv(),if !self.decisions.is_closed() || !self.decisions.is_empty()=>{
                    if let Some(req)=req {if req.current_pending(){return Some(NativeProjectBrokerRequest::Decision(req));}}
                }
                else=>return None,
            }
        }
    }

    /// The outer frontend decides when it is appropriate to show consent.
    /// Cancelled or retired queued work cannot become an executable request.
    pub async fn next(&mut self) -> Option<NativeWorkerBrokerRequest> {
        while let Some(request) = self.requests.recv().await {
            if request.current_pending() {
                return Some(request);
            }
        }
        None
    }
}

fn task_key(request: &ProjectWorkerRequest) -> TaskKey {
    (
        request.run_id.clone(),
        request.round,
        request.task.id.clone(),
    )
}
fn worker_key(request: &ProjectWorkerRequest) -> WorkerKey {
    (
        request.run_id.clone(),
        request.round,
        request.task.id.clone(),
        request.task.worker_name.clone(),
    )
}

impl NativeWorkerBroker {
    fn reserve_task(&self, key: TaskKey) -> Result<()> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow::anyhow!("native Worker broker ledger unavailable"))?;
        ensure!(
            ledger.tasks.len() < MAX_BROKER_TASKS,
            "native Worker broker task limit reached"
        );
        ensure!(
            ledger.tasks.insert(key),
            "this native Worker task/round is already reserved"
        );
        drop(ledger);
        Ok(())
    }
}

impl ProjectRoles for NativeWorkerBroker {
    fn plan<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a [PlannedCheck],
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async {
            Err(BackendError::Blocked("native Coordinator broker not enrolled".into()).into())
        })
    }

    fn plan_admitted<'a>(
        &'a self,
        request: &'a str,
        scope: &'a [String],
        checks: &'a [PlannedCheck],
        host: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            let result = submit_decision(
                &self.decisions,
                DecisionBrokerKind::Coordinator {
                    request: request.to_owned(),
                    scope: scope.to_vec(),
                    checks: checks.to_vec(),
                },
                host,
                cancel,
            )
            .await?;
            match result {
                DecisionBrokerReply::Plan(plan) => Ok(plan),
                DecisionBrokerReply::Review(_) => {
                    Err(BackendError::Blocked("wrong native decision role reply".into()).into())
                }
            }
        })
    }

    fn propose<'a>(
        &'a self,
        _: ProjectWorkerRequest,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>> {
        Box::pin(async {
            Err(BackendError::Blocked(
                "native Worker requires a host-owned admitted dependency scope".into(),
            )
            .into())
        })
    }

    fn propose_admitted<'a>(
        &'a self,
        input: ProjectWorkerRequest,
        host: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>> {
        Box::pin(async move {
            // Fail before reserving or asking the frontend to display a new
            // foreign role approval. Do not let local board inclusion stand
            // in for an instruction this recipient is forbidden to receive.
            let secondary = crate::swarm::london_role::exact(
                &host.assignment.provider_id,
                &host.assignment.model_slug,
            );
            ensure_worker_correction_delivery(&input, secondary).map_err(state_error)?;
            if crate::swarm::anthropic_role::exact(
                &host.assignment.provider_id,
                &host.assignment.model_slug,
            ) {
                let reserve = crate::swarm::anthropic_role::required_reservation(
                    host.scheduler_token_ceiling,
                );
                let balance = host
                    .owner
                    .existing_provider_balance()
                    .map_err(state_error)?;
                if balance.remaining_tokens < reserve
                    || balance.remaining_generations == 0
                    || balance.frozen
                {
                    return Err(BackendError::Blocked("remaining shared allowance cannot reserve the full Anthropic input window and output cap; no Worker request sent".into()).into());
                }
            }
            self.reserve_task(task_key(&input)).map_err(state_error)?;
            let lifecycle = Arc::new(BrokerLifecycle::new());
            let operation = cancel.child_token();
            let on_drop = operation.clone().drop_guard();
            let owner = host.owner.revocation().clone();
            let session = host.session_revocation().map_err(state_error)?;
            let (reply, received) = oneshot::channel();
            let pending = NativeWorkerBrokerRequest {
                host,
                input,
                cancel: operation.clone(),
                lifecycle: Arc::clone(&lifecycle),
                reply,
                ledger: Arc::clone(&self.ledger),
            };
            lifecycle
                .send(&self.requests, pending, cancel, &owner, &session)
                .await?;
            let result = lifecycle
                .receive(received, cancel, &owner, &session, &operation)
                .await;
            if result.is_ok() {
                // The accepted proposal now owns its publication stamp.
                // Cancellation on a retired/dropped receiver remains active
                // until that actual result handoff succeeds.
                let _ = on_drop.disarm();
            }
            result
        })
    }

    fn discard_unaccepted_worker_usage(
        &self,
        run: &str,
        round: u32,
        task: &str,
        worker: Option<&str>,
    ) -> Option<SettledWorkerUsage> {
        // This broker settles only after an admitted actor invocation,
        // never before a worker's initial preflight. Only the coordinator
        // fold (no worker claimant) may consume its authoritative record.
        if worker.is_some() {
            return None;
        }
        let mut ledger = self.ledger.lock().ok()?;
        let key = ledger
            .settled
            .keys()
            .find(|(r, n, t, w)| {
                r == run && *n == round && t == task && worker.is_none_or(|worker| w == worker)
            })?
            .clone();
        let receipt = ledger.settled.remove(&key);
        drop(ledger);
        receipt
    }

    fn review<'a>(
        &'a self,
        _: IndependentReviewCall,
        _: ReviewInput,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>> {
        Box::pin(async {
            Err(BackendError::Blocked("native Reviewer broker not enrolled".into()).into())
        })
    }
    fn review_admitted<'a>(
        &'a self,
        call: IndependentReviewCall,
        input: ReviewInput,
        host: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>> {
        Box::pin(async move {
            let result = submit_decision(
                &self.decisions,
                DecisionBrokerKind::Reviewer { call, input },
                host,
                cancel,
            )
            .await?;
            match result {
                DecisionBrokerReply::Review(review) => Ok(review),
                DecisionBrokerReply::Plan(_) => {
                    Err(BackendError::Blocked("wrong native decision role reply".into()).into())
                }
            }
        })
    }
}

/// A unique host-admitted request, with no exposed file path capability.
/// Its exact task/owned/context evidence came from ProjectExecution.
pub struct NativeWorkerBrokerRequest {
    host: RoleAdmissionHost,
    input: ProjectWorkerRequest,
    cancel: CancellationToken,
    lifecycle: Arc<BrokerLifecycle>,
    reply: oneshot::Sender<Result<ProjectWorkerReply, StepError>>,
    ledger: Arc<Mutex<BrokerLedger>>,
}

impl NativeWorkerBrokerRequest {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.lifecycle.approval_watch(&self.cancel, None)
    }

    fn current_pending(&self) -> bool {
        self.lifecycle.queued() && !self.cancel.is_cancelled() && !self.reply.is_closed()
    }

    /// Display metadata for an outer host, not a permission or model prompt.
    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.input.task.id
    }
    #[must_use]
    pub fn worker_name(&self) -> &str {
        &self.input.task.worker_name
    }

    fn finish(self, result: Result<ProjectWorkerReply, StepError>) {
        let usage = result
            .as_ref()
            .map_or_else(|error| error.usage, |reply| reply.usage);
        let unconfirmed_charge = result
            .as_ref()
            .err()
            .and_then(StepError::unconfirmed_charge);
        if usage != CallUsage::default() || unconfirmed_charge.is_some() {
            if let Ok(mut ledger) = self.ledger.lock() {
                // One host task/round is reserved exactly once. Keep the
                // original assignee's settled usage until coordinator fold.
                ledger
                    .settled
                    .entry(worker_key(&self.input))
                    .or_insert_with(|| SettledWorkerUsage {
                        worker_name: self.input.task.worker_name.clone(),
                        usage,
                        unconfirmed_charge,
                    });
            }
        }
        let _ = self.reply.send(result);
    }

    /// Synchronous host admission: the state guard exists only while the
    /// private snapshot is revalidated and the exact native offer is built.
    /// The result owns all display data; no guard crosses user input.
    pub fn prepare(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        settings: NativeProjectWorkerSettings,
    ) -> Result<NativeWorkerBrokerOffer, StepError> {
        if !self.current_pending() {
            self.finish(Err(BackendError::Cancelled.into()));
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
        if assignment.provider_id != settings.provider_id
            || assignment.model_slug != settings.model_slug
            || assignment.effort.is_some()
            || (assignment.cross_provider
                && !(crate::swarm::london_role::exact(
                    &assignment.provider_id,
                    &assignment.model_slug,
                ) && host.london_worker.is_some()
                    || crate::swarm::anthropic_role::exact(
                        &assignment.provider_id,
                        &assignment.model_slug,
                    ) && host.anthropic_worker.is_some()))
        {
            let step=StepError::from(BackendError::Blocked(
                "counted Worker approval must match the original role profile/model; unverified effort or cross-provider fallback is not supported".into()));
            self.finish(Err(step.clone()));
            return Err(step);
        }
        let offer = self.host.with_tree(|tree| {
            host.prepare_worker_request(conversation, tree, &self.input, settings, true)
        });
        match offer {
            Ok(offer) => {
                let approval = offer.approval();
                let balance = approval.run_balance();
                if balance.remaining_tokens < approval.required_token_reservation()
                    || (!approval.is_anthropic_worker() && balance.remaining_counts == 0)
                    || balance.remaining_generations == 0
                {
                    let step=StepError::from(BackendError::Blocked("remaining counted run allowance cannot reserve this Worker; no provider request sent".into()));
                    self.finish(Err(step.clone()));
                    return Err(step);
                }
                Ok(NativeWorkerBrokerOffer {
                    pending: self,
                    offer,
                    redisclosures_left: MAX_BALANCE_REDISCLOSURES,
                })
            }
            Err(error) => {
                let step = state_error(error);
                self.finish(Err(step.clone()));
                Err(step)
            }
        }
    }

    /// Explicit refusal/cancellation never calls a provider.
    pub fn reject(self) {
        self.cancel.cancel();
        self.finish(Err(BackendError::Cancelled.into()));
    }
}

/// Exact one-use native approval for this broker task and file dependencies.
pub struct NativeWorkerBrokerOffer {
    pending: NativeWorkerBrokerRequest,
    offer: NativeProjectWorkerOffer,
    redisclosures_left: u8,
}

impl NativeWorkerBrokerOffer {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.pending.lifecycle.approval_watch(
            &self.pending.cancel,
            Some(self.offer.approval().expires_at()),
        )
    }

    #[must_use]
    pub fn approval(&self) -> &NativeProjectWorkerOffer {
        &self.offer
    }

    /// The outer trusted frontend calls this only after complete native
    /// display and current direct challenge. State is borrowed synchronously
    /// for consent consumption; the returned dispatch owns its lease.
    pub fn confirm(
        mut self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        typed_code: &str,
        expires: Instant,
    ) -> Result<NativeWorkerBrokerDispatch, StepError> {
        self.redisclosures_left = 0;
        self.confirm_or_redisclose(host, conversation, typed_code, expires)?
            .continue_value()
            .ok_or_else(|| BackendError::Blocked("Worker approval not confirmed".into()).into())
    }

    /// A changed shared balance may return a completely new native challenge,
    /// but only before any dispatch for this request exists. Never retry an
    /// invocation. All other invalidations terminate the original request.
    pub fn confirm_or_redisclose(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        typed_code: &str,
        expires: Instant,
    ) -> Result<ControlFlow<Box<Self>, NativeWorkerBrokerDispatch>, StepError> {
        let expires = expires.min(self.approval_watch().expires_at());
        let Self {
            pending,
            offer,
            redisclosures_left,
        } = self;
        if !pending.current_pending() {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        let prepared = pending.host.with_tree(|tree| {
            match host.confirm_worker_or_redisclose(
                conversation,
                tree,
                offer,
                typed_code,
                expires,
                redisclosures_left > 0,
            )? {
                ControlFlow::Continue(consent) => host
                    .prepare_owned_worker_dispatch(conversation, tree, consent, &pending.cancel)
                    .map(ControlFlow::Continue)
                    .map_err(|error| anyhow::anyhow!("{}", error.kind)),
                ControlFlow::Break(fresh) => Ok(ControlFlow::Break(fresh)),
            }
        });
        let invocation = match prepared {
            Ok(ControlFlow::Continue(invocation)) => invocation,
            Ok(ControlFlow::Break(offer)) => {
                return Ok(ControlFlow::Break(Box::new(Self {
                    pending,
                    offer,
                    redisclosures_left: redisclosures_left - 1,
                })))
            }
            Err(error) => {
                let step = state_error(error);
                pending.finish(Err(step.clone()));
                return Err(step);
            }
        };
        if !pending.lifecycle.confirm(invocation.expires_at()) {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        Ok(ControlFlow::Continue(NativeWorkerBrokerDispatch {
            pending,
            invocation,
        }))
    }

    pub fn reject(self) {
        self.pending.reject();
    }
}

/// Owned one-use network invocation, with the host-issued file-version lease
/// and native cancellation. No worktree/state/host guard crosses HTTP.
pub struct NativeWorkerBrokerDispatch {
    pending: NativeWorkerBrokerRequest,
    invocation: PreparedWorkerInvocation,
}

impl NativeWorkerBrokerDispatch {
    async fn execute_with(self, transport: NativeTransportSelection) {
        let Self {
            pending,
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
        let input = pending.input.clone();
        let cancel = pending.cancel.clone();
        let joined = tokio::spawn(async move {
            match dispatch_owned_worker(invocation, transport).await {
                Ok(contractor) => contractor.propose(input, &cancel).await,
                Err(error) => Err(error),
            }
        })
        .await;
        pending.finish(observe_role_join(joined, &accounting));
    }

    /// The actual join handle remains inside the host supervisor. UI code
    /// receives only a completion listener and cooperative cancellation.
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
    pub(in crate::swarm) fn is_london_worker(&self) -> bool {
        crate::swarm::london_role::exact(
            &self.pending.host.assignment.provider_id,
            &self.pending.host.assignment.model_slug,
        )
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn start_london_fixture(self) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(
            cancel,
            self.execute_with(NativeTransportSelection::LondonFixture),
        )
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn is_anthropic_worker(&self) -> bool {
        crate::swarm::anthropic_role::exact(
            &self.pending.host.assignment.provider_id,
            &self.pending.host.assignment.model_slug,
        )
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn start_anthropic_fixture(
        self,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(
            cancel,
            self.execute_with(NativeTransportSelection::AnthropicFixture(fixture)),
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
