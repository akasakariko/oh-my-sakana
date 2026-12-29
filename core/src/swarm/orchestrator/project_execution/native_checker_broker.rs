//! Owned, bounded checker requests for the trusted native frontend only.
//! No model-proposed command becomes an executable. The release intentionally
//! refuses arbitrary native executables. Only explicitly enrolled recipes
//! can yield production evidence; typed fixtures cannot stand in for them.

use super::native_broker_lifecycle::BrokerLifecycle;
#[cfg(all(test, target_os = "linux"))]
use super::{checker_join_error, ApprovedCheckRunner, SingleCheck};
use super::{
    checker_state_error, native_broker_lifecycle::NativeRoleCompletion, state_error, BackendError,
    BoxFuture, CheckAdmissionHost, CompletedProjectCheck, PlannedCheck, ProjectCheckExecutor,
    ProjectCheckJob, StepError,
};
use crate::session::client::Conversation;
#[cfg(all(test, target_os = "linux"))]
use crate::swarm::project_tree::{CheckDeadline, FixtureCheckClock};
use crate::swarm::{
    BuiltinCheckOffer, BuiltinCheckPermit, BuiltinProjectCheck, NativeCheckOffer,
    NativeCheckRecipe, NativeCheckRegistration, NativeCheckRegistrationOffer, SwarmHostIntake,
};
use anyhow::{ensure, Context, Result};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_CHECK_REQUESTS: u32 = 4096;

struct NativeCheckerBroker {
    sender: mpsc::Sender<NativeCheckerBrokerRequest>,
    reserved: AtomicU32,
}
pub struct NativeCheckerBrokerRegistration {
    broker: Arc<NativeCheckerBroker>,
}
impl NativeCheckerBrokerRegistration {
    /// Consumed by the built-in-only host issuer. Does not authorize an
    /// arbitrary executable or a typed fixture.
    pub(super) fn builtin_route(self) -> Arc<dyn ProjectCheckExecutor> {
        self.broker
    }

    /// Number of scheduler-issued requests, not completed checks.
    pub fn reserved_checks(&self) -> u32 {
        self.broker.reserved.load(Ordering::Acquire)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_route(self) -> Arc<dyn ProjectCheckExecutor> {
        self.broker
    }
}

/// Outer trusted frontend endpoint, unable to create its own jobs.
pub struct NativeCheckerBrokerHost {
    receiver: mpsc::Receiver<NativeCheckerBrokerRequest>,
}

/// Empty channel registration provides no executable, OS sandbox or role
/// authority; a complete authorized native run remains unavailable.
pub fn native_checker_broker(
    capacity: usize,
) -> Result<(NativeCheckerBrokerRegistration, NativeCheckerBrokerHost)> {
    ensure!(
        (1..=32).contains(&capacity),
        "invalid native checker broker capacity"
    );
    let (sender, receiver) = mpsc::channel(capacity);
    Ok((
        NativeCheckerBrokerRegistration {
            broker: Arc::new(NativeCheckerBroker {
                sender,
                reserved: AtomicU32::new(0),
            }),
        },
        NativeCheckerBrokerHost { receiver },
    ))
}
impl NativeCheckerBrokerHost {
    pub async fn next(&mut self) -> Option<NativeCheckerBrokerRequest> {
        while let Some(request) = self.receiver.recv().await {
            if request.current_pending() {
                return Some(request);
            }
        }
        None
    }
}

impl ProjectCheckExecutor for NativeCheckerBroker {
    fn execute<'a>(
        &'a self,
        job: ProjectCheckJob,
        check: PlannedCheck,
        host: CheckAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<CompletedProjectCheck, StepError>> {
        Box::pin(async move {
            let mut current = self.reserved.load(Ordering::Acquire);
            loop {
                if current >= MAX_CHECK_REQUESTS {
                    return Err(BackendError::Blocked(
                        "native checker request limit reached".into(),
                    )
                    .into());
                }
                match self.reserved.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(next) => current = next,
                }
            }
            let lifecycle = Arc::new(BrokerLifecycle::new());
            let operation = cancel.child_token();
            let cancel_on_drop = operation.clone().drop_guard();
            let session = job
                .session_revocation()
                .context("native checker missing original session")
                .map_err(state_error)?;
            let owner = host.owner.revocation().clone();
            let (reply, received) = oneshot::channel();
            let request = NativeCheckerBrokerRequest {
                job,
                check,
                host,
                cancel: operation.clone(),
                lifecycle: Arc::clone(&lifecycle),
                reply,
            };
            lifecycle
                .send(&self.sender, request, cancel, &owner, &session)
                .await?;
            let result = lifecycle
                .receive(received, cancel, &owner, &session, &operation)
                .await;
            if result.is_ok() {
                let _ = cancel_on_drop.disarm();
            }
            result
        })
    }
}

/// One exact privately-owned scheduler check. The planned check is display
/// metadata only; execution requires a trusted registered native recipe.
pub struct NativeCheckerBrokerRequest {
    job: ProjectCheckJob,
    check: PlannedCheck,
    host: CheckAdmissionHost,
    cancel: CancellationToken,
    lifecycle: Arc<BrokerLifecycle>,
    reply: oneshot::Sender<Result<CompletedProjectCheck, StepError>>,
}
impl NativeCheckerBrokerRequest {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.lifecycle.approval_watch(&self.cancel, None)
    }

    fn current_pending(&self) -> bool {
        self.lifecycle.queued() && !self.cancel.is_cancelled() && !self.reply.is_closed()
    }
    pub fn run_id(&self) -> &str {
        self.job.run_id()
    }
    pub fn revision(&self) -> u64 {
        self.job.revision()
    }
    pub fn tree_sha256(&self) -> &str {
        self.job.tree_sha256()
    }
    pub fn name(&self) -> &str {
        &self.check.name
    }
    pub fn declared_command(&self) -> &str {
        &self.check.command
    }
    pub fn selected_files(&self) -> impl Iterator<Item = &str> {
        self.job.selected_files()
    }

    fn finish(self, result: Result<CompletedProjectCheck, StepError>) {
        let _ = self.reply.send(result);
    }
    pub fn reject(self) {
        self.cancel.cancel();
        self.finish(Err(BackendError::Cancelled.into()));
    }

    /// Only the exact user-enrolled built-in recipe may serve this request.
    /// The check command emitted by a model is never interpreted.
    pub fn prepare_builtin(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        recipe: BuiltinProjectCheck,
    ) -> Result<NativeBuiltinCheckerOffer, StepError> {
        if !self.current_pending() {
            self.reject();
            return Err(BackendError::Cancelled.into());
        }
        if recipe.planned() != self.check {
            let error =
                BackendError::Blocked("required check is not the enrolled built-in recipe".into());
            let step = StepError::from(error);
            self.finish(Err(step.clone()));
            return Err(step);
        }
        let offered = self.host.with_current(&self.job, |tree| {
            host.prepare_builtin_project_check(conversation, tree, recipe)
        });
        match offered {
            Ok(offer) => Ok(NativeBuiltinCheckerOffer {
                pending: self,
                offer,
            }),
            Err(error) => {
                let step = state_error(error);
                self.finish(Err(step.clone()));
                Err(step)
            }
        }
    }

    /// First, independently register the host's fixed recipe. Neither a
    /// scheduler command string nor a failed native check creates one.
    pub fn prepare_registration(
        &self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        recipe: NativeCheckRecipe,
    ) -> Result<NativeCheckRegistrationOffer> {
        ensure!(
            self.current_pending(),
            "native checker request no longer current"
        );
        self.host.with_current(&self.job, |tree| {
            host.prepare_native_check_registration(conversation, tree, recipe)
        })
    }
    pub fn confirm_registration(
        &self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        offer: NativeCheckRegistrationOffer,
        code: &str,
    ) -> Result<NativeCheckRegistration> {
        ensure!(
            self.current_pending() && offer.name() == self.check.name,
            "checker registration differs from the approved required check"
        );
        self.host.with_current(&self.job, |tree| {
            host.confirm_native_check_registration_scoped(
                conversation,
                tree,
                offer,
                code,
                Some(&self.cancel),
            )
        })
    }

    /// Second, offer exact current immutable source revision and explicitly
    /// private bounded output under the registered recipe identity.
    pub fn prepare(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        registration: NativeCheckRegistration,
    ) -> Result<NativeCheckerBrokerOffer, StepError> {
        if !self.current_pending() {
            self.reject();
            return Err(BackendError::Cancelled.into());
        }
        let offer = self.host.with_current(&self.job, |tree| {
            let offer = host.prepare_native_project_check_scoped(
                conversation,
                tree,
                registration,
                Some(&self.cancel),
            )?;
            ensure!(
                offer.name() == self.check.name
                    && offer.revision() == self.job.revision()
                    && offer.tree_sha256() == self.job.tree_sha256()
                    && offer
                        .source_files()
                        .iter()
                        .map(String::as_str)
                        .eq(self.job.selected_files()),
                "native checker approval does not match actual scheduler job"
            );
            Ok(offer)
        });
        match offer {
            Ok(offer) => Ok(NativeCheckerBrokerOffer {
                pending: self,
                offer,
            }),
            Err(error) => {
                let step = state_error(error);
                self.finish(Err(step.clone()));
                Err(step)
            }
        }
    }
}

/// Native-only confirmation for an independently enrolled, exact built-in recipe.
pub struct NativeBuiltinCheckerOffer {
    pending: NativeCheckerBrokerRequest,
    offer: BuiltinCheckOffer,
}
impl NativeBuiltinCheckerOffer {
    pub fn approval_watch(&self) -> super::NativeApprovalWatch {
        self.pending
            .lifecycle
            .approval_watch(&self.pending.cancel, Some(self.offer.expires_at()))
    }

    pub fn approval(&self) -> &BuiltinCheckOffer {
        &self.offer
    }
    pub fn reject(self) {
        self.pending.reject();
    }
    pub fn confirm(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        code: &str,
        terminal_expires: std::time::Instant,
    ) -> Result<NativeBuiltinCheckerDispatch, StepError> {
        let terminal_expires = terminal_expires.min(self.approval_watch().expires_at());
        let Self { pending, offer } = self;
        if !pending.current_pending() {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        let expires = offer.expires_at().min(terminal_expires);
        let accepted = pending.host.with_current(&pending.job, |tree| {
            host.confirm_builtin_project_check(
                conversation,
                tree,
                offer,
                code,
                expires,
                &pending.cancel,
            )
        });
        let permit = match accepted {
            Ok(permit) => permit,
            Err(error) => {
                let step = state_error(error);
                pending.finish(Err(step.clone()));
                return Err(step);
            }
        };
        if !pending.lifecycle.confirm(expires) {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        Ok(NativeBuiltinCheckerDispatch { pending, permit })
    }
}

pub struct NativeBuiltinCheckerDispatch {
    pending: NativeCheckerBrokerRequest,
    permit: BuiltinCheckPermit,
}
impl NativeBuiltinCheckerDispatch {
    /// Host-owned supervisor; dropping the frontend completion listener
    /// cannot detach/abort the actual parser and fabricate a result.
    pub fn start(self) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(cancel, async move {
            let NativeCheckerBrokerRequest {
                job,
                check: _,
                host,
                cancel,
                lifecycle,
                reply,
            } = self.pending;
            let permit = self.permit;
            let mut reply = reply;
            if reply.is_closed() {
                cancel.cancel();
                return;
            }
            let retire = cancel.clone();
            let task = tokio::task::spawn_blocking(move || {
                // Do not consume/extend the launch gate while waiting for a
                // blocking thread. The original consent deadline must still
                // be live when the actual worker can start.
                host.with_current(&job, |_| {
                    ensure!(
                        !permit.launch_expired()
                            && lifecycle.begin_check_dispatch(
                                &cancel,
                                false,
                                permit.fixed_execution_deadline()
                            ),
                        "built-in checker retired or expired before execution"
                    );
                    Ok(())
                })?;
                crate::swarm::project_tree::builtin_check::run_builtin_check(job, permit, &cancel)
            });
            tokio::pin!(task);
            // A closed scheduler receiver retires the wire immediately.
            // Still join the supervisor; a dropped listener is not evidence.
            let joined = tokio::select! {
                biased;
                () = reply.closed() => { retire.cancel(); task.await },
                result = &mut task => result,
            };
            // Only an actual joined result can be offered to the owner's
            // accept_check_job, which rechecks deadline/session/revision.
            let result = joined
                .map_err(|_| {
                    StepError::from(BackendError::Blocked(
                        "built-in checker did not join cleanly".into(),
                    ))
                })
                .and_then(|value| value.map_err(checker_state_error));
            let _ = reply.send(result);
        })
    }
}

/// One exact trusted native approval. No production executor exists yet;
/// accepting the challenge cannot fabricate a release check receipt.
pub struct NativeCheckerBrokerOffer {
    pending: NativeCheckerBrokerRequest,
    offer: NativeCheckOffer,
}
impl NativeCheckerBrokerOffer {
    pub fn approval(&self) -> &NativeCheckOffer {
        &self.offer
    }
    pub fn reject(self) {
        self.pending.reject();
    }

    /// The production lifecycle deliberately refuses until a narrowly
    /// confined native executor can produce an actual joined receipt.
    pub fn confirm(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        code: &str,
    ) -> Result<(), StepError> {
        let Self { pending, offer } = self;
        if !pending.current_pending() {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        let result = pending.host.with_current(&pending.job, |tree| {
            let permit = host.confirm_native_project_check_scoped(
                conversation,
                tree,
                offer,
                code,
                Some(&pending.cancel),
            )?;
            host.begin_native_project_check(conversation, tree, permit, &pending.cancel)
        });
        let error = result.err().map_or_else(
            || {
                BackendError::Blocked(
                    "native checker backend returned no real joined receipt".into(),
                )
                .into()
            },
            state_error,
        );
        pending.finish(Err(error.clone()));
        Err(error)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn confirm_fixture(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        code: &str,
    ) -> Result<NativeFixtureCheckDispatch, StepError> {
        let Self { pending, offer } = self;
        if !pending.current_pending() {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        let expires = offer.expires_at();
        let output = offer.output_directory().to_owned();
        let accepted = pending.host.with_current(&pending.job, |tree| {
            let permit = host.confirm_native_project_check_scoped(
                conversation,
                tree,
                offer,
                code,
                Some(&pending.cancel),
            )?;
            host.consume_native_check_permit(conversation, tree, permit, &pending.cancel)
        });
        if let Err(error) = accepted {
            let step = state_error(error);
            pending.finish(Err(step.clone()));
            return Err(step);
        }
        if !pending.lifecycle.confirm(expires) {
            pending.reject();
            return Err(BackendError::Cancelled.into());
        }
        Ok(NativeFixtureCheckDispatch {
            pending,
            output,
            deadline: CheckDeadline::new(expires),
            before_start: None,
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) struct NativeFixtureCheckDispatch {
    pending: NativeCheckerBrokerRequest,
    output: std::path::PathBuf,
    deadline: CheckDeadline,
    before_start: Option<Arc<FixtureCheckStartPause>>,
}
#[cfg(all(test, target_os = "linux"))]
pub(super) struct FixtureCheckStartPause {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[cfg(all(test, target_os = "linux"))]
impl FixtureCheckStartPause {
    pub(super) async fn entered(&self) {
        self.entered.notified().await;
    }
    pub(super) fn release(&self) {
        self.release.notify_one();
    }
}

#[cfg(all(test, target_os = "linux"))]
impl NativeFixtureCheckDispatch {
    pub(super) fn controlled_deadline(&mut self) -> Arc<FixtureCheckClock> {
        let (deadline, clock) = CheckDeadline::controlled(self.deadline.expires_at());
        self.deadline = deadline;
        clock
    }
    pub(super) fn pause_before_fixture_execution(&mut self) -> Arc<FixtureCheckStartPause> {
        let pause = Arc::new(FixtureCheckStartPause {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        self.before_start = Some(Arc::clone(&pause));
        pause
    }

    pub(super) fn start_fixture(
        self,
        mut runner: Box<dyn ApprovedCheckRunner>,
    ) -> NativeRoleCompletion {
        let cancel = self.pending.cancel.clone();
        NativeRoleCompletion::launch(cancel, async move {
            let NativeCheckerBrokerRequest {
                job,
                check,
                cancel,
                lifecycle,
                reply,
                host,
            } = self.pending;
            let output = self.output;
            let deadline = self.deadline;
            if !lifecycle.begin_dispatch(&cancel, reply.is_closed()) {
                let _ = reply.send(Err(BackendError::Cancelled.into()));
                return;
            }
            // Linearize the fixture's start against the host's current
            // physical revision and original session before releasing state
            // for execution. A later edit cannot alter its immutable job;
            // the final host acceptance still refuses stale evidence.
            let current = host.with_current(&job, |_| {
                ensure!(
                    !cancel.is_cancelled() && !reply.is_closed() && !deadline.expired(),
                    "native checker request retired or expired before execution"
                );
                Ok(())
            });
            if let Err(error) = current {
                let _ = reply.send(Err(state_error(error)));
                return;
            }
            if let Some(pause) = self.before_start {
                pause.entered.notify_one();
                pause.release.notified().await;
            }
            let retention = job.retention_probe();
            let joined = tokio::task::spawn_blocking(move || {
                job.run_fixture(
                    &mut SingleCheck {
                        runner: runner.as_mut(),
                        approved: &check,
                    },
                    &cancel,
                    Some(&output),
                    Some(deadline),
                )
            })
            .await;
            let result = joined
                .map_err(|error| checker_join_error(error, &retention))
                .and_then(|result| result.map_err(checker_state_error));
            let _ = reply.send(result);
        })
    }
}
