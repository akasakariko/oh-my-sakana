//! One-use host role reply lifecycle. Confirmation is not dispatch. A
//! retained UI handle or dropped scheduler future cannot start old traffic.

use super::{BackendError, CallUsage, StepError};
use crate::client::restricted_budget::NativeAttemptAccounting;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

/// Non-abortable completion listener for one host-owned invocation.
///
/// Dropping this listener does not discard a settled bill;
/// the scheduler remains responsible for the admitted role's outcome.
pub struct NativeRoleCompletion {
    done: oneshot::Receiver<()>,
    cancel: CancellationToken,
}

impl NativeRoleCompletion {
    /// Request cooperative cancellation only of this invocation.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Test-only observation of an actual queued successful supervisor
    /// acknowledgement without consuming it.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_reply_ready(&self) -> bool {
        !self.done.is_empty()
    }

    pub async fn wait(self) -> Result<(), oneshot::error::RecvError> {
        self.done.await
    }

    pub(super) fn launch<F: Future<Output = ()> + Send + 'static>(
        cancel: CancellationToken,
        supervisor: F,
    ) -> Self {
        let (done, received) = oneshot::channel();
        tokio::spawn(async move {
            supervisor.await;
            let _ = done.send(());
        });
        Self {
            done: received,
            cancel,
        }
    }
}

/// Only the host supervisor receives the actual execution join. If the
/// transport or role-result processing terminates unexpectedly, preserve
/// the exact reservation/settlement that was recorded by that invocation.
pub(super) fn observe_role_join<T>(
    joined: Result<Result<T, StepError>, tokio::task::JoinError>,
    accounting: &Mutex<NativeAttemptAccounting>,
) -> Result<T, StepError> {
    let result = joined.unwrap_or_else(|_| {
        Err(BackendError::Blocked(
            "native role execution did not join cleanly; usage retained conservatively".into(),
        )
        .into())
    });
    result.map_err(|mut error| {
        let observed = *accounting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(receipt) = observed.confirmed {
            error.usage = CallUsage::from(receipt);
            error.set_unconfirmed_charge(None);
        } else if let Some(held) = observed.unconfirmed() {
            error.set_unconfirmed_charge(Some(held));
        }
        error
    })
}

/// Read-only retirement observation for a native approval surface.
///
/// It cannot start work, extend a deadline or grant/cancel a role.
#[derive(Clone)]
pub struct NativeApprovalWatch {
    expires: Instant,
    operation: CancellationToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeApprovalRetirement {
    Expired,
    Retired,
}

impl NativeApprovalWatch {
    pub fn expires_at(&self) -> Instant {
        self.expires
    }

    pub fn status(&self) -> Option<NativeApprovalRetirement> {
        if Instant::now() >= self.expires {
            Some(NativeApprovalRetirement::Expired)
        } else if self.operation.is_cancelled() {
            Some(NativeApprovalRetirement::Retired)
        } else {
            None
        }
    }

    pub async fn retired(&self) -> NativeApprovalRetirement {
        if let Some(reason) = self.status() {
            return reason;
        }
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(self.expires)) => NativeApprovalRetirement::Expired,
            () = self.operation.cancelled() => self.status().unwrap_or(NativeApprovalRetirement::Retired),
        }
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Queued { deadline: Instant },
    Confirmed { deadline: Instant },
    Dispatching { deadline: Instant },
    Cancelled,
}

pub(super) struct BrokerLifecycle {
    queued_deadline: Instant,
    stage: Mutex<Stage>,
    changed: Notify,
}

impl BrokerLifecycle {
    pub(super) fn new() -> Self {
        let deadline = Instant::now() + Duration::from_secs(120);
        Self {
            queued_deadline: deadline,
            stage: Mutex::new(Stage::Queued { deadline }),
            changed: Notify::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn short_queue(deadline: Instant) -> Self {
        Self {
            queued_deadline: deadline,
            stage: Mutex::new(Stage::Queued { deadline }),
            changed: Notify::new(),
        }
    }

    /// The queue boundary is bounded before a request even reaches the
    /// frontend. A full channel cannot suppress owner/session revocation or
    /// leave a scheduler waiting beyond its entry deadline.
    pub(super) async fn send<T>(
        &self,
        sender: &mpsc::Sender<T>,
        request: T,
        cancel: &CancellationToken,
        owner: &CancellationToken,
        session: &CancellationToken,
    ) -> Result<(), StepError> {
        let Stage::Queued { deadline } = self.stage() else {
            return Err(BackendError::Cancelled.into());
        };
        let result = tokio::select! {
            biased;
            ()=cancel.cancelled()=>Err(BackendError::Cancelled.into()),
            ()=owner.cancelled()=>Err(BackendError::Cancelled.into()),
            ()=session.cancelled()=>Err(BackendError::Cancelled.into()),
            ()=tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))=>
                Err(BackendError::Blocked("native role queue deadline expired before host receipt".into()).into()),
            sent=sender.send(request)=>sent.map_err(|_|BackendError::Blocked("native role broker host closed".into()).into()),
        };
        if result.is_err() {
            self.cancel_waiting();
        }
        result
    }

    fn stage(&self) -> Stage {
        self.stage.lock().map_or(Stage::Cancelled, |stage| *stage)
    }

    /// The original queue deadline survives preparation and every UI
    /// deferral. Any separately prepared offer can only shorten it.
    pub(super) fn approval_watch(
        &self,
        operation: &CancellationToken,
        offer_expires: Option<Instant>,
    ) -> NativeApprovalWatch {
        let queued = self.queued_deadline;
        NativeApprovalWatch {
            expires: offer_expires.map_or(queued, |expires| queued.min(expires)),
            operation: operation.clone(),
        }
    }

    pub(super) fn queued(&self) -> bool {
        matches!(self.stage(),Stage::Queued{deadline} if Instant::now()<deadline)
    }

    pub(super) fn confirm(&self, deadline: Instant) -> bool {
        let Ok(mut stage) = self.stage.lock() else {
            return false;
        };
        let accepted = matches!(*stage,Stage::Queued{deadline:queued} if Instant::now()<queued)
            && Instant::now() < deadline;
        if accepted {
            *stage = Stage::Confirmed { deadline };
        }
        drop(stage);
        self.changed.notify_one();
        accepted
    }

    /// Called on the first actual execution poll, not on native confirmation.
    pub(super) fn begin_dispatch(&self, cancel: &CancellationToken, reply_closed: bool) -> bool {
        self.begin_check_dispatch(cancel, reply_closed, None)
    }

    /// The fixed checker alone can supply its absolute post-consent execution
    /// cap, minted by the private permit. It cannot change the queue or
    /// confirmation deadline: switch only on the first actual dispatch poll.
    pub(super) fn begin_check_dispatch(
        &self,
        cancel: &CancellationToken,
        reply_closed: bool,
        fixed_execution_until: Option<Instant>,
    ) -> bool {
        let Ok(mut stage) = self.stage.lock() else {
            return false;
        };
        let now = Instant::now();
        let accepted = match *stage {
            Stage::Confirmed { deadline }
                if now < deadline
                    && fixed_execution_until.is_none_or(|end| now < end)
                    && !cancel.is_cancelled()
                    && !reply_closed =>
            {
                *stage = Stage::Dispatching {
                    deadline: fixed_execution_until.unwrap_or(deadline),
                };
                true
            }
            Stage::Queued { .. } | Stage::Confirmed { .. } => {
                *stage = Stage::Cancelled;
                false
            }
            Stage::Cancelled | Stage::Dispatching { .. } => false,
        };
        drop(stage);
        self.changed.notify_one();
        accepted
    }

    fn cancel_waiting(&self) -> bool {
        let Ok(mut stage) = self.stage.lock() else {
            return true;
        };
        let pending = !matches!(*stage, Stage::Dispatching { .. });
        if pending {
            *stage = Stage::Cancelled;
        }
        drop(stage);
        self.changed.notify_one();
        pending
    }

    /// Predispatch expiry, session/owner cancellation or a retired
    /// scheduler must complete even when the outer frontend keeps an
    /// unexecuted handle alive. A genuinely started dispatch, by contrast,
    /// still owes its real settlement/terminal result.
    pub(super) async fn receive<T>(
        &self,
        mut received: oneshot::Receiver<Result<T, StepError>>,
        cancel: &CancellationToken,
        owner: &CancellationToken,
        session: &CancellationToken,
        operation: &CancellationToken,
    ) -> Result<T, StepError> {
        loop {
            let stage = self.stage();
            let deadline = match stage {
                Stage::Queued { deadline }
                | Stage::Confirmed { deadline }
                | Stage::Dispatching { deadline } => deadline,
                Stage::Cancelled => return Err(BackendError::Cancelled.into()),
            };
            let reason = tokio::select! {
                biased;
                result=&mut received=>return unpack(result),
                ()=cancel.cancelled()=>BackendError::Cancelled,
                ()=owner.cancelled()=>BackendError::Cancelled,
                ()=session.cancelled()=>BackendError::Cancelled,
                ()=tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))=> {
                    // A legal fixed check can leave the launch state while
                    // this old timer is armed. Never cancel a running job
                    // merely because the retired approval timer won a race
                    // against the stage-change notification.
                    if matches!(self.stage(), Stage::Dispatching { deadline: current }
                        if current > deadline && Instant::now() < current) {
                        continue;
                    }
                    BackendError::Blocked("native role approval or dispatch deadline expired".into())
                },
                ()=self.changed.notified()=>continue,
            };
            operation.cancel();
            if self.cancel_waiting() {
                return Err(reason.into());
            }
            // No synthetic zero usage for work already dispatched. Its
            // native wire observes this same cancellation/deadline signal.
            return unpack(received.await);
        }
    }
}

fn unpack<T>(
    result: Result<Result<T, StepError>, oneshot::error::RecvError>,
) -> Result<T, StepError> {
    result.map_err(|_| BackendError::Blocked("native role broker request retired".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixed_oms_login_started_check_outlives_old_approval_timer_and_still_joins() {
        let now = Instant::now();
        let launch = now + Duration::from_millis(125);
        let run = now + Duration::from_secs(30);
        let lifecycle = BrokerLifecycle::short_queue(launch);
        let operation = CancellationToken::new();
        let caller = CancellationToken::new();
        let owner = CancellationToken::new();
        let session = CancellationToken::new();
        let (result, reply) = oneshot::channel();
        let wait = lifecycle.receive(reply, &caller, &owner, &session, &operation);
        tokio::pin!(wait);
        // Arm the old queue timer; do not poll the waiter during transition.
        assert!(futures::poll!(&mut wait).is_pending());
        assert!(lifecycle.confirm(launch));
        assert!(lifecycle.begin_check_dispatch(&operation, false, Some(run)));
        tokio::time::sleep_until((launch + Duration::from_millis(10)).into()).await;
        assert!(futures::poll!(&mut wait).is_pending());
        assert!(!operation.is_cancelled());
        result.send(Ok(7u8)).unwrap();
        assert_eq!(wait.await.unwrap(), 7);
    }

    #[tokio::test]
    async fn fixed_oms_login_long_dispatch_still_retires_on_owner_session_stop_or_run_deadline() {
        for reason in ["owner", "session", "caller", "runtime"] {
            let now = Instant::now();
            let launch = now + Duration::from_secs(5);
            let run = if reason == "runtime" {
                now + Duration::from_millis(100)
            } else {
                now + Duration::from_secs(60)
            };
            let lifecycle = BrokerLifecycle::short_queue(launch);
            let operation = CancellationToken::new();
            let caller = CancellationToken::new();
            let owner = CancellationToken::new();
            let session = CancellationToken::new();
            let (result, reply) = oneshot::channel::<Result<u8, StepError>>();
            assert!(lifecycle.confirm(launch));
            assert!(lifecycle.begin_check_dispatch(&operation, false, Some(run)));
            let wait = lifecycle.receive(reply, &caller, &owner, &session, &operation);
            tokio::pin!(wait);
            assert!(futures::poll!(&mut wait).is_pending());
            match reason {
                "owner" => owner.cancel(),
                "session" => session.cancel(),
                "caller" => caller.cancel(),
                _ => tokio::time::sleep_until((run + Duration::from_millis(10)).into()).await,
            }
            assert!(
                futures::poll!(&mut wait).is_pending(),
                "must wait for actual joined cleanup"
            );
            assert!(operation.is_cancelled(), "{reason}");
            result.send(Err(BackendError::Cancelled.into())).unwrap();
            assert!(wait.await.is_err());
        }
    }

    #[test]
    fn fixed_oms_login_execution_window_never_revives_expired_or_unconfirmed_launch() {
        let now = Instant::now();
        let expired = now - Duration::from_secs(1);
        let future = now + Duration::from_secs(48 * 60);
        let operation = CancellationToken::new();
        for stage in [
            Stage::Queued { deadline: future },
            Stage::Confirmed { deadline: expired },
        ] {
            let lifecycle = BrokerLifecycle::short_queue(now);
            *lifecycle.stage.lock().unwrap() = stage;
            assert!(!lifecycle.begin_check_dispatch(&operation, false, Some(future)));
        }
        let lifecycle = BrokerLifecycle::short_queue(future);
        assert!(lifecycle.confirm(future));
        assert!(!lifecycle.begin_check_dispatch(&operation, true, Some(future)));
    }

    #[tokio::test]
    async fn approval_watch_preserves_original_queue_deadline_on_late_prepare_and_reopen() {
        let deadline = Instant::now() + Duration::from_millis(75);
        let operation = CancellationToken::new();
        let lifecycle = BrokerLifecycle::short_queue(deadline);
        let waiting = lifecycle.approval_watch(&operation, None);
        let late_offer =
            lifecycle.approval_watch(&operation, Some(Instant::now() + Duration::from_secs(120)));
        assert_eq!(waiting.expires_at(), deadline);
        assert_eq!(late_offer.expires_at(), deadline);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), late_offer.retired())
                .await
                .unwrap(),
            NativeApprovalRetirement::Expired
        );
        assert_eq!(waiting.status(), Some(NativeApprovalRetirement::Expired));
        assert!(!lifecycle.confirm(Instant::now() + Duration::from_secs(120)));
    }

    #[tokio::test]
    async fn approval_watch_retires_active_modal_promptly_on_actual_operation_cancel() {
        let operation = CancellationToken::new();
        let lifecycle = BrokerLifecycle::new();
        let offer_deadline = Instant::now() + Duration::from_secs(30);
        let watch = lifecycle.approval_watch(&operation, Some(offer_deadline));
        assert_eq!(watch.expires_at(), offer_deadline);
        let cancel = operation.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            cancel.cancel();
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), watch.retired())
                .await
                .unwrap(),
            NativeApprovalRetirement::Retired
        );
        assert!(lifecycle.cancel_waiting());
        let recreated_watch = lifecycle.approval_watch(&operation, Some(offer_deadline));
        assert_eq!(recreated_watch.expires_at(), offer_deadline);
        assert_eq!(
            recreated_watch.status(),
            Some(NativeApprovalRetirement::Retired)
        );
    }

    #[tokio::test]
    async fn bounded_queue_retires_backpressure_on_owner_session_revocation_and_deadline() {
        for reason in 0..3 {
            let (tx, mut rx) = mpsc::channel(1);
            tx.send(1u8).await.unwrap();
            let parent = CancellationToken::new();
            let owner = CancellationToken::new();
            let session = CancellationToken::new();
            let lifecycle =
                BrokerLifecycle::short_queue(Instant::now() + Duration::from_millis(150));
            let mut wait = Box::pin(lifecycle.send(&tx, 2, &parent, &owner, &session));
            let result = tokio::select! {
                result=&mut wait=>panic!("queue unexpectedly completed before backpressure: {result:?}"),
                ()=tokio::time::sleep(Duration::from_millis(10))=>{
                    if reason==0{owner.cancel();}
                    if reason==1{session.cancel();}
                    tokio::time::timeout(Duration::from_secs(1),&mut wait).await.unwrap()
                }
            };
            assert!(result.is_err());
            assert!(!lifecycle.queued());
            assert_eq!(rx.recv().await, Some(1));
            assert!(rx.try_recv().is_err());
        }
    }
}
